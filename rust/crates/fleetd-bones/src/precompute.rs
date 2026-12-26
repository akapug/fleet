
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fleetd_infra::fs::{
    fadvise_dontneed_range, open_no_follow, read_no_follow, replace_atomic, LockGuard,
    ReplaceOptions, COLD_FADVISE_BYTES,
};
use serde_json::{Map, Value};

type JsonMap = Map<String, Value>;

use fleetd_infra::time::now_epoch as now_epoch_s;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::transcript;

pub const CONFIG: &str = ".claude.json";
pub const CREDS: &str = ".credentials.json";
pub const FEATURES: &str = "cachedGrowthBookFeatures";
pub const FEATURES_AT: &str = "cachedGrowthBookFeaturesAt";
pub const SEED_KEYS: &[&str] = &["oauthAccount", "userID"];
pub const PAIR: &[(&str, &str)] = &[
    ("DISABLE_TELEMETRY", "1"),
    ("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF", "1"),
];
pub const COMPACT_ENV: &[&str] = &[
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE",
];
pub const STATE: &str = "precompute.json";
pub const GUARD_KEY: &str = "guard_named";
pub const BYPASS_KEY: &str = "bypass_named";
pub const SCRATCH_PREFIX: &str = "precompute-fetch-";
pub const WRITE_ATTEMPTS: usize = 3;

pub const ARM_TABLE: &str = "tengu_amber_moleskin";
pub const ARM_SCALAR: &str = "tengu_amber_rokovoko";
pub const ARM_DEFAULT: f64 = 0.2;
pub const REPLY_RESERVE: i64 = 20_000;
pub const COMPACT_MARGIN: i64 = 13_000;
pub const MIN_ARM_WINDOW: i64 = 200_000;
pub const STATUS_WINDOW: usize = 12;

const BOUNDARY: &[u8] = b"\"compact_boundary\"";
const CHUNK: usize = 1 << 20;
const LINE_END_PROBE: usize = 4096;
const TAIL_WINDOW_BYTES: u64 = 64;
const OUTCOMES_STATE: &str = "precompute-outcomes.json";
/// 2: a checkpoint of schema 1 kept every row's time as null (the whole-second reader), so its rows are read again.
const OUTCOMES_CKPT_SCHEMA: i64 = 2;
const OUTCOMES_CKPT_MAX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_OUTCOMES_CURSORS: usize = 256;
const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SMALL_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PROC_BYTES: u64 = 1024 * 1024;
const MIN_TAIL_BYTES: usize = 65_536;
const MAX_TAIL_BYTES: usize = 1_073_741_824;
const DEFAULT_TAIL_BYTES: usize = 67_108_864;

pub const USAGE: &str = "usage: fleet precompute [status] [--json]\n       fleet precompute refresh [--due] [--dry-run] [--json]\n  status reads each account home's precompute flags and each opted-in seat; refresh runs one pass of fleetd's\n  refresher now (--due: fetch only when precompute.interval_s has passed; --dry-run: write nothing). the served front\n  runs the same pass on its own thread every bones.precompute.watch_s, so no timer or watch is needed.";

pub fn no_timer_line(arg: &str) -> String {
    format!(
        "fleet precompute {arg}: the served front keeps precompute's flags itself (fleetd_bones::precompute, composed by fleetd_front::precompute): it fetches every precompute.interval_s, guards forced homes every precompute.guard_interval_s and within bones.precompute.watch_s of a write to one; there is no timer or watch process to run. `fleet precompute refresh` runs one pass now."
    )
}

pub type SettingsFn = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;
pub type SeatNamesFn = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
pub type SeatRecordFn = Arc<dyn Fn(&str) -> Option<JsonMap> + Send + Sync>;
/// The head starts a seat's memory profile and words give it and its runners (fleetd_seats::profiles::arms), from its name and its record.
pub type ArmFn = Arc<dyn Fn(&str, &JsonMap) -> Option<(f64, f64)> + Send + Sync>;
pub type PostFn = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;
/// How many helpers of the seat run now (fleetd_seats `SeatsDuty::helpers_running`, by its register record); None is UNKNOWN.
pub type HelpersFn = Arc<dyn Fn(&str) -> Option<usize> + Send + Sync>;

#[derive(Debug, Clone)]
pub enum FetchRunError {
    TimedOut(u64),
    Io(String),
}

pub type RunFn = Arc<
    dyn Fn(&str, &Path, &BTreeMap<String, String>, u64) -> Result<i32, FetchRunError> + Send + Sync,
>;

/// Result of serving `fleet precompute ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecomputeAnswer {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    pub rc: i64,
}

// ---------------------------------------------------------------------------
// Bounded file & JSON helpers
// ---------------------------------------------------------------------------

fn read_bounded(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    // Procfs files and a Claude home's own JSON, read as Claude Code reads them (a symlinked config is followed).
    // fail-open-allow: every failure is the caller's Err, never an empty read
    let f = File::open(path)?;
    let mut buf = Vec::new();
    f.take(max_bytes.saturating_add(1)).read_to_end(&mut buf)?;
    if (buf.len() as u64) > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} byte cap"),
        ));
    }
    Ok(buf)
}

fn read_json_object_bounded(path: &Path, max_bytes: u64) -> Option<JsonMap> {
    let raw = read_bounded(path, max_bytes).ok()?;
    let text = String::from_utf8(raw).ok()?;
    match serde_json::from_str::<Value>(&text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn realpath_lossy(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn expand_tilde(spelled: &str, user_home: &Path) -> PathBuf {
    if spelled == "~" {
        return user_home.to_path_buf();
    }
    if let Some(rest) = spelled.strip_prefix("~/") {
        return user_home.join(rest);
    }
    PathBuf::from(spelled)
}

pub fn config_path(home: &Path) -> PathBuf {
    home.join(CONFIG)
}

fn is_number_non_bool(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite())
}

/// `flagsrefresh.py` `read_flags(path)` -> `(features, fetched_at_ms, email)`.
pub fn read_flags(path: &Path) -> (Option<JsonMap>, Option<f64>, Option<String>) {
    let (features, at, email) = try_read_flags(path).unwrap_or_default();
    (features.map(Arc::unwrap_or_clone), at, email)
}

fn try_read_flags(path: &Path) -> Option<FlagsRead> {
    let doc = read_json_object_bounded(path, MAX_CONFIG_BYTES)?;
    let features = match doc.get(FEATURES) {
        Some(Value::Object(m)) => Some(Arc::new(m.clone())),
        _ => None,
    };
    let at = doc.get(FEATURES_AT).and_then(is_number_non_bool);
    let email = doc
        .get("oauthAccount")
        .and_then(Value::as_object)
        .and_then(|acct| acct.get("emailAddress"))
        .and_then(Value::as_str)
        .map(String::from);
    Some((features, at, email))
}

/// Streaming reader for top-level `"cachedGrowthBookFeatures"` alone: streams in 16 KiB chunks through
/// `serde_json::Deserializer::from_reader`, skipping unrelated top-level values with `IgnoredAny` and
/// stopping immediately once `"cachedGrowthBookFeatures"` has been read so trailing `projects` /
/// `oauthAccount` / `tipsHistory` tails are never read or parsed.
/// Returns `None` on I/O error, oversized file, or unexpected JSON syntax so callers fall back to `try_read_flags`.
/// Returns `Some(None)` when the JSON object is valid and has no object `"cachedGrowthBookFeatures"` key.
fn try_read_features_streaming(path: &Path) -> Option<Option<Arc<JsonMap>>> {
    use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
    use std::io::BufReader;

    // fail-open-allow: returning None falls back to try_read_flags
    let f = File::open(path).ok()?;
    let reader = BufReader::with_capacity(16 * 1024, f.take(MAX_CONFIG_BYTES));

    struct EarlyStop<'a> {
        found: &'a mut Option<Option<Arc<JsonMap>>>,
    }

    impl<'de> Visitor<'de> for EarlyStop<'_> {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a top-level JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<String>()? {
                if key == FEATURES {
                    let val: Value = map.next_value()?;
                    *self.found = Some(match val {
                        Value::Object(m) => Some(Arc::new(m)),
                        _ => None,
                    });
                    return Err(serde::de::Error::custom("early-stop"));
                }
                let _: IgnoredAny = map.next_value()?;
            }
            *self.found = Some(None);
            Ok(())
        }
    }

    impl<'de> DeserializeSeed<'de> for EarlyStop<'_> {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_map(self)
        }
    }

    let mut found = None;
    let mut de = serde_json::Deserializer::from_reader(reader);
    let _ = EarlyStop { found: &mut found }.deserialize(&mut de);
    found
}

/// `flagsrefresh.py` `all_true(features, force)`.
pub fn all_true(features: Option<&JsonMap>, force: &[String]) -> bool {
    let Some(feats) = features else {
        return false;
    };
    !force.is_empty()
        && force
            .iter()
            .all(|k| matches!(feats.get(k), Some(Value::Bool(true))))
}

/// `flagsrefresh.py` `merged(fresh, force)`.
pub fn merged(fresh: &JsonMap, force: &[String]) -> JsonMap {
    let mut out = fresh.clone();
    for name in force {
        out.insert(name.clone(), Value::Bool(true));
    }
    out
}

fn state_path_at(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join(STATE)
}

fn read_state_at(global_dir: &Path) -> JsonMap {
    let mut st = read_json_object_bounded(&state_path_at(global_dir), MAX_SMALL_FILE_BYTES).unwrap_or_default();
    for key in ["accounts", "launches"] {
        if !matches!(st.get(key), Some(Value::Object(_))) {
            st.insert(key.into(), Value::Object(Map::new()));
        }
    }
    st
}

// writes: fleet's own
fn update_state_at(global_dir: &Path, change: impl FnOnce(&mut JsonMap)) -> JsonMap {
    let lock_path = global_dir.join(".state").join(format!("{STATE}.lock"));
    let _lock = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(30), Duration::from_millis(20)).ok();
    let mut st = read_state_at(global_dir);
    change(&mut st);
    st.insert("schema".into(), Value::from(1));
    let payload = format!("{}\n", format_json_pretty(&Value::Object(st.clone()), 1, true));
    let _ = replace_atomic(&state_path_at(global_dir), payload.as_bytes(), ReplaceOptions { mode: 0o600 });
    st
}

/// A live process whose home got its flags only after it started.
const NEEDS_START: &str = "NEEDS-START";
/// When a proxy home that had no flags first got them; a process that started before then runs without.
const FILLED_AT: &str = "filled_at";

/// What an account row in the state file keeps of a home's head start: `set`, the row we wrote, and `was`, the one it had.
const ARM_KEY: &str = "arm";

/// `flags` as they were before `held` (an account row's [`ARM_KEY`]) was written into them; None when the row there is not ours.
fn without_arm(flags: &JsonMap, held: Option<&Value>) -> Option<JsonMap> {
    let held = held?.as_object()?;
    let mut table = flags.get(ARM_TABLE)?.as_object()?.clone();
    if table.get("default") != held.get("set") {
        return None;
    }
    match held.get("was") {
        Some(was) => table.insert("default".into(), was.clone()),
        None => table.remove("default"),
    };
    let mut out = flags.clone();
    if table.is_empty() {
        out.remove(ARM_TABLE);
    } else {
        out.insert(ARM_TABLE.into(), Value::Object(table));
    }
    Some(out)
}

/// Give `home` the head starts `want` (its seat's from `precompute.arm_fractions` or its profile, then its
/// runners'), or with None put back the one it had before we wrote. Claude Code reads a table by window size, its
/// `default` row last; a bare number under this name counts for nothing. None when there is nothing to write.
pub fn apply_arm(global_dir: &Path, home: &Path, want: Option<(f64, f64)>) -> Option<(bool, String)> {
    let home = realpath_lossy(home);
    let key = home.to_string_lossy().into_owned();
    let cfg = config_path(&home);
    let flags = read_flags(&cfg).0.filter(|f| !f.is_empty())?;
    let held = read_state_at(global_dir).get("accounts").and_then(|a| a.get(&key)?.get(ARM_KEY).cloned());
    let own = without_arm(&flags, held.as_ref());
    let keep = |arm: Option<Value>| {
        update_state_at(global_dir, |s| {
            let Some(Value::Object(accounts)) = s.get_mut("accounts") else { return };
            let Some(row) = accounts.entry(key.clone()).or_insert_with(|| Value::Object(Map::new())).as_object_mut() else { return };
            match arm {
                Some(arm) => row.insert(ARM_KEY.into(), arm),
                None => row.remove(ARM_KEY),
            };
        });
    };
    let Some(want) = want.map(|(seat, runners)| serde_json::json!({"repl": seat, "sdk": runners})) else {
        held.as_ref()?;
        let wrote = own.map(|own| write_features(&cfg, &own));
        if wrote.as_ref().is_none_or(|(ok, _)| *ok) {
            keep(None);
        }
        return wrote;
    };
    let row = |f: &JsonMap| f.get(ARM_TABLE).and_then(|t| t.get("default")).cloned();
    if row(&flags).as_ref() == Some(&want) {
        return None;
    }
    let mut next = own.unwrap_or(flags);
    let mut arm = Map::new();
    arm.insert("set".into(), want.clone());
    if let Some(was) = row(&next) {
        arm.insert("was".into(), was);
    }
    // The record first: a row of ours that no record names would stay for good.
    keep(Some(Value::Object(arm)));
    let mut table = next.get(ARM_TABLE).and_then(Value::as_object).cloned().unwrap_or_default();
    table.insert("default".into(), want);
    next.insert(ARM_TABLE.into(), Value::Object(table));
    Some(write_features(&cfg, &next))
}

/// Give a proxy home (no login) that has no flag cache the flags the last fetch gave the others: the newest fetched
/// account's, of its own email when one is known, with `force` on. The guard calls it, and so does a proxy seat's start,
/// since Claude Code reads its flags once, as it starts. None when there is nothing to fill or nothing to fill it from.
pub fn fill_empty_home(global_dir: &Path, home: &Path, force: &[String], now: f64) -> Option<(bool, String)> {
    let home = realpath_lossy(home);
    let cfg = config_path(&home);
    let (had, _, email) = read_flags(&cfg);
    if force.is_empty() || home.join(CREDS).is_file() || had.is_some_and(|f| !f.is_empty()) {
        return None;
    }
    let st = read_state_at(global_dir);
    let mut from: Vec<(bool, f64, &String, &JsonMap)> = st.get("accounts")?.as_object()?.iter()
        .filter_map(|(h, a)| {
            let a = a.as_object()?;
            let at = a.get("fetched_at_ms").and_then(is_number_non_bool)?;
            let own = email.is_some() && a.get("email").and_then(Value::as_str) == email.as_deref();
            (a.get("proxy") != Some(&Value::Bool(true))).then_some((own, at, h, a))
        })
        .collect();
    from.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.total_cmp(&a.1)));
    let (flags, account) = from.into_iter().find_map(|(_, _, h, a)| {
        let flags = read_flags(&config_path(Path::new(h))).0.filter(|f| !f.is_empty())?;
        Some((without_arm(&flags, a.get(ARM_KEY)).unwrap_or(flags), a.clone()))
    })?;
    let (ok, note) = write_features(&cfg, &merged(&flags, force));
    if ok {
        update_state_at(global_dir, |s| {
            let Some(Value::Object(accounts)) = s.get_mut("accounts") else { return };
            let entry = accounts.entry(home.to_string_lossy().into_owned()).or_insert_with(|| Value::Object(Map::new()));
            let Some(entry) = entry.as_object_mut() else { return };
            // A home filled before lost its cache since; the processes that had it keep it.
            if !entry.contains_key("borrowed_from") {
                entry.insert(FILLED_AT.into(), Value::from(now));
            }
            entry.remove("error");
            for (key, value) in [
                ("proxy", Value::Bool(true)),
                ("mode", Value::String("forced".into())),
                ("borrowed_from", account.get("email").cloned().unwrap_or(Value::Null)),
                ("checked_at", account.get("checked_at").cloned().unwrap_or(Value::Null)),
                ("write", Value::String(note.clone())),
            ] {
                entry.insert(key.into(), value);
            }
        });
    }
    Some((ok, note))
}

/// `flagsrefresh.py` `write_features(path, features)`: compare-and-replace ONLY `cachedGrowthBookFeatures`.
// writes: <claude home>/.claude.json; named precompute.force_all_homes
pub fn write_features(path: &Path, features: &JsonMap) -> (bool, String) {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return (false, format!("{} is a symlink; not written", path.display()));
    }
    let mut raced: usize = 0;
    for _attempt in 0..WRITE_ATTEMPTS {
        let before = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) => return (false, format!("unreadable ({e})")),
        };
        let raw = match read_bounded(path, MAX_CONFIG_BYTES) {
            Ok(b) => b,
            Err(e) => return (false, format!("unreadable ({e})")),
        };
        let text = match String::from_utf8(raw) {
            Ok(s) => s,
            Err(_) => return (false, "not JSON; not written".into()),
        };
        let mut doc = match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => m,
            Ok(_) => return (false, "not a JSON object; not written".into()),
            Err(_) => return (false, "not JSON; not written".into()),
        };
        let target_val = Value::Object(features.clone());
        if doc.get(FEATURES) == Some(&target_val) {
            return (true, "already current".into());
        }
        doc.insert(FEATURES.into(), target_val);
        let now = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) => return (false, format!("vanished before the write ({e})")),
        };
        if (now.ino(), now.size(), now.mtime(), now.mtime_nsec())
            != (before.ino(), before.size(), before.mtime(), before.mtime_nsec())
        {
            raced += 1;
            continue;
        }
        let serialized = format_json_pretty(&Value::Object(doc), 2, false);
        let mode = before.permissions().mode() & 0o7777;
        if let Err(e) = replace_atomic(path, serialized.as_bytes(), ReplaceOptions { mode }) {
            return (false, format!("write failed ({e})"));
        }
        if read_flags(path).0.as_ref() == Some(features) {
            let note = if raced > 0 {
                format!("written after {raced} race(s)")
            } else {
                "written".into()
            };
            return (true, note);
        }
        return (
            false,
            "RACE: the file changed again right after the write; the merge lands at the next pass or launch".into(),
        );
    }
    (
        false,
        format!("RACE: the file changed under every one of {WRITE_ATTEMPTS} attempts; the merge lands at the next pass"),
    )
}

pub fn precompute_opted_in(
    seat: Option<&str>,
    family: Option<&str>,
    proxy: bool,
    seats: &[String],
    proxy_seats: &[String],
    exclude: &[String],
) -> bool {
    let Some(seat) = seat.filter(|s| !s.is_empty()) else {
        return false;
    };
    if exclude.iter().any(|e| e == seat) {
        return false;
    }
    if let Some(fam) = family.filter(|f| !f.is_empty()) {
        if exclude.iter().any(|e| e == fam) {
            return false;
        }
    }
    if seats.iter().any(|s| s == seat) || (!proxy && seats.iter().any(|s| s == "all")) {
        return true;
    }
    if !proxy {
        return false;
    }
    proxy_seats.iter().any(|s| s == "all" || s == seat)
        || family
            .filter(|f| !f.is_empty())
            .is_some_and(|fam| proxy_seats.iter().any(|s| s == fam))
}

// ---------------------------------------------------------------------------
// Python-compatible JSON formatting (`indent=1, sort_keys=True` and `indent=2`)
// ---------------------------------------------------------------------------

pub fn format_json_pretty(v: &Value, step: usize, ensure_ascii: bool) -> String {
    if ensure_ascii {
        fleetd_infra::pyjson::dumps_value(v, Some(step), true)
    } else {
        serde_json::to_string_pretty(v).unwrap_or_default()
    }
}

pub fn format_json_compact(v: &Value) -> String {
    fleetd_infra::pyjson::dumps_value(v, None, true)
}


fn fraction_val(v: Option<&Value>) -> Option<f64> {
    let f = is_number_non_bool(v?)?;
    if (0.0..1.0).contains(&f) {
        Some(f)
    } else {
        None
    }
}

/// `precompute.py` `arm_fraction(feats, window)`. The table's `repl`/`sdk` rows are per session kind, not per
/// process mode: a helper's session reads `repl` of its main chat, a print (`-p`) session reads `sdk` — and a print
/// session DOES precompute. This reads `repl`, the row of the seat's main chat every caller here prices;
/// `apply_arm` writes the `sdk` row its own value where a profile sets precompute.runner_arm_fraction, else the
/// same. Claude Code 2.1.358 re-reads the row while the session runs, so a changed word needs no new start.
pub fn arm_fraction(feats: &JsonMap, window: i64) -> f64 {
    if let Some(Value::Object(table)) = feats.get(ARM_TABLE) {
        if !table.is_empty() {
            let ok = table.values().all(|v| {
                v.as_object().is_some_and(|m| {
                    fraction_val(m.get("repl")).is_some() && fraction_val(m.get("sdk")).is_some()
                })
            });
            if ok {
                let entry = table
                    .get(&window.to_string())
                    .or_else(|| table.get("default"))
                    .and_then(Value::as_object);
                if let Some(repl) = entry.and_then(|e| fraction_val(e.get("repl"))) {
                    return repl;
                }
            }
        }
    }
    fraction_val(feats.get(ARM_SCALAR)).unwrap_or(ARM_DEFAULT)
}

fn settings_env(doc: &JsonMap) -> BTreeMap<String, String> {
    let Some(Value::Object(env)) = doc.get("env") else {
        return BTreeMap::new();
    };
    env.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect()
}

/// Python `round(x)` (round half to even) as `i64`.
fn py_round_i64(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// Python `round(x, 1)` (round half to even at 1 decimal place).
fn py_round_1(x: f64) -> f64 {
    (x * 10.0).round_ties_even() / 10.0
}

fn format_commas(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// `precompute.py` `arm_points(env, feats)` -> `Option<(Option<i64>, i64)>`.
pub fn arm_points(
    env: &BTreeMap<String, String>,
    feats: &JsonMap,
) -> Option<(Option<i64>, i64)> {
    let window_str = env
        .get("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let window: i64 = match window_str {
        Some(s) => s.trim().parse::<i64>().ok()?,
        None => 0,
    };
    let pct_str = env
        .get("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let pct: f64 = match pct_str {
        Some(s) => s.trim().parse::<f64>().ok()?,
        None => 0.0,
    };
    if window <= REPLY_RESERVE || !pct.is_finite() {
        return None;
    }
    let w = window - REPLY_RESERVE;
    let compact = if pct > 0.0 && pct <= 100.0 {
        ((w as f64) * pct / 100.0).trunc() as i64
    } else {
        w - COMPACT_MARGIN
    }
    .min(w - COMPACT_MARGIN);
    if window < MIN_ARM_WINDOW {
        return Some((None, compact));
    }
    let frac = arm_fraction(feats, window);
    let arm = (w - py_round_i64((w as f64) * frac)).min(compact);
    Some((Some(arm), compact))
}

pub fn no_head_start(points: Option<(Option<i64>, i64)>) -> bool {
    match points {
        None => false,
        Some((None, _)) => true,
        Some((Some(arm), compact)) => arm >= compact,
    }
}

/// `precompute.py` `head_start_cause(env, points)`.
pub fn head_start_cause(
    env: &BTreeMap<String, String>,
    points: Option<(Option<i64>, i64)>,
) -> Option<String> {
    if !no_head_start(points) {
        return None;
    }
    let (arm, compact) = points?;
    if arm.is_none() {
        return Some(format!(
            "its precompute has no head start: its window is under {} tokens, where precompute never arms",
            format_commas(MIN_ARM_WINDOW)
        ));
    }
    if let Some(pct) = env
        .get("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE")
        .filter(|s| !s.is_empty())
    {
        return Some(format!(
            "its precompute has no head start: CLAUDE_AUTOCOMPACT_PCT_OVERRIDE={pct} puts its compaction at its arm point (about {} tokens), so every compaction pays the whole summary and a relaunch cannot change that",
            format_commas(compact)
        ));
    }
    Some(format!(
        "its precompute has no head start: its compaction point is at or under its arm point (about {} tokens), so every compaction pays the whole summary",
        format_commas(compact)
    ))
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoundaryRow {
    pub at: Option<f64>,
    pub auto: bool,
    pub precomputed: bool,
    pub ms: Option<f64>,
    /// The session's size when it compacted (`preTokens`); None when the row does not say, or was held by an older release.
    pub tokens: Option<i64>,
}

impl BoundaryRow {
    /// This compaction began below the seat's arm point, so no summary could have been ready: not a precompute miss.
    /// Claude Code compacts a session that sat quiet for 54 minutes, before its one-hour cache ends, at whatever size
    /// it has.
    fn under_arm(&self, arm: Option<i64>) -> bool {
        !self.precomputed && matches!((self.tokens, arm), (Some(tokens), Some(arm)) if tokens < arm)
    }
}

/// `precompute.py` `boundary_row(raw)`.
pub fn boundary_row(raw: &[u8]) -> Option<BoundaryRow> {
    let text = String::from_utf8_lossy(raw);
    let Value::Object(d) = serde_json::from_str::<Value>(&text).ok()? else {
        return None;
    };
    if d.get("type").and_then(Value::as_str) != Some("system")
        || d.get("subtype").and_then(Value::as_str) != Some("compact_boundary")
    {
        return None;
    }
    let is_sidechain = match d.get("isSidechain") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        _ => false,
    };
    if is_sidechain {
        return None;
    }
    let meta = d.get("compactMetadata").and_then(Value::as_object);
    let auto = meta
        .and_then(|m| m.get("trigger"))
        .and_then(Value::as_str)
        == Some("auto");
    let precomputed = matches!(
        meta.and_then(|m| m.get("precomputed")),
        Some(Value::Bool(true))
    );
    let ms = meta
        .and_then(|m| m.get("durationMs"))
        .and_then(is_number_non_bool);
    let tokens = meta.and_then(|m| m.get("preTokens")).and_then(Value::as_i64);
    let at = d
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc)
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64);
    Some(BoundaryRow {
        at,
        auto,
        precomputed,
        ms,
        tokens,
    })
}

fn find_subslice_rev(haystack: &[u8], needle: &[u8], end: usize) -> Option<usize> {
    let limit = end.min(haystack.len());
    if needle.is_empty() || needle.len() > limit {
        return None;
    }
    let start_max = limit - needle.len();
    for i in (0..=start_max).rev() {
        if &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
    }
    None
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
}

fn tail_hash_at(fh: &File, end: u64) -> Option<u64> {
    let n = end.min(TAIL_WINDOW_BYTES) as usize;
    let mut buf = [0u8; TAIL_WINDOW_BYTES as usize];
    if n > 0 && fh.read_exact_at(&mut buf[..n], end - n as u64).is_err() {
        return None;
    }
    Some(fnv1a_64(&buf[..n]))
}

/// `precompute.py` `auto_compactions(path, want, since, budget, end)` -> `(rows newest first, complete)`.
pub fn auto_compactions(
    path: &Path,
    want: usize,
    since: Option<f64>,
    budget: usize,
    end: Option<u64>,
) -> (Vec<BoundaryRow>, bool) {
    let fh = match open_no_follow(path, fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(_) => return (Vec::new(), false),
    };
    if !fh.metadata().is_ok_and(|m| m.is_file()) {
        return (Vec::new(), false);
    }
    let mut out = Vec::new();
    let Ok(file_len) = fh.metadata().map(|m| m.len()) else {
        return (out, false);
    };
    let mut pos = match end {
        Some(e) => e.min(file_len),
        None => file_len,
    };
    let floor = pos.saturating_sub(budget as u64);
    let mut carry: Vec<u8> = Vec::new();
    while pos > floor {
        let n = (CHUNK as u64).min(pos - floor) as usize;
        pos -= n as u64;
        let mut buf = vec![0u8; n];
        if fh.read_exact_at(&mut buf, pos).is_err() {
            return (out, false);
        }
        if file_len >= COLD_FADVISE_BYTES {
            fadvise_dontneed_range(&fh, pos, n as u64);
        }
        buf.extend_from_slice(&carry);
        carry.clear();
        let data: &[u8] = if pos > 0 {
            if let Some(cut) = buf.iter().position(|&b| b == b'\n') {
                carry = buf[..cut].to_vec();
                &buf[cut + 1..]
            } else {
                carry = buf;
                continue;
            }
        } else {
            &buf
        };
        if newest_rows(data, want, since, &mut out) {
            return (out, true);
        }
    }
    (out, pos == 0)
}

/// The auto compactions of `data`, whole lines, onto `out`, newest first: true once it holds `want` or met one before `since`.
fn newest_rows(data: &[u8], want: usize, since: Option<f64>, out: &mut Vec<BoundaryRow>) -> bool {
    let mut scan_end = data.len();
    while let Some(i) = find_subslice_rev(data, BOUNDARY, scan_end) {
        let lo = data[..i].iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
        let hi = data[i..].iter().position(|&b| b == b'\n').map_or(data.len(), |p| i + p);
        scan_end = lo;
        let Some(row) = boundary_row(&data[lo..hi]) else {
            continue;
        };
        if since.zip(row.at).is_some_and(|(since, at)| at < since) {
            return true;
        }
        if row.auto {
            out.push(row);
            if out.len() >= want {
                return true;
            }
        }
    }
    false
}

/// [`auto_compactions`] of a transcript a cold-file cleaner packed, in part or whole: the last `budget` bytes of all its rows.
fn packed_compactions(path: &Path, want: usize, budget: usize) -> io::Result<(Vec<BoundaryRow>, bool)> {
    let (bytes, cut) = transcript::tail(path, budget as u64)?;
    let line = |at: Option<usize>| at.map_or(0, |p| p + 1);
    let from = if cut { line(bytes.iter().position(|&b| b == b'\n')) } else { 0 };
    let to = line(bytes.iter().rposition(|&b| b == b'\n')).max(from);
    let mut out = Vec::new();
    let done = newest_rows(&bytes[from..to], want, None, &mut out);
    Ok((out, done || !cut))
}

#[derive(Debug, Clone)]
struct CursorEntry {
    dev: u64,
    ino: u64,
    offset: u64,
    tail_hash: u64,
    rows: Vec<BoundaryRow>, // oldest first
    last_seen: u64,
}

impl CursorEntry {
    fn same_cursor(&self, other: &Self) -> bool {
        self.dev == other.dev
            && self.ino == other.ino
            && self.offset == other.offset
            && self.tail_hash == other.tail_hash
            && self.rows == other.rows
    }
}

fn parse_boundary_row(v: &Value) -> Option<BoundaryRow> {
    let obj = v.as_object()?;
    let at = match obj.get("at") {
        None | Some(Value::Null) => None,
        Some(n) => Some(is_number_non_bool(n)?),
    };
    let auto = obj.get("auto")?.as_bool()?;
    let precomputed = obj.get("precomputed")?.as_bool()?;
    let ms = match obj.get("ms") {
        None | Some(Value::Null) => None,
        Some(n) => Some(is_number_non_bool(n)?),
    };
    Some(BoundaryRow {
        at,
        auto,
        precomputed,
        ms,
        tokens: obj.get("tokens").and_then(Value::as_i64),
    })
}

fn boundary_row_to_value(row: &BoundaryRow) -> Value {
    let mut m = Map::new();
    m.insert(
        "at".into(),
        row.at
            .filter(|f| f.is_finite())
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    m.insert("auto".into(), Value::Bool(row.auto));
    m.insert("precomputed".into(), Value::Bool(row.precomputed));
    if let Some(tokens) = row.tokens {
        m.insert("tokens".into(), Value::from(tokens));
    }
    m.insert(
        "ms".into(),
        row.ms
            .filter(|f| f.is_finite())
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    Value::Object(m)
}

fn load_outcomes_checkpoint(
    path: &Path,
    want: usize,
) -> io::Result<HashMap<PathBuf, CursorEntry>> {
    let (raw, _) = read_no_follow(path, OUTCOMES_CKPT_MAX_BYTES, false)?;
    let doc: Value = serde_json::from_slice(&raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "checkpoint not object"))?;
    if obj.get("schema").and_then(Value::as_i64) != Some(OUTCOMES_CKPT_SCHEMA) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "checkpoint schema mismatch",
        ));
    }
    if obj.get("want").and_then(Value::as_u64) != Some(want as u64) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "checkpoint window mismatch",
        ));
    }
    let cursors_obj = obj
        .get("cursors")
        .and_then(Value::as_object)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "checkpoint missing cursors"))?;
    if cursors_obj.len() > MAX_OUTCOMES_CURSORS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "checkpoint exceeds cursor cap",
        ));
    }
    let mut out = HashMap::with_capacity(cursors_obj.len());
    for (path_str, entry_val) in cursors_obj {
        let entry = entry_val
            .as_object()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cursor not object"))?;
        let dev = entry
            .get("dev")
            .and_then(Value::as_u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cursor missing dev"))?;
        let ino = entry
            .get("ino")
            .and_then(Value::as_u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cursor missing ino"))?;
        let offset = entry
            .get("offset")
            .and_then(Value::as_u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cursor missing offset"))?;
        let tail_hex = entry
            .get("tail_hash")
            .and_then(Value::as_str)
            .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "cursor invalid tail_hash")
            })?;
        let tail_hash = u64::from_str_radix(tail_hex, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cursor invalid tail_hash"))?;
        let rows_arr = entry
            .get("rows")
            .and_then(Value::as_array)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cursor missing rows"))?;
        if rows_arr.len() > want {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cursor rows exceed want",
            ));
        }
        let mut rows = Vec::with_capacity(rows_arr.len());
        for rv in rows_arr {
            let row = parse_boundary_row(rv).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "cursor invalid boundary row")
            })?;
            rows.push(row);
        }
        out.insert(
            PathBuf::from(path_str),
            CursorEntry {
                dev,
                ino,
                offset,
                tail_hash,
                rows,
                last_seen: 0,
            },
        );
    }
    Ok(out)
}

pub struct Outcomes {
    want: usize,
    cursors: HashMap<PathBuf, CursorEntry>,
    /// `(dev, ino) -> path of the cursor entry that owns this inode`. Multi-profile homes symlink
    /// `<profile>/projects` to one shared tree, so the same transcript is read through diverging
    /// path aliases; aliasing each `(dev, ino)` back to its owning path lets every alias resume
    /// the same cursor (O(delta)) instead of missing on the uncanonicalized `PathBuf` key and
    /// re-running a cold full `budget` scan.
    inode_owners: HashMap<(u64, u64), PathBuf>,
    checkpoint: Option<PathBuf>,
    dirty: bool,
    touch: u64,
    pub paths: HashMap<(PathBuf, String), Option<PathBuf>>,
    pub whole: HashMap<PathBuf, bool>,
    pub bytes_read: u64,
}

impl Outcomes {
    pub fn new(want: usize) -> Self {
        Self {
            want,
            cursors: HashMap::new(),
            inode_owners: HashMap::new(),
            checkpoint: None,
            dirty: false,
            touch: 0,
            paths: HashMap::new(),
            whole: HashMap::new(),
            bytes_read: 0,
        }
    }

    /// Remember that `(dev, ino)` is owned by the cursor at `owner`.
    fn note_inode_owner(&mut self, dev: u64, ino: u64, owner: &Path) {
        self.inode_owners.insert((dev, ino), owner.to_path_buf());
    }

    /// Forget the cursor at `path` and its inode ownership if `path` currently owns it.
    fn drop_cursor(&mut self, path: &Path) -> bool {
        let Some(removed) = self.cursors.remove(path) else {
            return false;
        };
        if self
            .inode_owners
            .get(&(removed.dev, removed.ino))
            .map(PathBuf::as_path)
            == Some(path)
        {
            self.inode_owners.remove(&(removed.dev, removed.ino));
        }
        true
    }

    /// Drop every cursor (and `whole` flag) whose inode is `(dev, ino)`, including alias paths
    /// that share the inode with `path`. Returns whether any cursor was dropped.
    fn drop_inodes(&mut self, dev: u64, ino: u64) -> bool {
        let before = self.cursors.len();
        self.cursors.retain(|p, c| {
            let same = c.dev == dev && c.ino == ino;
            if same {
                self.whole.remove(p);
            }
            !same
        });
        self.inode_owners.remove(&(dev, ino));
        self.cursors.len() != before
    }

    fn with_checkpoint(mut self, checkpoint: PathBuf) -> Self {
        use std::collections::hash_map::Entry;

        let loaded = load_outcomes_checkpoint(&checkpoint, self.want).unwrap_or_default();
        // A legacy checkpoint can have one saved history per path, even when
        // several paths name the same inode. Identical histories can share a
        // cursor. For disagreements neither offset nor path orders freshness;
        // leave the inode uncached so the next read scans the transcript once.
        let mut by_inode: HashMap<(u64, u64), Option<(PathBuf, CursorEntry)>> =
            HashMap::with_capacity(loaded.len());
        let mut needs_save = false;
        for (path, entry) in loaded {
            match by_inode.entry((entry.dev, entry.ino)) {
                Entry::Vacant(slot) => {
                    slot.insert(Some((path, entry)));
                }
                Entry::Occupied(mut slot) => {
                    needs_save = true;
                    match slot.get_mut() {
                        Some((cur_path, cur)) if cur.same_cursor(&entry) => {
                            if path < *cur_path {
                                *cur_path = path;
                            }
                        }
                        ambiguous => *ambiguous = None,
                    }
                }
            }
        }
        self.cursors.clear();
        self.inode_owners.clear();
        for (key, saved) in by_inode {
            if let Some((path, entry)) = saved {
                self.inode_owners.insert(key, path.clone());
                self.cursors.insert(path, entry);
            }
        }
        self.checkpoint = Some(checkpoint);
        self.dirty = needs_save;
        self
    }

    /// Drop what is held of `path` (and any alias sharing its inode): the next read of it is cold.
    fn forget(&mut self, path: &Path) {
        self.whole.remove(path);
        let mut dropped = self.drop_cursor(path);
        // fail-open-allow: best-effort alias inode invalidation; `path`'s own cursor is already dropped and an unreadable path cannot resume.
        if let Ok(st) = fs::symlink_metadata(path) {
            if st.file_type().is_file() && self.drop_inodes(st.dev(), st.ino()) {
                dropped = true;
            }
        }
        if dropped {
            self.dirty = true;
        }
    }

    pub fn read(&mut self, path: &Path, budget: usize) -> Vec<BoundaryRow> {
        let fh = match open_no_follow(path, fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(_) => {
                if self.drop_cursor(path) {
                    self.dirty = true;
                }
                self.whole.remove(path);
                return Vec::new();
            }
        };
        let Ok(st) = fh.metadata() else {
            if self.drop_cursor(path) {
                self.dirty = true;
            }
            self.whole.remove(path);
            return Vec::new();
        };
        if !st.is_file() {
            if self.drop_cursor(path) {
                self.dirty = true;
            }
            self.whole.remove(path);
            return Vec::new();
        }
        let dev = st.dev();
        let ino = st.ino();
        let size = st.size();

        // If `path` already holds a cursor for a different inode (file rotated/replaced at `path`),
        // release that stale path->old_inode binding first so `inode_owners` never keeps a dangling
        // pointer to `path` and so we can still adopt a sibling cursor for the new `(dev, ino)`.
        if self
            .cursors
            .get(path)
            .is_some_and(|held| held.dev != dev || held.ino != ino)
        {
            self.drop_cursor(path);
            self.whole.remove(path);
            self.dirty = true;
        }

        // Resolve the cursor for this inode across symlinked profile aliases: `path` may hold no
        // cursor of its own while a sibling alias path holds the same `(dev, ino)` cursor. When
        // that happens, adopt the sibling's entry (and `whole` flag) under `path` so every alias
        // resumes the same cursor (O(delta)) instead of triggering a cold full scan per alias.
        if !self.cursors.contains_key(path) {
            let adopted = self
                .inode_owners
                .get(&(dev, ino))
                .cloned()
                .and_then(|owner| {
                    let entry = self.cursors.remove(owner.as_path())?;
                    if entry.dev == dev && entry.ino == ino {
                        Some((owner, entry))
                    } else {
                        self.cursors.insert(owner, entry);
                        None
                    }
                });
            if let Some((owner, entry)) = adopted {
                if let Some(whole) = self.whole.remove(owner.as_path()) {
                    self.whole.insert(path.to_path_buf(), whole);
                }
                self.cursors.insert(path.to_path_buf(), entry);
                self.note_inode_owner(dev, ino, path);
            } else {
                return self.cold_scan(&fh, path, dev, ino, size, budget);
            }
        }

        let valid_resume = self.cursors.get(path).is_some_and(|held| {
            held.dev == dev
                && held.ino == ino
                && size >= held.offset
                && (size == held.offset || !transcript::is_packed(path))
                && (size - held.offset) <= (budget as u64)
                && tail_hash_at(&fh, held.offset) == Some(held.tail_hash)
        });

        if valid_resume {
            if let Some(held) = self.cursors.get_mut(path) {
                self.touch = self.touch.saturating_add(1);
                held.last_seen = self.touch;
                if held.offset == size {
                    return held.rows.clone();
                }
            }
            if let Some(held) = self.cursors.get(path).cloned() {
                let next = self.advance_file(&fh, dev, ino, held.clone(), size);
                let changed = !next.same_cursor(&held);
                let rows = next.rows.clone();
                self.cursors.insert(path.to_path_buf(), next);
                self.note_inode_owner(dev, ino, path);
                if changed {
                    self.dirty = true;
                }
                return rows;
            }
        }

        // The held cursor is stale (truncated, rotated, rewritten, or tail mismatch): drop every
        // cursor for this inode and re-scan cold once.
        if self.drop_inodes(dev, ino) {
            self.dirty = true;
        }
        self.cold_scan(&fh, path, dev, ino, size, budget)
    }

    /// Cold full-window scan of `path` up to `size`, storing the fresh cursor under `path`. A packed transcript's cursor
    /// stands at the packed file's end: that file is read again only when it is another.
    fn cold_scan(
        &mut self,
        fh: &File,
        path: &Path,
        dev: u64,
        ino: u64,
        size: u64,
        budget: usize,
    ) -> Vec<BoundaryRow> {
        let packed = transcript::is_packed(path);
        let end = if packed { size } else { Self::line_end_file(fh, size, budget as u64) };
        let Some(tail_hash) = tail_hash_at(fh, end) else {
            return Vec::new();
        };
        let (mut got, complete) = if packed || transcript::tail_is_packed(path, size > budget as u64) {
            let Ok(read) = packed_compactions(path, self.want, budget) else {
                self.whole.remove(path);
                return Vec::new(); // as a plain one that does not open: no rows, and never known whole
            };
            // A row written since `size` was read is among these and past the cursor, where the next read would count it twice.
            if !fs::symlink_metadata(path).is_ok_and(|m| (m.dev(), m.ino(), m.size()) == (dev, ino, size)) {
                return read.0.into_iter().rev().collect();
            }
            read
        } else {
            auto_compactions(path, self.want, None, budget, Some(end))
        };
        self.whole.insert(path.to_path_buf(), complete);
        self.bytes_read += end.min(budget as u64);
        got.reverse();
        self.touch = self.touch.saturating_add(1);
        let next = CursorEntry {
            dev,
            ino,
            offset: end,
            tail_hash,
            rows: got,
            last_seen: self.touch,
        };
        let changed = self
            .cursors
            .get(path)
            .is_none_or(|prev| !prev.same_cursor(&next));
        let rows = next.rows.clone();
        if self
            .cursors
            .get(path)
            .is_some_and(|prev| prev.dev != dev || prev.ino != ino)
        {
            self.drop_cursor(path);
        }
        self.cursors.insert(path.to_path_buf(), next);
        self.note_inode_owner(dev, ino, path);
        if changed {
            self.dirty = true;
        }
        rows
    }

    fn line_end_file(fh: &File, size: u64, budget: u64) -> u64 {
        let floor = size.saturating_sub(budget);
        let mut pos = size;
        let mut step = LINE_END_PROBE as u64;
        while pos > floor {
            let n = step.min(pos - floor) as usize;
            let start = pos - (n as u64);
            let mut buf = vec![0u8; n];
            if fh.read_exact_at(&mut buf, start).is_err() {
                return 0;
            }
            if step == (CHUNK as u64) && size >= COLD_FADVISE_BYTES {
                fadvise_dontneed_range(fh, start, n as u64);
            }
            if let Some(cut) = buf.iter().rposition(|&b| b == b'\n') {
                return start + (cut as u64) + 1;
            }
            pos = start;
            step = CHUNK as u64;
        }
        0
    }

    fn advance_file(
        &mut self,
        fh: &File,
        dev: u64,
        ino: u64,
        held: CursorEntry,
        size: u64,
    ) -> CursorEntry {
        let mut rows = held.rows.clone();
        let offset = held.offset;
        if size <= offset {
            return held;
        }
        let to_read = (size - offset) as usize;
        let mut data = vec![0u8; to_read];
        if fh.read_exact_at(&mut data, offset).is_err() {
            return held;
        }
        self.bytes_read += data.len() as u64;
        let Some(cut) = data.iter().rposition(|&b| b == b'\n') else {
            return held;
        };
        for line in data[..cut].split(|&b| b == b'\n') {
            if line.windows(BOUNDARY.len()).any(|w| w == BOUNDARY) {
                if let Some(row) = boundary_row(line) {
                    if row.auto {
                        rows.push(row);
                    }
                }
            }
        }
        if rows.len() > self.want {
            let drop_n = rows.len() - self.want;
            rows.drain(0..drop_n);
        }
        let new_offset = offset + (cut as u64) + 1;
        let new_tail_hash = if cut + 1 >= TAIL_WINDOW_BYTES as usize {
            fnv1a_64(&data[cut + 1 - TAIL_WINDOW_BYTES as usize..cut + 1])
        } else {
            let Some(h) = tail_hash_at(fh, new_offset) else {
                return held;
            };
            h
        };
        self.touch = self.touch.saturating_add(1);
        CursorEntry {
            dev,
            ino,
            offset: new_offset,
            tail_hash: new_tail_hash,
            rows,
            last_seen: self.touch,
        }
    }

    fn prune_and_bound(&mut self) {
        self.cursors
            .retain(|path, _| fs::symlink_metadata(path).is_ok());
        self.inode_owners.retain(|&(dev, ino), owner| {
            self.cursors
                .get(owner.as_path())
                .is_some_and(|c| c.dev == dev && c.ino == ino)
        });
        if self.cursors.len() <= MAX_OUTCOMES_CURSORS {
            return;
        }
        let mut by_age: Vec<(u64, PathBuf)> = self
            .cursors
            .iter()
            .map(|(p, c)| (c.last_seen, p.clone()))
            .collect();
        by_age.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let drop_n = self.cursors.len() - MAX_OUTCOMES_CURSORS;
        for (_, path) in by_age.into_iter().take(drop_n) {
            self.drop_cursor(&path);
            self.whole.remove(&path);
        }
    }

    // writes: fleet's own
    fn save_if_dirty(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(ckpt) = self.checkpoint.clone() else {
            self.dirty = false;
            return;
        };
        self.prune_and_bound();
        let mut cursors_map = Map::new();
        for (path, entry) in &self.cursors {
            let Some(key) = path.to_str() else {
                continue;
            };
            let mut m = Map::new();
            m.insert("dev".into(), Value::from(entry.dev));
            m.insert("ino".into(), Value::from(entry.ino));
            m.insert("offset".into(), Value::from(entry.offset));
            m.insert(
                "tail_hash".into(),
                Value::String(format!("{:016x}", entry.tail_hash)),
            );
            m.insert(
                "rows".into(),
                Value::Array(entry.rows.iter().map(boundary_row_to_value).collect()),
            );
            cursors_map.insert(key.to_string(), Value::Object(m));
        }
        let mut doc = Map::new();
        doc.insert("schema".into(), Value::from(OUTCOMES_CKPT_SCHEMA));
        doc.insert("want".into(), Value::from(self.want as u64));
        doc.insert("cursors".into(), Value::Object(cursors_map));
        if let Some(parent) = ckpt.parent().filter(|p| !p.as_os_str().is_empty()) {
            if fs::create_dir_all(parent).is_err() {
                return;
            }
        }
        if let Ok(bytes) = serde_json::to_vec(&Value::Object(doc)) {
            if replace_atomic(&ckpt, &bytes, ReplaceOptions { mode: 0o600 }).is_ok() {
                self.dirty = false;
            }
        }
    }
}

/// `precompute.py` `summary(rows)` -> `{n, precomputed, median_s, max_s}` or `None`.
/// The outcome sensor's fields on one seat row, from its newest auto compactions (`rows`, as `Outcomes::read` keeps them):
/// `last_at` and `last_precomputed` of the newest, `missed` (not precomputed within `window_s` of `now`) and their
/// `missed_median_s`, `flag` (every forced flag true in the home's cached flags; null when its config does not read), and
/// `red` when the newest was not precomputed. A seat with no compaction read has no verdict: nothing is said of it. A
/// compaction that began under `arm`, the seat's arm point, is left out of all of these and counted in `under_arm`.
pub fn sense(row: &mut JsonMap, rows: &[BoundaryRow], arm: Option<i64>, home: &Path, force: &[String], now: f64, window_s: f64) {
    let feats = read_flags(&config_path(home)).0;
    sense_with_flags(row, rows, arm, home, feats.as_ref(), force, now, window_s);
}

#[allow(clippy::too_many_arguments)]
fn sense_with_flags(
    row: &mut JsonMap,
    rows: &[BoundaryRow],
    arm: Option<i64>,
    home: &Path,
    feats: Option<&JsonMap>,
    force: &[String],
    now: f64,
    window_s: f64,
) {
    let (under, rows): (Vec<&BoundaryRow>, Vec<&BoundaryRow>) = rows.iter().partition(|r| r.under_arm(arm));
    let under = under.iter().filter(|r| r.at.is_some_and(|at| now - at <= window_s)).count();
    if under > 0 {
        row.insert("under_arm".into(), Value::from(under as i64));
    }
    let newest = rows.iter().filter(|r| r.at.is_some()).max_by(|a, b| a.at.unwrap_or(0.0).total_cmp(&b.at.unwrap_or(0.0)));
    let mut missed: Vec<f64> = rows
        .iter()
        .filter(|r| !r.precomputed && r.at.is_some_and(|at| now - at <= window_s))
        .filter_map(|r| r.ms.map(|ms| ms / 1000.0))
        .collect();
    missed.sort_by(|a, b| a.total_cmp(b));
    let count = rows.iter().filter(|r| !r.precomputed && r.at.is_some_and(|at| now - at <= window_s)).count();
    let median = (!missed.is_empty()).then(|| {
        let mid = missed.len() / 2;
        if missed.len() % 2 == 1 { missed[mid] } else { (missed[mid - 1] + missed[mid]) / 2.0 }
    });
    let flag = feats.map(|f| all_true(Some(f), force));
    row.insert("last_at".into(), newest.and_then(|r| r.at).map(Value::from).unwrap_or(Value::Null));
    row.insert("last_precomputed".into(), newest.map(|r| Value::Bool(r.precomputed)).unwrap_or(Value::Null));
    row.insert("missed".into(), Value::from(count as i64));
    row.insert("missed_median_s".into(), median.map(|m| Value::from(py_round_1(m))).unwrap_or(Value::Null));
    row.insert("flag".into(), flag.map(Value::Bool).unwrap_or(Value::Null));
    let red = newest.filter(|r| !r.precomputed).map(|r| {
        let took = r.ms.map_or("?".to_string(), |ms| fleetd_infra::pyjson::float_repr(py_round_1(ms / 1000.0)));
        let said = match flag {
            Some(true) => "true".to_string(),
            Some(false) => "false".to_string(),
            None => "UNKNOWN (its config does not read)".to_string(),
        };
        format!(
            "its newest auto compaction ({}) was not precomputed and took {took} s; {} of its compactions in the last {} s were not; its home {} reads {} {said}",
            r.at.map_or("?".into(), gmtime_ymd_hm),
            count,
            window_s as i64,
            home.display(),
            force.join(", "),
        )
    });
    row.insert("red".into(), red.map(Value::String).unwrap_or(Value::Null));
}

/// The red a seat's row is paged for: none while its launch words give precompute no head start (`arm_cause`), because then
/// every compaction runs without it by design and `fleet precompute status` says so. None either for a compaction older
/// than `window_s` (`precompute.outcome_window_s`), or one with no readable time: a page asks for an act now, and a sensor
/// that first sees a seat late (a restart, a checkpoint read again) would page yesterday's. The status still shows it.
fn slow_red(row: &JsonMap, now: f64, window_s: f64) -> Option<&str> {
    let red = row.get("red").and_then(Value::as_str)?;
    let recent = row.get("last_at").and_then(Value::as_f64).is_some_and(|at| now - at <= window_s);
    (recent && !row.get("arm_cause").is_some_and(Value::is_string)).then_some(red)
}

pub fn summary(rows: &[BoundaryRow]) -> Option<JsonMap> {
    if rows.is_empty() {
        return None;
    }
    let mut stalls: Vec<f64> = rows
        .iter()
        .filter_map(|r| r.ms.map(|ms| ms / 1000.0))
        .collect();
    stalls.sort_by(|a, b| a.total_cmp(b));
    let median = if stalls.is_empty() {
        None
    } else {
        let mid = stalls.len() / 2;
        if stalls.len() % 2 == 1 {
            Some(stalls[mid])
        } else {
            Some((stalls[mid - 1] + stalls[mid]) / 2.0)
        }
    };
    let mut m = Map::new();
    m.insert("n".into(), Value::from(rows.len() as i64));
    m.insert(
        "precomputed".into(),
        Value::from(rows.iter().filter(|r| r.precomputed).count() as i64),
    );
    m.insert(
        "median_s".into(),
        match median {
            Some(v) => Value::from(py_round_1(v)),
            None => Value::Null,
        },
    );
    m.insert(
        "max_s".into(),
        match stalls.last() {
            Some(&v) => Value::from(py_round_1(v)),
            None => Value::Null,
        },
    );
    Some(m)
}

// ---------------------------------------------------------------------------
// `/proc` helpers (zero `unsafe`, bounded reads)
// ---------------------------------------------------------------------------

fn proc_starttime(pid: i64, proc_root: &Path) -> Option<i64> {
    if pid <= 0 {
        return None;
    }
    let raw = read_bounded(&proc_root.join(pid.to_string()).join("stat"), MAX_PROC_BYTES).ok()?;
    let rparen = raw.iter().rposition(|&b| b == b')')?;
    if rparen + 2 > raw.len() {
        return None;
    }
    let fields: Vec<&[u8]> = raw[rparen + 2..]
        .split(|b: &u8| b" \t\n\r\x0b\x0c".contains(b))
        .filter(|f| !f.is_empty())
        .collect();
    if fields.first().copied() == Some(&b"Z"[..]) {
        return None;
    }
    std::str::from_utf8(fields.get(19)?).ok()?.parse::<i64>().ok()
}

fn proc_alive_ticks(pid: Option<i64>, identity: Option<&str>, proc_root: &Path) -> Option<i64> {
    let pid = pid.filter(|&p| p > 0)?;
    let now = proc_starttime(pid, proc_root)?;
    let ident = identity.filter(|s| !s.is_empty())?;
    (ident == format!("proc:{now}")).then_some(now)
}

fn proc_alive(pid: Option<i64>, identity: Option<&str>, proc_root: &Path) -> Option<bool> {
    let pid = pid.filter(|&p| p > 0)?;
    let now = proc_starttime(pid, proc_root)?;
    let ident = identity.filter(|s| !s.is_empty())?;
    Some(ident == format!("proc:{now}"))
}

fn proc_read_environ(pid: i64, proc_root: &Path) -> Option<BTreeMap<String, String>> {
    let raw =
        read_bounded(&proc_root.join(pid.to_string()).join("environ"), MAX_PROC_BYTES).ok()?;
    if raw.is_empty() {
        return None;
    }
    let mut env = BTreeMap::new();
    for pair in raw.split(|&b| b == 0) {
        if let Some(eq) = pair.iter().position(|&b| b == b'=') {
            let key = String::from_utf8_lossy(&pair[..eq]).into_owned();
            let val = String::from_utf8_lossy(&pair[eq + 1..]).into_owned();
            env.insert(key, val);
        }
    }
    Some(env)
}

fn which_program(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        if let Ok(meta) = fs::metadata(p) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return Some(p.to_path_buf());
            }
        }
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if let Ok(meta) = fs::metadata(&cand) {
            if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
                return Some(cand);
            }
        }
    }
    None
}

fn default_run_headless(
    program: &str,
    scratch: &Path,
    env: &BTreeMap<String, String>,
    timeout_s: u64,
) -> Result<i32, FetchRunError> {
    let mut cmd = Command::new(program);
    cmd.args(["-p", ""])
        .current_dir(scratch)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    fleetd_infra::nofile::restore_in_child(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| FetchRunError::Io(e.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_s.clamp(1, 600));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code().unwrap_or(-1)),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(FetchRunError::TimedOut(timeout_s));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(FetchRunError::Io(e.to_string()));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Refresher inner state & watch marks
// ---------------------------------------------------------------------------

type FlagsRead = (Option<Arc<JsonMap>>, Option<f64>, Option<String>);

/// Hard cap on stat-keyed `.claude.json` flag cache entries held by `RefresherState`.
const FLAG_CACHE_MAX: usize = 512;

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let st = fs::metadata(path).ok()?;
    st.is_file().then(|| FileStamp::from_meta(&st))
}

/// What `read` says of the file at `path`, held by its stamp in `cache`: an unchanged file is not read again, and one
/// rewritten while it was read is not held. A missing file or a failed read never caches a fallback.
fn stamped<T: Clone>(
    cache: &mut HashMap<PathBuf, (FileStamp, T)>,
    path: &Path,
    read: impl FnOnce(&Path) -> Option<T>,
) -> Option<T> {
    let Some(stamp) = file_stamp(path) else {
        cache.remove(path);
        return None;
    };
    if let Some((_, held)) = cache.get(path).filter(|(at, _)| *at == stamp) {
        return Some(held.clone());
    }
    let val = read(path)?;
    if file_stamp(path) == Some(stamp) {
        if cache.len() >= FLAG_CACHE_MAX && !cache.contains_key(path) {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), (stamp, val.clone()));
    }
    Some(val)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WatchMark {
    HomePresent(String, u64, u64, i64, i64),
    HomeMissing(String),
    SeatDir(String, String),
}

#[derive(Default)]
struct RefresherState {
    watched: Option<Vec<WatchMark>>,
    envs: HashMap<(i64, i64), BTreeMap<String, String>>,
    last_guard: Option<f64>,
    covered: Option<BTreeMap<String, bool>>,
    seen_pids: BTreeMap<String, i64>,
    stamps: HashMap<i64, Option<i64>>,
    last_report: Option<JsonMap>,
    /// Bounded stat-keyed flags and compaction defaults, reused across guard passes, seat outcome checks,
    /// and (when shared via [`SharedHomes`]) the `timer:kernel:source:latch` [`Detector`].
    homes: SharedHomes,
    /// Stat-keyed cache for `<global>/.state/precompute.json` (avoids re-reading on every 15s watch tick).
    state_cache: Option<(FileStamp, JsonMap)>,
}

pub struct PrecomputeRefresher {
    global_dir: PathBuf,
    user_home: PathBuf,
    proc_root: PathBuf,
    setting: SettingsFn,
    seat_names: SeatNamesFn,
    seat_record: SeatRecordFn,
    post: PostFn,
    run: RunFn,
    /// Shared pass lock: held by both the background tick loop and `fleet precompute refresh`.
    arm: Option<ArmFn>,
    /// How many helpers of a seat run now; unbound, none is counted.
    helpers: Option<HelpersFn>,
    inner: Mutex<RefresherState>,
    outcomes: Mutex<Outcomes>,
}

impl PrecomputeRefresher {
    pub fn new(
        global_dir: PathBuf,
        user_home: PathBuf,
        setting: SettingsFn,
        seat_names: SeatNamesFn,
        seat_record: SeatRecordFn,
        post: PostFn,
    ) -> Self {
        Self::with_overrides(
            global_dir,
            user_home,
            PathBuf::from("/proc"),
            setting,
            seat_names,
            seat_record,
            post,
            Arc::new(default_run_headless),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_overrides(
        global_dir: PathBuf,
        user_home: PathBuf,
        proc_root: PathBuf,
        setting: SettingsFn,
        seat_names: SeatNamesFn,
        seat_record: SeatRecordFn,
        post: PostFn,
        run: RunFn,
    ) -> Self {
        let outcomes_path = global_dir.join(".state").join(OUTCOMES_STATE);
        Self {
            global_dir,
            user_home,
            proc_root,
            setting,
            seat_names,
            seat_record,
            post,
            run,
            arm: None,
            helpers: None,
            inner: Mutex::new(RefresherState::default()),
            outcomes: Mutex::new(Outcomes::new(STATUS_WINDOW).with_checkpoint(outcomes_path)),
        }
    }

    /// Share a stat-keyed home flag/settings cache (`SharedHomes`) with [`Detector`] so a rewritten
    /// `.claude.json` already read by this refresher's watch pass is not read a second time by `source:latch`.
    pub fn with_shared_homes(self, homes: SharedHomes) -> Self {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).homes = homes;
        self
    }

    /// Read a seat's head start through `arm`, asked only while `compaction.profile_of` has a word; without it, and else, the
    /// words of `precompute.arm_fractions` alone say it.
    pub fn with_arm(mut self, arm: ArmFn) -> Self {
        self.arm = Some(arm);
        self
    }

    /// Count a seat's running helpers through `helpers`, so no row advises a relaunch that would cut them.
    pub fn with_helpers(mut self, helpers: HelpersFn) -> Self {
        self.helpers = Some(helpers);
        self
    }

    fn seat_helpers(&self, seat: &str) -> Option<usize> {
        self.helpers.as_ref().and_then(|count| count(seat))
    }

    // -- settings helpers ---------------------------------------------------

    fn setting_bool(&self, key: &str, default: bool) -> bool {
        (self.setting)(key)
            .and_then(|v| v.as_bool())
            .unwrap_or(default)
    }

    fn setting_i64(&self, key: &str, default: i64) -> i64 {
        (self.setting)(key)
            .and_then(|v| is_number_non_bool(&v).map(|f| f as i64))
            .unwrap_or(default)
    }

    fn setting_str(&self, key: &str, default: &str) -> String {
        (self.setting)(key)
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_else(|| default.to_string())
    }

    pub fn words(&self, key: &str) -> Vec<String> {
        let default: &[&str] = match key {
            "precompute.force_flags" => &["tengu_sepia_moth"],
            "precompute.seats" | "precompute.proxy_seats" => &["all"],
            "precompute.exclude_seats" => &["none"],
            _ => &[],
        };
        let raw: Vec<String> = match (self.setting)(key) {
            Some(Value::Array(items)) => items
                .into_iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect(),
            Some(Value::String(s)) => {
                s.split_whitespace().map(String::from).collect()
            }
            _ => default.iter().map(|s| (*s).to_string()).collect(),
        };
        raw.into_iter()
            .filter(|w| !w.is_empty() && w != "none")
            .collect()
    }

    fn opted_in(&self, seat: Option<&str>, family: Option<&str>, proxy: bool) -> bool {
        precompute_opted_in(
            seat,
            family,
            proxy,
            &self.words("precompute.seats"),
            &self.words("precompute.proxy_seats"),
            &self.words("precompute.exclude_seats"),
        )
    }

    fn notify_seat(&self) -> String {
        let s = self.setting_str("precompute.notify_seat", "");
        if s.is_empty() {
            "?".into()
        } else {
            s
        }
    }

    fn tail_bytes(&self) -> usize {
        let raw = self.setting_i64("bones.latch.tail_bytes", DEFAULT_TAIL_BYTES as i64);
        (raw.max(0) as usize).clamp(MIN_TAIL_BYTES, MAX_TAIL_BYTES)
    }

    pub fn watch_s(&self) -> f64 {
        let s = self.setting_i64("bones.precompute.watch_s", 15);
        (s as f64).clamp(1.0, 600.0)
    }

    // -- state file (`<global>/.state/precompute.json`) ---------------------

    pub fn state_path(&self) -> PathBuf {
        state_path_at(&self.global_dir)
    }

    pub fn read_state(&self) -> JsonMap {
        read_state_at(&self.global_dir)
    }

    fn read_state_cached(&self, state: &mut RefresherState) -> JsonMap {
        let path = self.state_path();
        if let Some(stamp) = file_stamp(&path) {
            if let Some((cached_stamp, cached_doc)) = &state.state_cache {
                if *cached_stamp == stamp {
                    return cached_doc.clone();
                }
            }
            let doc = self.read_state();
            if file_stamp(&path) == Some(stamp) {
                state.state_cache = Some((stamp, doc.clone()));
            }
            return doc;
        }
        state.state_cache = None;
        self.read_state()
    }

    fn read_flags_cached(state: &mut RefresherState, path: &Path) -> FlagsRead {
        state.homes.read_flags(path)
    }

    fn update_state<F>(&self, change: F) -> JsonMap
    where
        F: FnOnce(&mut JsonMap),
    {
        update_state_at(&self.global_dir, change)
    }

    // -- process & seat scanning --------------------------------------------

    fn stamp(&self, state: &mut RefresherState, pid: i64) -> Option<i64> {
        if let Some(&cached) = state.stamps.get(&pid) {
            return cached;
        }
        let s = proc_starttime(pid, &self.proc_root);
        state.stamps.insert(pid, s);
        s
    }

    fn env_for_pid(
        &self,
        state: &mut RefresherState,
        pid: i64,
    ) -> Option<BTreeMap<String, String>> {
        let start = self.stamp(state, pid)?;
        let key = (pid, start);
        if let Some(hit) = state.envs.get(&key) {
            return Some(hit.clone());
        }
        let env = proc_read_environ(pid, &self.proc_root)?;
        let keys_to_check: Vec<(i64, i64)> = state.envs.keys().copied().collect();
        for k in keys_to_check {
            if self.stamp(state, k.0) != Some(k.1) {
                state.envs.remove(&k);
            }
        }
        let mut kept = BTreeMap::new();
        for name in [
            "CLAUDE_CONFIG_DIR",
            "FLEET_CHAT_NAME",
            PAIR[0].0,
            PAIR[1].0,
            COMPACT_ENV[0],
            COMPACT_ENV[1],
        ] {
            if let Some(v) = env.get(name) {
                kept.insert(name.to_string(), v.clone());
            }
        }
        state.envs.insert(key, kept.clone());
        Some(kept)
    }

    fn live_seats(&self, state: &mut RefresherState) -> BTreeMap<String, i64> {
        let mut best: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        let Ok(entries) = fs::read_dir(&self.proc_root) else {
            return BTreeMap::new();
        };
        let mut pids: Vec<i64> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
            .filter_map(|name| name.parse::<i64>().ok())
            .collect();
        pids.sort_unstable();
        for pid in pids {
            let Ok(raw) =
                read_bounded(&self.proc_root.join(pid.to_string()).join("cmdline"), MAX_PROC_BYTES)
            else {
                continue;
            };
            let argv: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
            let Some(&first) = argv.first() else {
                continue;
            };
            if !first.windows(6).any(|w| w == b"claude") {
                continue;
            }
            let tail = &argv[1..];
            let dashdash = tail.iter().position(|&w| w == b"--").unwrap_or(tail.len());
            let words = &tail[..dashdash];
            if words.iter().any(|&w| {
                w == b"-p"
                    || w == b"--print"
                    || w.starts_with(b"-p=")
                    || w.starts_with(b"--print=")
            }) {
                continue;
            }
            let seat = self
                .env_for_pid(state, pid)
                .and_then(|e| e.get("FLEET_CHAT_NAME").cloned());
            let start = proc_starttime(pid, &self.proc_root);
            if let (Some(seat), Some(start)) = (seat.filter(|s| !s.is_empty()), start) {
                let replace = best
                    .get(&seat)
                    .is_none_or(|&(_, prev_start)| start < prev_start);
                if replace {
                    best.insert(seat, (pid, start));
                }
            }
        }
        best.into_iter().map(|(s, (pid, _))| (s, pid)).collect()
    }

    fn seat_rows(
        &self,
        state: &mut RefresherState,
        st: &JsonMap,
        force: &[String],
    ) -> Vec<JsonMap> {
        let mut out = Vec::new();
        let mut live: Option<BTreeMap<String, i64>> = None;
        let accounts = st.get("accounts").and_then(Value::as_object);
        for seat in (self.seat_names)() {
            let rec = (self.seat_record)(&seat).unwrap_or_default();
            let harness = rec.get("harness").and_then(Value::as_str);
            let proxy = harness == Some("claude-proxy");
            let is_claude = matches!(harness, None | Some("claude-native") | Some("claude-proxy"));
            let family = rec.get("family").and_then(Value::as_str);
            if !is_claude || !self.opted_in(Some(&seat), family, proxy) {
                continue;
            }
            let mut row = Map::new();
            row.insert("seat".into(), Value::String(seat.clone()));
            row.insert("pid".into(), Value::Null);
            row.insert("state".into(), Value::String("NO-SESSION".into()));
            row.insert("missing".into(), Value::Array(Vec::new()));
            row.insert("proxy".into(), Value::Bool(proxy));
            row.insert(
                "family".into(),
                match family {
                    Some(f) => Value::String(f.to_string()),
                    None => Value::Null,
                },
            );

            let rec_pid = rec.get("session_pid").and_then(Value::as_i64);
            let rec_ident = rec.get("session_pid_identity").and_then(Value::as_str);
            let pid = if proc_alive(rec_pid, rec_ident, &self.proc_root) == Some(true) {
                rec_pid
            } else {
                let map = live.get_or_insert_with(|| self.live_seats(state));
                map.get(&seat).copied()
            };
            let Some(pid) = pid else {
                out.push(row);
                continue;
            };
            row.insert("pid".into(), Value::from(pid));
            let Some(env) = self.env_for_pid(state, pid) else {
                row.insert("state".into(), Value::String("UNKNOWN".into()));
                out.push(row);
                continue;
            };
            if let Some(dir) = env.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
                let real = realpath_lossy(Path::new(dir)).to_string_lossy().into_owned();
                row.insert("dir".into(), Value::String(dir.clone()));
                row.insert("home".into(), Value::String(real.clone()));
                let nat = accounts
                    .and_then(|a| a.get(&real))
                    .and_then(Value::as_object)
                    .and_then(|a| a.get("natural"))
                    .and_then(Value::as_object);
                if all_true(nat, force) {
                    row.insert("state".into(), Value::String("NATURAL".into()));
                    out.push(row);
                    continue;
                }
            }
            let missing: Vec<Value> = PAIR
                .iter()
                .filter(|(k, v)| env.get(*k).map(String::as_str) != Some(*v))
                .map(|(k, _)| Value::String((*k).to_string()))
                .collect();
            // The home got its flags after this process read them (five seconds: the boot time is a whole second).
            let late = row
                .get("home")
                .and_then(Value::as_str)
                .and_then(|h| accounts?.get(h)?.get(FILLED_AT)?.as_f64())
                .zip(self.stamp(state, pid).and_then(|t| started_from_ticks(t, &self.proc_root)))
                .is_some_and(|(filled, started)| filled > started + 5.0);
            let st_label = if !missing.is_empty() {
                "BYPASSED"
            } else if late {
                NEEDS_START
            } else {
                "CARRIED"
            };
            row.insert("missing".into(), Value::Array(missing));
            row.insert("state".into(), Value::String(st_label.into()));
            out.push(row);
        }
        state.seen_pids = out
            .iter()
            .filter_map(|r| {
                let s = r.get("seat")?.as_str()?.to_string();
                let pid = r.get("pid")?.as_i64()?;
                Some((s, pid))
            })
            .collect();
        out
    }

    // -- homes & coverage ---------------------------------------------------

    fn orca_homes(&self) -> Vec<PathBuf> {
        let spelled = self.setting_str("seats.orca_user_data", "~/.config/orca");
        let root = expand_tilde(&spelled, &self.user_home);
        let profiles = root.join("claude-profiles");
        let Ok(entries) = fs::read_dir(&profiles) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let home = entry.path().join("home");
            if home.exists() {
                out.push(home);
            }
        }
        out.sort();
        out
    }

    fn coverage(&self) -> BTreeMap<String, bool> {
        let mine = realpath_lossy(&self.user_home.join(".claude"))
            .to_string_lossy()
            .into_owned();
        let mut out: BTreeMap<String, bool> = BTreeMap::new();
        for path in self.orca_homes() {
            let real = realpath_lossy(&path).to_string_lossy().into_owned();
            out.entry(real).or_insert(false);
        }
        for seat in (self.seat_names)() {
            let rec = (self.seat_record)(&seat).unwrap_or_default();
            let harness = rec.get("harness").and_then(Value::as_str);
            if !matches!(harness, Some("claude-native") | Some("claude-proxy")) {
                continue;
            }
            let Some(cfg_home) = rec
                .get("config_home")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let proxy = harness == Some("claude-proxy");
            let family = rec.get("family").and_then(Value::as_str);
            if !self.opted_in(Some(&seat), family, proxy) {
                continue;
            }
            let real_path = realpath_lossy(&expand_tilde(cfg_home, &self.user_home));
            let real = real_path.to_string_lossy().into_owned();
            out.entry(real).or_insert_with(|| proxy && !real_path.join(CREDS).is_file());
        }
        out.into_iter()
            .filter(|(h, _)| h != &mine && config_path(Path::new(h)).is_file())
            .collect()
    }

    fn forced_homes(&self, state: &mut RefresherState, st: &JsonMap) -> BTreeSet<String> {
        let mut held = BTreeSet::new();
        if let Some(Value::Object(launches)) = st.get("launches") {
            for (h, rec) in launches {
                if let Some(m) = rec.as_object() {
                    let seat = m.get("seat").and_then(Value::as_str);
                    let family = m.get("family").and_then(Value::as_str);
                    let proxy = m.get("proxy").and_then(Value::as_bool).unwrap_or(false);
                    if self.opted_in(seat, family, proxy) {
                        held.insert(h.clone());
                    }
                }
            }
        }
        if self.setting_bool("precompute.force_all_homes", false) {
            if state.covered.is_none() {
                state.covered = Some(self.coverage());
            }
            if let Some(cov) = &state.covered {
                for h in cov.keys() {
                    held.insert(h.clone());
                }
            }
        }
        held
    }

    /// The `words` whose name is no seat in the register, no family of one, and not `*`.
    fn unheard(&self, words: &[String]) -> Vec<String> {
        let seats = (self.seat_names)();
        let mut families: BTreeSet<String> = seats.iter().filter_map(|s| Some((self.seat_record)(s)?.get("family")?.as_str()?.to_owned())).collect();
        families.insert(self.setting_str("seats.native_family", "claude"));
        words.iter().filter(|word| {
            let who = word.split_once('=').map_or(word.as_str(), |(who, _)| who).trim();
            match who.strip_prefix('@') {
                Some(seat) => !seats.iter().any(|s| s == seat),
                None => who != "*" && !families.contains(who) && !seats.iter().any(|s| s == who),
            }
        }).cloned().collect()
    }

    /// Each seat home's head start by `precompute.arm_fractions` and the seats' memory profiles; a home no word names is not in it.
    fn arms(&self) -> BTreeMap<String, (f64, f64)> {
        let words = self.words("precompute.arm_fractions");
        let profiled = self.arm.as_ref().filter(|_| !self.words("compaction.profile_of").is_empty());
        let mut out = BTreeMap::new();
        for seat in if words.is_empty() && profiled.is_none() { Vec::new() } else { (self.seat_names)() } {
            let rec = (self.seat_record)(&seat).unwrap_or_default();
            let text = |key: &str| rec.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
            let proxy = match text("harness") {
                Some("claude-proxy") => true,
                Some("claude-native") => false,
                _ => continue,
            };
            let native = (!proxy).then(|| self.setting_str("seats.native_family", "claude"));
            let family = text("family").map(str::to_owned).or(native);
            let Some(home) = text("config_home").filter(|_| self.opted_in(Some(&seat), family.as_deref(), proxy)) else { continue };
            let who = fleetd_infra::scoped_words::Who { seat: Some(&seat), family: family.as_deref(), tier: None };
            let arm = match profiled {
                Some(ask) => ask(&seat, &rec),
                None => fleetd_infra::scoped_words::pick(words.iter().map(String::as_str), who, fleetd_infra::scoped_words::fraction).map(|f| (f, f)),
            };
            if let Some(arm) = arm {
                let home = realpath_lossy(&expand_tilde(home, &self.user_home));
                out.entry(home.to_string_lossy().into_owned()).or_insert(arm);
            }
        }
        out
    }

    fn proxy_home(&self, state: &RefresherState, st: &JsonMap, home: &str) -> bool {
        let from_launch = st
            .get("launches")
            .and_then(Value::as_object)
            .and_then(|l| l.get(home))
            .and_then(Value::as_object)
            .and_then(|m| m.get("proxy"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let from_cov = state
            .covered
            .as_ref()
            .and_then(|c| c.get(home).copied())
            .unwrap_or(false);
        from_launch || from_cov
    }

    fn account_homes(&self, state: &mut RefresherState, st: &JsonMap) -> Vec<(String, Option<String>)> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let mut candidates: Vec<PathBuf> = self.orca_homes();
        if let Some(Value::Object(launches)) = st.get("launches") {
            for h in launches.keys() {
                candidates.push(PathBuf::from(h));
            }
        }
        if self.setting_bool("precompute.force_all_homes", false) {
            if let Some(cov) = &state.covered {
                for h in cov.keys() {
                    candidates.push(PathBuf::from(h));
                }
            }
        }
        for path in candidates {
            let real_path = realpath_lossy(&path);
            let real = real_path.to_string_lossy().into_owned();
            if seen.insert(real.clone()) && config_path(&real_path).is_file() {
                let email = Self::read_flags_cached(state, &config_path(&real_path)).2;
                out.push((real, email));
            }
        }
        out
    }

    fn is_gone(path: &str) -> bool {
        match fs::metadata(path) {
            Ok(_) => false,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        }
    }

    fn natural(st: &JsonMap, home: &str, force: &[String]) -> bool {
        let nat = st
            .get("accounts")
            .and_then(Value::as_object)
            .and_then(|a| a.get(home))
            .and_then(Value::as_object)
            .and_then(|a| a.get("natural"))
            .and_then(Value::as_object);
        all_true(nat, force)
    }

    fn telemetry_on(&self, state: &mut RefresherState, home: &str) -> Vec<(String, i64)> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(&self.proc_root) else {
            return out;
        };
        let mut pids: Vec<i64> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
            .filter_map(|name| name.parse::<i64>().ok())
            .collect();
        pids.sort_unstable();
        for pid in pids {
            let Ok(raw) =
                read_bounded(&self.proc_root.join(pid.to_string()).join("cmdline"), MAX_PROC_BYTES)
            else {
                continue;
            };
            let first = raw.split(|&b| b == 0).next().unwrap_or(&[]);
            if !first.windows(6).any(|w| w == b"claude") {
                continue;
            }
            let env = self.env_for_pid(state, pid).unwrap_or_default();
            if let Some(dir) = env.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
                let real = realpath_lossy(Path::new(dir)).to_string_lossy().into_owned();
                let carries = PAIR
                    .iter()
                    .all(|(k, v)| env.get(*k).map(String::as_str) == Some(*v));
                if real == home && !carries {
                    let who = env
                        .get("FLEET_CHAT_NAME")
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| "?".into());
                    out.push((who, pid));
                }
            }
        }
        out
    }

    // -- headless fetch & scratch sweep -------------------------------------

    // writes: fleet's own
    fn fetch_fresh(&self, home: &str, now: f64) -> (Option<JsonMap>, Option<f64>, Option<String>) {
        let creds_path = Path::new(home).join(CREDS);
        let exp_ms = read_json_object_bounded(&creds_path, MAX_SMALL_FILE_BYTES)
            .and_then(|d| d.get("claudeAiOauth").and_then(Value::as_object).cloned())
            .and_then(|o| o.get("expiresAt").and_then(is_number_non_bool));
        let Some(exp_ms) = exp_ms else {
            return (
                None,
                None,
                Some(format!("no readable login expiry in {CREDS}; not fetched")),
            );
        };
        let exp = exp_ms / 1000.0;
        let margin = self.setting_i64("precompute.fetch_login_margin_s", 1800) as f64;
        if exp <= now {
            return (
                None,
                None,
                Some(format!(
                    "login expired {}s ago (no seat has renewed it); not fetched",
                    (now - exp) as i64
                )),
            );
        }
        if exp - now < margin {
            return (
                None,
                None,
                Some(format!(
                    "login expires in {}s, inside precompute.fetch_login_margin_s ({}s); not fetched",
                    (exp - now) as i64,
                    margin as i64
                )),
            );
        }
        let claude_name = self.setting_str("bones.precompute.claude", "claude");
        let Some(program) = which_program(&claude_name) else {
            return (
                None,
                None,
                Some(format!("no `{claude_name}` on PATH")),
            );
        };
        let timeout_s = self.setting_i64("precompute.fetch_timeout_s", 60).clamp(1, 600) as u64;

        // Seed scratch config dir with only SEED_KEYS (`oauthAccount`, `userID`).
        let doc = read_json_object_bounded(&config_path(Path::new(home)), MAX_CONFIG_BYTES);
        let mut seed = Map::new();
        if let Some(doc) = doc {
            for &k in SEED_KEYS {
                if let Some(v) = doc.get(k) {
                    seed.insert(k.to_string(), v.clone());
                }
            }
        }
        if !seed.contains_key("oauthAccount") {
            return (None, None, Some(format!("{CONFIG} names no account; not fetched")));
        }

        let state_root = self.global_dir.join(".state");
        if fs::create_dir_all(&state_root).is_err() {
            return (None, None, Some("could not create scratch root".into()));
        }
        let unique = format!(
            "{SCRATCH_PREFIX}{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let scratch = state_root.join(unique);
        if fs::create_dir(&scratch).is_err() {
            return (None, None, Some("could not create scratch dir".into()));
        }
        let _ = fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700));

        let result = (|| {
            let seed_json = format_json_compact(&Value::Object(seed));
            if let Err(e) = replace_atomic(&config_path(&scratch), seed_json.as_bytes(), ReplaceOptions { mode: 0o600 }) {
                return (None, None, Some(format!("the headless start did not run ({e})")));
            }
            let mut env: BTreeMap<String, String> = std::env::vars()
                .filter(|(k, _)| {
                    !k.starts_with("CLAUDE")
                        && !k.starts_with("ANTHROPIC_")
                        && (!k.starts_with("DISABLE_") || k == "DISABLE_TELEMETRY")
                        && !matches!(k.as_str(), "FLEET_CHAT_NAME" | "FLEET_RESTORE_LAUNCH")
                })
                .collect();
            env.insert(
                "CLAUDE_CONFIG_DIR".into(),
                scratch.to_string_lossy().into_owned(),
            );
            env.insert("CLAUDE_SECURESTORAGE_CONFIG_DIR".into(), home.to_string());
            env.insert("DISABLE_AUTOUPDATER".into(), "1".into());

            let prog_str = program.to_string_lossy().into_owned();
            let rc = match (self.run)(&prog_str, &scratch, &env, timeout_s) {
                Ok(code) => code,
                Err(FetchRunError::TimedOut(t)) => {
                    return (
                        None,
                        None,
                        Some(format!("the headless start timed out after {t}s")),
                    );
                }
                Err(FetchRunError::Io(e)) => {
                    return (
                        None,
                        None,
                        Some(format!("the headless start did not run ({e})")),
                    );
                }
            };
            let (feats, at, _) = read_flags(&config_path(&scratch));
            match (feats, at) {
                (Some(f), Some(ts)) if !f.is_empty() => (Some(f), Some(ts), None),
                _ => (
                    None,
                    None,
                    Some(format!("the headless start wrote no flags (exit {rc})")),
                ),
            }
        })();

        let _ = fs::remove_dir_all(&scratch);
        result
    }

    // writes: fleet's own
    fn sweep_scratch(&self, now: f64) {
        let timeout = self.setting_i64("precompute.fetch_timeout_s", 60).max(1) as f64;
        let cut = now - 2.0 * timeout;
        let state_root = self.global_dir.join(".state");
        let Ok(entries) = fs::read_dir(&state_root) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with(SCRATCH_PREFIX) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let mtime = meta.mtime() as f64 + (meta.mtime_nsec() as f64) / 1e9;
            if mtime < cut && !meta.file_type().is_symlink() && meta.is_dir() {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }

    // -- pass & tick --------------------------------------------------------

    /// Claude Code gets its flags only while its telemetry is on (2.1.358: 1,984 with it, none with DISABLE_TELEMETRY or
    /// DO_NOT_TRACK), so the start that fetches them waits for the owner's word.
    fn telemetry_off(&self) -> bool {
        self.setting_bool("seats.do_not_track", true)
    }

    pub fn fetch_due(&self, st: &JsonMap, now: f64) -> bool {
        if self.telemetry_off() {
            return false;
        }
        let last = st
            .get("last_run")
            .and_then(Value::as_object)
            .and_then(|lr| lr.get("at"))
            .and_then(is_number_non_bool);
        let Some(last) = last else {
            return true;
        };
        let interval = self.setting_i64("precompute.interval_s", 21_600);
        let guard = self.setting_i64("precompute.guard_interval_s", 600);
        now - last >= (interval - guard).max(0) as f64
    }

    fn watch_mark(&self, state: &mut RefresherState, st: &JsonMap) -> Vec<WatchMark> {
        let mut marks = Vec::new();
        let targets = self.forced_homes(state, st);
        for home in targets {
            match fs::metadata(config_path(Path::new(&home))) {
                Ok(s) => marks.push(WatchMark::HomePresent(
                    home,
                    s.ino(),
                    s.size(),
                    s.mtime(),
                    s.mtime_nsec(),
                )),
                Err(_) => marks.push(WatchMark::HomeMissing(home)),
            }
        }
        let seen: Vec<(String, i64)> = state
            .seen_pids
            .iter()
            .map(|(s, &p)| (s.clone(), p))
            .collect();
        for (seat, pid) in seen {
            if let Some(st_ticks) = self.stamp(state, pid) {
                if let Some(env) = state.envs.get(&(pid, st_ticks)) {
                    if let Some(dir) = env.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
                        let real = realpath_lossy(Path::new(dir)).to_string_lossy().into_owned();
                        marks.push(WatchMark::SeatDir(seat, real));
                    }
                }
            }
        }
        marks
    }

    fn run_pass_inner(&self, state: &mut RefresherState, now: f64, fetching: bool) -> JsonMap {
        let fetching = fetching && !self.telemetry_off();
        state.stamps.clear();
        self.sweep_scratch(now);
        let force = self.words("precompute.force_flags");
        let mut st = self.read_state_cached(state);
        state.covered = if self.setting_bool("precompute.force_all_homes", false) {
            Some(self.coverage())
        } else {
            Some(BTreeMap::new())
        };
        let seated = self.seat_rows(state, &st, &force);
        let unknown = seated
            .iter()
            .any(|r| r.get("state").and_then(Value::as_str) == Some("UNKNOWN"));
        let live: BTreeSet<String> = seated
            .iter()
            .filter(|r| r.get("state").and_then(Value::as_str) != Some("BYPASSED"))
            .filter_map(|r| r.get("home").and_then(Value::as_str).map(String::from))
            .collect();

        let (left, gone): (Vec<String>, Vec<String>) = if unknown {
            (Vec::new(), Vec::new())
        } else {
            let mut l = Vec::new();
            let mut g = Vec::new();
            if let Some(Value::Object(launches)) = st.get("launches") {
                for (h, rec) in launches {
                    let seen_live = rec
                        .as_object()
                        .and_then(|m| m.get("seen_live"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if seen_live && !live.contains(h) {
                        l.push(h.clone());
                    }
                    if !live.contains(h) && Self::is_gone(h) {
                        g.push(h.clone());
                    }
                }
            }
            l.sort();
            g.sort();
            (l, g)
        };
        if let Some(Value::Object(launches)) = st.get_mut("launches") {
            for h in left.iter().chain(gone.iter()) {
                launches.remove(h);
            }
        }

        let mut adopted: BTreeMap<String, JsonMap> = BTreeMap::new();
        let held = self.forced_homes(state, &st);
        if !force.is_empty() {
            for row in &seated {
                let Some(home) = row.get("home").and_then(Value::as_str) else {
                    continue;
                };
                if row.get("state").and_then(Value::as_str) == Some("BYPASSED")
                    || held.contains(home)
                    || adopted.contains_key(home)
                {
                    continue;
                }
                if Self::read_flags_cached(state, &config_path(Path::new(home))).0.is_some() {
                    let mut rec = Map::new();
                    if let Some(s) = row.get("seat") {
                        rec.insert("seat".into(), s.clone());
                    }
                    rec.insert("at".into(), Value::from(now));
                    rec.insert("seen_live".into(), Value::Bool(true));
                    if row.get("proxy").and_then(Value::as_bool) == Some(true) {
                        rec.insert("proxy".into(), Value::Bool(true));
                        if let Some(f) = row.get("family") {
                            rec.insert("family".into(), f.clone());
                        }
                    }
                    adopted.insert(home.to_string(), rec);
                }
            }
        }
        if let Some(Value::Object(launches)) = st.get_mut("launches") {
            for (h, rec) in &adopted {
                launches.insert(h.clone(), Value::Object(rec.clone()));
            }
        }

        let targets = self.forced_homes(state, &st);
        let mut before: BTreeSet<String> = st
            .get("covered")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(Value::Object(launches)) = st.get("launches") {
            for (h, rec) in launches {
                if rec.as_object().is_some() {
                    before.insert(h.clone());
                }
            }
        }

        let mut lost: BTreeMap<String, (Option<f64>, Option<String>)> = BTreeMap::new();
        let mut empty: BTreeSet<String> = BTreeSet::new();
        for home in &targets {
            let (live_flags, at, email) = Self::read_flags_cached(state, &config_path(Path::new(home)));
            if live_flags.as_ref().is_none_or(|f| f.is_empty()) {
                empty.insert(home.clone());
            }
            if !Self::natural(&st, home, &force)
                && live_flags.as_ref().is_some_and(|f| !f.is_empty())
                && !all_true(live_flags.as_deref(), &force)
                && (before.contains(home) || live.contains(home))
            {
                lost.insert(home.clone(), (at, email));
            }
        }

        let mut rows: Vec<JsonMap> = Vec::new();
        let mut flips: Vec<JsonMap> = Vec::new();
        let mut fetched: Vec<(f64, Option<String>, JsonMap)> = Vec::new();
        let mut proxied: Vec<(String, Option<String>)> = Vec::new();

        if fetching {
            for (home, email) in self.account_homes(state, &st) {
                if self.proxy_home(state, &st, &home) {
                    proxied.push((home, email));
                    continue;
                }
                let mut row = Map::new();
                row.insert("home".into(), Value::String(home.clone()));
                row.insert(
                    "email".into(),
                    email
                        .as_ref()
                        .map(|e| Value::String(e.clone()))
                        .unwrap_or(Value::Null),
                );
                let (feats, at, why) = self.fetch_fresh(&home, now);
                if let Some(err) = why {
                    row.insert("mode".into(), Value::Null);
                    row.insert("error".into(), Value::String(err));
                    rows.push(row);
                    continue;
                }
                let feats = feats.unwrap_or_default();
                let at_val = at.unwrap_or(0.0);
                let mut nat_map = Map::new();
                for k in &force {
                    nat_map.insert(k.clone(), feats.get(k).cloned().unwrap_or(Value::Null));
                }
                row.insert("natural".into(), Value::Object(nat_map));
                row.insert("fetched_at_ms".into(), Value::from(at_val));
                fetched.push((at_val, email.clone(), feats.clone()));

                let is_natural = all_true(Some(&feats), &force);
                let announced = st
                    .get("accounts")
                    .and_then(Value::as_object)
                    .and_then(|a| a.get(&home))
                    .and_then(Value::as_object)
                    .and_then(|a| a.get("announced"))
                    .is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)));
                let flipped: Vec<Value> = if is_natural && !announced {
                    force.iter().cloned().map(Value::String).collect()
                } else {
                    Vec::new()
                };
                let has_flip = !flipped.is_empty();
                row.insert("flipped".into(), Value::Array(flipped));

                if targets.contains(&home) {
                    row.insert(
                        "mode".into(),
                        Value::String(if is_natural { "natural" } else { "forced" }.into()),
                    );
                    let to_write = if is_natural {
                        feats
                    } else {
                        merged(&feats, &force)
                    };
                    let cfg = config_path(Path::new(&home));
                    let (written, note) = write_features(&cfg, &to_write);
                    state.homes.invalidate_flags(&cfg);
                    row.insert("written".into(), Value::Bool(written));
                    row.insert("write".into(), Value::String(note));
                } else {
                    row.insert(
                        "mode".into(),
                        Value::String(if is_natural { "natural" } else { "off" }.into()),
                    );
                }
                if has_flip {
                    flips.push(row.clone());
                }
                rows.push(row);
            }

            for (home, email) in proxied {
                let mut row = Map::new();
                row.insert("home".into(), Value::String(home.clone()));
                row.insert(
                    "email".into(),
                    email
                        .as_ref()
                        .map(|e| Value::String(e.clone()))
                        .unwrap_or(Value::Null),
                );
                row.insert("proxy".into(), Value::Bool(true));
                row.insert("natural".into(), Value::Null);
                row.insert("flipped".into(), Value::Array(Vec::new()));
                row.insert("fetched_at_ms".into(), Value::Null);

                let own: Vec<&(f64, Option<String>, JsonMap)> = fetched
                    .iter()
                    .filter(|f| email.is_some() && f.1 == email)
                    .collect();
                let pool: Vec<&(f64, Option<String>, JsonMap)> = if !own.is_empty() {
                    own
                } else {
                    fetched.iter().collect()
                };
                let pick = pool.into_iter().max_by(|a, b| a.0.total_cmp(&b.0));
                let base = match pick {
                    Some(p) => Some(p.2.clone()),
                    None => Self::read_flags_cached(state, &config_path(Path::new(&home))).0.map(Arc::unwrap_or_clone),
                };
                row.insert(
                    "borrowed_from".into(),
                    match pick {
                        Some(p) => Value::String(
                            p.1.clone().unwrap_or_else(|| "?".into()),
                        ),
                        None => Value::Null,
                    },
                );
                if !targets.contains(&home) {
                    row.insert("mode".into(), Value::String("off".into()));
                } else if base.as_ref().is_none_or(|b| b.is_empty()) {
                    row.insert("mode".into(), Value::Null);
                    row.insert(
                        "error".into(),
                        Value::String(
                            "no account fetched this pass and no flag cache of its own; not forced"
                                .into(),
                        ),
                    );
                } else if let Some(base) = base {
                    row.insert("mode".into(), Value::String("forced".into()));
                    let cfg = config_path(Path::new(&home));
                    let (written, note) = write_features(&cfg, &merged(&base, &force));
                    state.homes.invalidate_flags(&cfg);
                    row.insert("written".into(), Value::Bool(written));
                    row.insert("write".into(), Value::String(note));
                }
                rows.push(row);
            }
        }

        let mut guards: Vec<JsonMap> = Vec::new();
        for home in &targets {
            if Self::natural(&st, home, &force) {
                continue;
            }
            let cfg = config_path(Path::new(home));
            let (live_flags, at, email) = Self::read_flags_cached(state, &cfg);
            let was = lost.get(home);
            if all_true(live_flags.as_deref(), &force) && was.is_none() {
                continue;
            }
            let mut g = Map::new();
            g.insert("home".into(), Value::String(home.clone()));
            let g_email = email.or_else(|| was.and_then(|w| w.1.clone()));
            g.insert(
                "email".into(),
                g_email.map(Value::String).unwrap_or(Value::Null),
            );
            let g_at = was.and_then(|w| w.0).or(at);
            g.insert(
                "fetched_at_ms".into(),
                g_at.map(Value::from).unwrap_or(Value::Null),
            );
            g.insert("lost".into(), Value::Bool(was.is_some()));
            let tel: Vec<Value> = if was.is_some() {
                self.telemetry_on(state, home)
                    .into_iter()
                    .map(|(s, pid)| {
                        Value::Array(vec![Value::String(s), Value::from(pid)])
                    })
                    .collect()
            } else {
                Vec::new()
            };
            g.insert("telemetry_on".into(), Value::Array(tel));
            if all_true(live_flags.as_deref(), &force) {
                g.insert(
                    "write".into(),
                    Value::String("already forced by this pass".into()),
                );
                g.insert("ok".into(), Value::Bool(true));
            } else if let Some((ok, note)) = self
                .proxy_home(state, &st, home)
                .then(|| fill_empty_home(&self.global_dir, Path::new(home), &force, now))
                .flatten()
            {
                state.homes.invalidate_flags(&cfg);
                g.insert("ok".into(), Value::Bool(ok));
                g.insert("write".into(), Value::String(note));
            } else if live_flags.as_ref().is_none_or(|f| f.is_empty()) {
                g.insert(
                    "write".into(),
                    Value::String("no flag cache to force".into()),
                );
                g.insert("ok".into(), Value::Bool(false));
            } else if let Some(live_flags) = live_flags {
                let (ok, note) = write_features(&cfg, &merged(&live_flags, &force));
                state.homes.invalidate_flags(&cfg);
                g.insert("ok".into(), Value::Bool(ok));
                g.insert("write".into(), Value::String(note));
            }
            guards.push(g);
        }

        // After every other write of this pass, so a fetch's fresh flags take the word too.
        let words = self.arms();
        let mut armed: Vec<Value> = Vec::new();
        for home in &targets {
            let want = words.get(home).copied();
            let held = st.get("accounts").and_then(|a| a.get(home)?.get(ARM_KEY)).is_some();
            if want.is_none() && !held {
                continue;
            }
            if let Some((ok, note)) = apply_arm(&self.global_dir, Path::new(home), want) {
                state.homes.invalidate_flags(&config_path(Path::new(home)));
                armed.push(serde_json::json!({"home": home, "arm": want.map(|w| w.0), "runners": want.map(|w| w.1), "ok": ok, "write": note}));
            }
        }

        // Persist updated state under flock.
        let targets_vec: Vec<Value> =
            targets.iter().cloned().map(Value::String).collect();
        let lost_count = guards
            .iter()
            .filter(|g| g.get("lost").and_then(Value::as_bool) == Some(true))
            .count() as i64;
        let failed_count = guards
            .iter()
            .filter(|g| g.get("ok").and_then(Value::as_bool) == Some(false))
            .count() as i64;
        let adopted_clone = adopted.clone();
        let left_clone = left.clone();
        let gone_clone = gone.clone();
        let rows_clone = rows.clone();
        let force_clone = force.clone();

        self.update_state(|s| {
            let cur_held = self.forced_homes(state, s);
            if let Some(Value::Object(launches)) = s.get_mut("launches") {
                for (h, r) in &adopted_clone {
                    if !cur_held.contains(h) {
                        launches.insert(h.clone(), Value::Object(r.clone()));
                    }
                }
                for home in &left_clone {
                    let seen_live = launches
                        .get(home)
                        .and_then(Value::as_object)
                        .and_then(|m| m.get("seen_live"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if seen_live {
                        launches.remove(home);
                    }
                }
                for home in &gone_clone {
                    if Self::is_gone(home) {
                        launches.remove(home);
                    }
                }
            }
            s.insert("covered".into(), Value::Array(targets_vec));
            let mut lg = Map::new();
            lg.insert("at".into(), Value::from(now));
            lg.insert("lost".into(), Value::from(lost_count));
            lg.insert("failed".into(), Value::from(failed_count));
            lg.insert("by".into(), Value::String("fleetd".into()));
            s.insert("last_guard".into(), Value::Object(lg));
            if !fetching {
                return;
            }
            if let Some(Value::Object(accounts)) = s.get_mut("accounts") {
                for row in &rows_clone {
                    let Some(home) = row.get("home").and_then(Value::as_str) else {
                        continue;
                    };
                    let entry = accounts
                        .entry(home.to_string())
                        .or_insert_with(|| Value::Object(Map::new()));
                    let Some(acct) = entry.as_object_mut() else {
                        continue;
                    };
                    if let Some(e) = row.get("email") {
                        acct.insert("email".into(), e.clone());
                    }
                    acct.insert("checked_at".into(), Value::from(now));
                    if row.get("proxy").and_then(Value::as_bool) == Some(true) {
                        if empty.contains(home) && row.get("written") == Some(&Value::Bool(true)) && !acct.contains_key("borrowed_from") {
                            acct.insert(FILLED_AT.into(), Value::from(now));
                        }
                        acct.insert("proxy".into(), Value::Bool(true));
                        acct.insert(
                            "borrowed_from".into(),
                            row.get("borrowed_from")
                                .cloned()
                                .unwrap_or(Value::Null),
                        );
                    }
                    if let Some(err) = row.get("error").filter(|v| !matches!(v, Value::Null)) {
                        acct.insert("error".into(), err.clone());
                        continue;
                    }
                    acct.remove("error");
                    acct.insert(
                        "natural".into(),
                        row.get("natural").cloned().unwrap_or(Value::Null),
                    );
                    acct.insert(
                        "fetched_at_ms".into(),
                        row.get("fetched_at_ms")
                            .cloned()
                            .unwrap_or(Value::Null),
                    );
                    acct.insert(
                        "mode".into(),
                        row.get("mode").cloned().unwrap_or(Value::Null),
                    );
                    if let Some(w) = row.get("write") {
                        acct.insert("write".into(), w.clone());
                    }
                    let nat_obj = row.get("natural").and_then(Value::as_object);
                    if !all_true(nat_obj, &force_clone) {
                        acct.remove("announced");
                        acct.remove("natural_true_since");
                    } else if row
                        .get("flipped")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    {
                        acct.entry("natural_true_since")
                            .or_insert(Value::from(now));
                    }
                }
            }
            let err_count = rows_clone
                .iter()
                .filter(|r| {
                    r.get("error")
                        .is_some_and(|v| !matches!(v, Value::Null))
                })
                .count() as i64;
            let mut lr = Map::new();
            lr.insert("at".into(), Value::from(now));
            lr.insert("accounts".into(), Value::from(rows_clone.len() as i64));
            lr.insert("errors".into(), Value::from(err_count));
            lr.insert("by".into(), Value::String("fleetd".into()));
            s.insert("last_run".into(), Value::Object(lr));
        });

        let mut report = Map::new();
        report.insert("at".into(), Value::from(now));
        report.insert("fetched".into(), Value::Bool(fetching));
        report.insert(
            "rows".into(),
            Value::Array(rows.into_iter().map(Value::Object).collect()),
        );
        report.insert(
            "guard".into(),
            Value::Array(guards.iter().cloned().map(Value::Object).collect()),
        );
        report.insert(
            "left".into(),
            Value::Array(left.into_iter().map(Value::String).collect()),
        );
        report.insert(
            "gone".into(),
            Value::Array(gone.into_iter().map(Value::String).collect()),
        );
        report.insert("arms".into(), Value::Array(armed));
        report.insert(
            "adopted".into(),
            Value::Array(adopted.keys().cloned().map(Value::String).collect()),
        );
        report.insert(
            "seats".into(),
            Value::Array(seated.iter().cloned().map(Value::Object).collect()),
        );

        let slow = self.name_slow(state, &seated, now);
        report.insert("slow".into(), Value::Array(slow.into_iter().map(Value::String).collect()));

        let guard_posted = self.name_lost(&guards, now);
        report.insert(
            "guard_posted".into(),
            match guard_posted {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            },
        );

        if !flips.is_empty() {
            let notify = self.notify_seat();
            let mut flipped_names = BTreeSet::new();
            let mut flip_who = BTreeSet::new();
            for r in &flips {
                if let Some(arr) = r.get("flipped").and_then(Value::as_array) {
                    for k in arr.iter().filter_map(Value::as_str) {
                        flipped_names.insert(k.to_string());
                    }
                }
                let who = r
                    .get("email")
                    .and_then(Value::as_str)
                    .or_else(|| r.get("home").and_then(Value::as_str))
                    .unwrap_or("?");
                flip_who.insert(who.to_string());
            }
            let text = format!(
                "@{notify} precompute compaction: Anthropic turned {} on NATURALLY for {} (fresh fetch, telemetry on). The force is dropped there; opted-in seats on that account launch telemetry-on from their next launch.",
                flipped_names.into_iter().collect::<Vec<_>>().join(", "),
                flip_who.into_iter().collect::<Vec<_>>().join(", "),
            );
            let key = format!("precompute/rollout/{}", now as i64);
            if (self.post)(&text, &key) {
                let flip_homes: Vec<String> = flips
                    .iter()
                    .filter_map(|r| r.get("home").and_then(Value::as_str).map(String::from))
                    .collect();
                self.update_state(|s| {
                    if let Some(Value::Object(accounts)) = s.get_mut("accounts") {
                        for h in &flip_homes {
                            let entry = accounts
                                .entry(h.clone())
                                .or_insert_with(|| Value::Object(Map::new()));
                            if let Some(m) = entry.as_object_mut() {
                                m.insert("announced".into(), Value::from(now));
                            }
                        }
                    }
                });
                report.insert("posted".into(), Value::Bool(true));
            }
        }

        let bypass_named: Vec<Value> = if unknown {
            Vec::new()
        } else {
            self.name_bypassed(&seated)
                .into_iter()
                .map(Value::String)
                .collect()
        };
        report.insert("bypass_named".into(), Value::Array(bypass_named));

        state.state_cache = None;
        state.watched = Some(self.watch_mark(state, &st));
        state.last_guard = Some(now);
        state.last_report = Some(report.clone());
        report
    }

    /// The outcome sensor's page: each opted-in live seat whose newest auto compaction was not precomputed, named once
    /// per compaction (the post key is the seat and that compaction's time) to precompute.notify_seat. -> the seats named.
    fn name_slow(&self, state: &mut RefresherState, seated: &[JsonMap], now: f64) -> Vec<String> {
        let mut rows: Vec<JsonMap> = seated.to_vec();
        self.add_outcomes(state, &mut rows, now);
        let notify = self.notify_seat();
        let window_s = self.setting_i64("precompute.outcome_window_s", 86_400) as f64;
        let mut named = Vec::new();
        for r in &rows {
            let (Some(seat), Some(red)) = (r.get("seat").and_then(Value::as_str), slow_red(r, now, window_s)) else {
                continue;
            };
            let at = r.get("last_at").and_then(Value::as_f64).unwrap_or(0.0) as i64;
            let text = format!(
                "@{notify} precompute: seat {seat} compacted WITHOUT precompute: {red}. `fleet precompute status` shows every seat's newest compactions and each home's flag."
            );
            if (self.post)(&text, &format!("precompute/slow/{seat}/{at}")) {
                named.push(seat.to_string());
            }
        }
        named
    }

    fn name_lost(&self, guards: &[JsonMap], now: f64) -> Option<bool> {
        let st = self.read_state();
        let named = st.get(GUARD_KEY).and_then(Value::as_object);
        let interval = self.setting_i64("precompute.interval_s", 21_600) as f64;
        let due: Vec<&JsonMap> = guards
            .iter()
            .filter(|g| {
                if g.get("lost").and_then(Value::as_bool) != Some(true) {
                    return false;
                }
                let Some(home) = g.get("home").and_then(Value::as_str) else {
                    return false;
                };
                let pids = extract_telemetry_pids(g);
                let rec = named.and_then(|n| n.get(home)).and_then(Value::as_object);
                let Some(rec) = rec else {
                    return true;
                };
                let prev_pids: Vec<i64> = rec
                    .get("pids")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                let prev_at = rec.get("at").and_then(is_number_non_bool);
                prev_pids != pids || prev_at.is_none_or(|at| now - at >= interval)
            })
            .collect();
        if due.is_empty() {
            return None;
        }
        let notify = self.notify_seat();
        let force_str = self.words("precompute.force_flags").join(", ");
        let items: Vec<String> = due
            .iter()
            .map(|g| {
                let email = g.get("email").and_then(Value::as_str).unwrap_or("?");
                let home = g.get("home").and_then(Value::as_str).unwrap_or("?");
                let write = g.get("write").and_then(Value::as_str).unwrap_or("");
                let tel = format_telemetry_on(g, "none live");
                format!("{email} ({home}), telemetry-on: {tel}, re-force: {write}")
            })
            .collect();
        let mut tel_seats: Vec<String> = Vec::new();
        for g in &due {
            for pair in g.get("telemetry_on").and_then(Value::as_array).into_iter().flatten() {
                if let Some(who) = pair.as_array().and_then(|a| a.first()).and_then(Value::as_str) {
                    if !tel_seats.iter().any(|s| s == who) {
                        tel_seats.push(who.to_owned());
                    }
                }
            }
        }
        let held: Vec<String> = tel_seats
            .iter()
            .filter_map(|seat| {
                let count = if seat == "?" { None } else { self.seat_helpers(seat) };
                if count == Some(0) {
                    None
                } else if seat == "?" {
                    Some(format!("not now for an unnamed seat: {}", crate::seat_passes::keep_up(count)))
                } else {
                    Some(format!("not now for {seat}: {}; look at `fleet seat state {seat}`", crate::seat_passes::keep_up(count)))
                }
            })
            .collect();
        let advice = if held.is_empty() {
            "A telemetry-on seat on a forced home refetches it: relaunch that seat through `fleet launch`.".to_owned()
        } else {
            format!("A telemetry-on seat on a forced home refetches it; {}.", held.join("; "))
        };
        let text = format!(
            "@{notify} precompute: {force_str} found OFF in {} forced home(s): {}. Each opted-in seat there compacted WITHOUT precompute since; re-forced now. {advice}",
            due.len(),
            items.join("; ")
        );
        let key = format!("precompute/lost/{}", now as i64);
        if !(self.post)(&text, &key) {
            return Some(false);
        }
        let updates: Vec<(String, Vec<i64>)> = due
            .iter()
            .filter_map(|g| {
                let h = g.get("home")?.as_str()?.to_string();
                Some((h, extract_telemetry_pids(g)))
            })
            .collect();
        self.update_state(|s| {
            let mut held = s
                .get(GUARD_KEY)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (h, pids) in updates {
                let mut rec = Map::new();
                rec.insert(
                    "pids".into(),
                    Value::Array(pids.into_iter().map(Value::from).collect()),
                );
                rec.insert("at".into(), Value::from(now));
                held.insert(h, Value::Object(rec));
            }
            s.insert(GUARD_KEY.into(), Value::Object(held));
        });
        Some(true)
    }

    fn name_bypassed(&self, seated: &[JsonMap]) -> Vec<String> {
        let bypassed: BTreeMap<String, &JsonMap> = seated
            .iter()
            .filter(|r| r.get("state").and_then(Value::as_str) == Some("BYPASSED"))
            .filter_map(|r| Some((r.get("seat")?.as_str()?.to_string(), r)))
            .collect();
        let st = self.read_state();
        let named = st.get(BYPASS_KEY).and_then(Value::as_object);
        let notify = self.notify_seat();
        let mut posted: Vec<(String, i64)> = Vec::new();
        for (seat, r) in &bypassed {
            let Some(pid) = r.get("pid").and_then(Value::as_i64) else {
                continue;
            };
            if named
                .and_then(|n| n.get(seat))
                .and_then(Value::as_i64)
                == Some(pid)
            {
                continue;
            }
            let missing: Vec<&str> = r
                .get("missing")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let text = format!(
                "@{notify} precompute: seat {seat} (pid {pid}) runs without the precompute pair (missing {}). It compacts without precompute until it relaunches through `fleet launch`{}",
                missing.join(", "),
                match self.seat_helpers(seat) {
                    Some(0) => format!(" (`fleet seat relaunch {seat}` for a proxy seat); nothing was restarted."),
                    other => format!("; nothing was restarted. Not now: {}; look at `fleet seat state {seat}`.", crate::seat_passes::keep_up(other)),
                }
            );
            let key = format!("precompute/bypass/{seat}@{pid}");
            if (self.post)(&text, &key) {
                posted.push((seat.clone(), pid));
            }
        }
        self.update_state(|s| {
            let mut held = s
                .get(BYPASS_KEY)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            held.retain(|k, _| bypassed.contains_key(k));
            for (seat, pid) in &posted {
                held.insert(seat.clone(), Value::from(*pid));
            }
            s.insert(BYPASS_KEY.into(), Value::Object(held));
        });
        posted.into_iter().map(|(s, _)| s).collect()
    }

    /// `flagsrefresh.py` `tick(now)`.
    pub fn tick(&self, now: f64) -> Option<JsonMap> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !self.setting_bool("bones.precompute.enabled", true) {
            return None;
        }
        state.stamps.clear();
        let st = self.read_state_cached(&mut state);
        if self.fetch_due(&st, now) {
            return Some(self.run_pass_inner(&mut state, now, true));
        }
        let guard_interval = self.setting_i64("precompute.guard_interval_s", 600) as f64;
        if state
            .last_guard
            .is_none_or(|lg| now - lg >= guard_interval)
        {
            return Some(self.run_pass_inner(&mut state, now, false));
        }
        if let Some(prev) = state.watched.clone() {
            let held = self.watch_mark(&mut state, &st);
            if held != prev {
                let force = self.words("precompute.force_flags");
                let moved: Vec<&WatchMark> =
                    held.iter().filter(|m| !prev.contains(m)).collect();
                let seat_moved = moved
                    .iter()
                    .any(|m| matches!(m, WatchMark::SeatDir(_, _)));
                let home_lost = !force.is_empty()
                    && moved.iter().any(|m| match m {
                        WatchMark::HomePresent(h, ..) => {
                            if Self::natural(&st, h, &force) {
                                return false;
                            }
                            let cfg = config_path(Path::new(h));
                            let live = state.homes.read_features_only(&cfg);
                            !all_true(live.as_deref(), &force)
                        }
                        WatchMark::HomeMissing(h) => !Self::natural(&st, h, &force),
                        WatchMark::SeatDir(_, _) => false,
                    });
                if seat_moved || home_lost {
                    return Some(self.run_pass_inner(&mut state, now, false));
                }
                state.watched = Some(held);
            }
        }
        None
    }

    // -- `fleet precompute` verb rendering & serving ------------------------

    fn transcript_path(outcomes: &mut Outcomes, home: &Path, session: &str) -> Option<PathBuf> {
        let key = (home.to_path_buf(), session.to_string());
        if let Some(Some(held)) = outcomes.paths.get(&key) {
            // A session that went on has its plain file again beside the packed one, so that one is looked for each time.
            if held.is_file() && !transcript::is_packed(held) {
                return Some(held.clone());
            }
        }
        let found = home.to_str().filter(|_| transcript::session_id(session)).and_then(|home| transcript::newest_transcript(home, session));
        outcomes.paths.insert(key, found.clone());
        found
    }

    fn add_outcomes(&self, state: &mut RefresherState, seats: &mut [JsonMap], now: f64) {
        let budget = self.tail_bytes();
        let force = self.words("precompute.force_flags");
        let window_s = self.setting_i64("precompute.outcome_window_s", 86_400) as f64;
        let mut outcomes = self.outcomes.lock().unwrap_or_else(|e| e.into_inner());
        for row in seats.iter_mut() {
            let Some(pid) = row.get("pid").and_then(Value::as_i64) else {
                continue;
            };
            let Some(home) = row
                .get("home")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
            else {
                continue;
            };
            let seat_name = row
                .get("seat")
                .and_then(Value::as_str)
                .unwrap_or("");
            let session = (self.seat_record)(seat_name)
                .and_then(|r| r.get("session").and_then(Value::as_str).map(String::from));
            let path = session
                .as_deref()
                .and_then(|s| Self::transcript_path(&mut outcomes, &home, s));
            let read = path.as_deref().map(|p| outcomes.read(p, budget)).unwrap_or_default();
            row.insert("outcome".into(), summary(&read).map(Value::Object).unwrap_or(Value::Null));
            let cfg_flags = Self::read_flags_cached(state, &config_path(&home)).0;
            let proc_env = self.env_for_pid(state, pid).unwrap_or_default();
            let mut eff_env = state.homes.compact_env(&home);
            eff_env.extend(proc_env); // As in effective_env, process values take precedence.
            let points = arm_points(&eff_env, cfg_flags.as_deref().unwrap_or(&JsonMap::new()));
            let arm = points.and_then(|(arm, _)| arm);
            sense_with_flags(row, &read, arm, &home, cfg_flags.as_deref(), &force, now, window_s);
            row.insert(
                "arm".into(),
                match points {
                    Some((arm, compact)) => Value::Array(vec![
                        arm.map(Value::from).unwrap_or(Value::Null),
                        Value::from(compact),
                    ]),
                    None => Value::Null,
                },
            );
            let cause = head_start_cause(&eff_env, points);
            row.insert(
                "arm_cause".into(),
                cause.map(Value::String).unwrap_or(Value::Null),
            );
        }
        outcomes.save_if_dirty();
    }

    fn status_rows(
        &self,
        state: &mut RefresherState,
        st: &JsonMap,
        seats: &[JsonMap],
    ) -> Vec<JsonMap> {
        let force = self.words("precompute.force_flags");
        let targets = self.forced_homes(state, st);
        let mut carried: BTreeMap<String, String> = BTreeMap::new();
        for row in seats {
            if matches!(row.get("state").and_then(Value::as_str), Some("CARRIED" | NEEDS_START)) {
                if let (Some(home), Some(seat)) = (
                    row.get("home").and_then(Value::as_str),
                    row.get("seat").and_then(Value::as_str),
                ) {
                    carried
                        .entry(home.to_string())
                        .or_insert_with(|| seat.to_string());
                }
            }
        }
        let accounts = st.get("accounts").and_then(Value::as_object);
        let launches = st.get("launches").and_then(Value::as_object);
        let mut out = Vec::new();
        for (home, email) in self.account_homes(state, st) {
            let acct = accounts
                .and_then(|a| a.get(&home))
                .and_then(Value::as_object);
            let live = Self::read_flags_cached(state, &config_path(Path::new(&home))).0;
            let in_targets = targets.contains(&home);
            let in_carried = carried.contains_key(&home);
            let mode = if Self::natural(st, &home, &force) {
                "natural"
            } else if (in_targets || in_carried) && all_true(live.as_deref(), &force) {
                "forced"
            } else if in_carried || in_targets {
                "lost"
            } else {
                "off"
            };
            let launch = launches
                .and_then(|l| l.get(&home))
                .and_then(Value::as_object);
            let seat_val = if in_targets {
                launch.and_then(|l| l.get("seat")).cloned().unwrap_or(Value::Null)
            } else {
                carried
                    .get(&home)
                    .cloned()
                    .map(Value::String)
                    .unwrap_or(Value::Null)
            };
            let mut row = Map::new();
            row.insert("home".into(), Value::String(home.clone()));
            row.insert(
                "email".into(),
                email.map(Value::String).unwrap_or(Value::Null),
            );
            row.insert("mode".into(), Value::String(mode.into()));
            row.insert(
                "natural".into(),
                acct.and_then(|a| a.get("natural"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            row.insert(
                "checked_at".into(),
                acct.and_then(|a| a.get("checked_at"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            row.insert(
                "error".into(),
                acct.and_then(|a| a.get("error"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            row.insert(
                "proxy".into(),
                Value::Bool(self.proxy_home(state, st, &home)),
            );
            row.insert(
                "borrowed_from".into(),
                acct.and_then(|a| a.get("borrowed_from"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            row.insert("seat".into(), seat_val);
            if let Some(flags) = live.filter(|f| !f.is_empty()) {
                row.insert("arm".into(), Value::from(arm_fraction(&flags, 0)));
                row.insert("arm_set".into(), Value::Bool(without_arm(&flags, acct.and_then(|a| a.get(ARM_KEY))).is_some()));
            }
            out.push(row);
        }
        out
    }

    pub fn dry_run(&self, now: f64) -> JsonMap {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.covered = if self.setting_bool("precompute.force_all_homes", false) {
            Some(self.coverage())
        } else {
            Some(BTreeMap::new())
        };
        let force = self.words("precompute.force_flags");
        let st = self.read_state_cached(&mut state);
        let targets = self.forced_homes(&mut state, &st);
        let mut guards = Vec::new();
        for home in &targets {
            let (live, _at, email) = Self::read_flags_cached(&mut state, &config_path(Path::new(home)));
            if Self::natural(&st, home, &force) || all_true(live.as_deref(), &force) {
                continue;
            }
            let has_live = live.as_ref().is_some_and(|f| !f.is_empty());
            let mut g = Map::new();
            g.insert("home".into(), Value::String(home.clone()));
            g.insert(
                "email".into(),
                email.map(Value::String).unwrap_or(Value::Null),
            );
            g.insert("lost".into(), Value::Bool(has_live));
            g.insert("telemetry_on".into(), Value::Array(Vec::new()));
            g.insert(
                "write".into(),
                Value::String(
                    if has_live {
                        "would re-force"
                    } else {
                        "no flag cache to force"
                    }
                    .into(),
                ),
            );
            guards.push(Value::Object(g));
        }
        let mut report = Map::new();
        report.insert("at".into(), Value::from(now));
        report.insert("dry_run".into(), Value::Bool(true));
        report.insert("fetched".into(), Value::Bool(false));
        report.insert("fetch_due".into(), Value::Bool(self.fetch_due(&st, now)));
        report.insert("rows".into(), Value::Array(Vec::new()));
        report.insert("guard".into(), Value::Array(guards));
        report.insert(
            "forced".into(),
            Value::Array(targets.into_iter().map(Value::String).collect()),
        );
        report
    }

    fn render_status(&self, st: &JsonMap, rows: &[JsonMap], seats: &[JsonMap]) -> Vec<String> {
        let join_or_none = |key: &str| {
            let w = self.words(key);
            if w.is_empty() {
                "none".into()
            } else {
                w.join(", ")
            }
        };
        let mut out = vec![format!(
            "precompute compaction (force {}; seats opted in: {}; proxy seats opted in: {}; excluded: {}; every known home forced: {})",
            join_or_none("precompute.force_flags"),
            join_or_none("precompute.seats"),
            join_or_none("precompute.proxy_seats"),
            join_or_none("precompute.exclude_seats"),
            if self.setting_bool("precompute.force_all_homes", false) {
                "on"
            } else {
                "off"
            },
        )];
        let words = self.words("precompute.arm_fractions");
        let unheard = if words.is_empty() { Vec::new() } else { self.unheard(&words) };
        if !unheard.is_empty() {
            out.push(format!("  precompute.arm_fractions: {} names no seat and no family of a seat fleet knows, so it sets nothing (`fleet seat list` has both names)", unheard.join(", ")));
        }
        let last_run = st.get("last_run").and_then(Value::as_object);
        let last_guard = st.get("last_guard").and_then(Value::as_object);
        out.push(format!(
            "  last fetch {} ({} account(s), {} error(s)); last guard {} ({} lost, {} failed)",
            clock_str(last_run.and_then(|m| m.get("at"))),
            opt_display(last_run.and_then(|m| m.get("accounts"))),
            opt_display(last_run.and_then(|m| m.get("errors"))),
            clock_str(last_guard.and_then(|m| m.get("at"))),
            opt_display(last_guard.and_then(|m| m.get("lost"))),
            opt_display(last_guard.and_then(|m| m.get("failed"))),
        ));
        for r in rows {
            let seat_part = match r.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(s) => format!(" (seat {s})"),
                None => String::new(),
            };
            let err_part = match r.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(e) => format!("; last fetch: {e}"),
                None => String::new(),
            };
            let set = if r.get("arm_set") == Some(&Value::Bool(true)) { " set by fleet (`fleet settings explain precompute.arm_fractions --seat SEAT`)" } else { "" };
            let arm_part = r.get("arm").and_then(Value::as_f64).map_or_else(String::new, |arm| format!("; head start {arm}{set}"));
            let tail = format!("{seat_part}{arm_part}{err_part}");
            let mode = r
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_uppercase();
            if r.get("proxy").and_then(Value::as_bool) == Some(true) {
                let email = r
                    .get("email")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("(no account)");
                let borrowed = r
                    .get("borrowed_from")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("its own cache");
                out.push(format!(
                    "  {mode:<8} {email:<28} proxy home (no login), flags from {borrowed}, checked {}{tail}",
                    clock_str(r.get("checked_at")),
                ));
                continue;
            }
            let email = r
                .get("email")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("?");
            let nat_str = match r.get("natural") {
                Some(v) if !matches!(v, Value::Null) => format_json_compact(v),
                _ => "unread".into(),
            };
            out.push(format!(
                "  {mode:<8} {email:<28} natural {nat_str}, checked {}{tail}",
                clock_str(r.get("checked_at")),
            ));
        }
        let mut idle = Vec::new();
        for r in seats {
            let seat = r.get("seat").and_then(Value::as_str).unwrap_or("?");
            let state_str = r.get("state").and_then(Value::as_str).unwrap_or("?");
            let proxy = r.get("proxy").and_then(Value::as_bool) == Some(true);
            if proxy && state_str == "NO-SESSION" {
                idle.push(seat.to_string());
                continue;
            }
            let remedy = if proxy {
                format!("it with `fleet seat relaunch {seat}`")
            } else {
                "it through `fleet launch`".into()
            };
            let pid_str = match r.get("pid").and_then(Value::as_i64) {
                Some(p) => format!(" pid {p}"),
                None => String::new(),
            };
            let missing_items: Vec<&str> = r
                .get("missing")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let missing_str = if state_str == NEEDS_START {
                match self.seat_helpers(seat) {
                    Some(0) => format!(" (its home has the flags, this process started without them: restart {remedy})"),
                    other => format!(" (its home has the flags, this process started without them; not now: {}; look at `fleet seat state {seat}`)", crate::seat_passes::keep_up(other)),
                }
            } else if missing_items.is_empty() {
                String::new()
            } else {
                match self.seat_helpers(seat) {
                    Some(0) => format!(" (missing {}: relaunch {remedy})", missing_items.join(", ")),
                    other => format!(" (missing {}; not now: {}; look at `fleet seat state {seat}`)", missing_items.join(", "), crate::seat_passes::keep_up(other)),
                }
            };
            out.push(format!(
                "  seat {seat:<28} {state_str:<10}{pid_str}{missing_str}{}",
                outcome_text(r),
            ));
        }
        if !idle.is_empty() {
            out.push(format!(
                "  {} opted-in proxy seat(s) with no live session: {}",
                idle.len(),
                idle.join(", "),
            ));
        }
        out
    }

    pub fn serve(&self, args: &[String], now: Option<f64>) -> PrecomputeAnswer {
        if let Some(early) = parse_early(args) {
            return early;
        }
        let parsed = match parse_args(args) {
            Ok(p) => p,
            Err(ans) => return ans,
        };
        let now = now.unwrap_or_else(now_epoch_s);
        match parsed {
            ParsedCmd::Status { as_json } => {
                let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                state.stamps.clear();
                state.covered = if self.setting_bool("precompute.force_all_homes", false) {
                    Some(self.coverage())
                } else {
                    Some(BTreeMap::new())
                };
                let st = self.read_state_cached(&mut state);
                let force = self.words("precompute.force_flags");
                let mut seats = self.seat_rows(&mut state, &st, &force);
                self.add_outcomes(&mut state, &mut seats, now);
                let rows = self.status_rows(&mut state, &st, &seats);
                if as_json {
                    let mut doc = Map::new();
                    doc.insert(
                        "accounts".into(),
                        Value::Array(rows.into_iter().map(Value::Object).collect()),
                    );
                    doc.insert(
                        "seats".into(),
                        Value::Array(seats.into_iter().map(Value::Object).collect()),
                    );
                    doc.insert(
                        "last_run".into(),
                        st.get("last_run").cloned().unwrap_or(Value::Null),
                    );
                    doc.insert(
                        "last_guard".into(),
                        st.get("last_guard").cloned().unwrap_or(Value::Null),
                    );
                    return PrecomputeAnswer {
                        lines: vec![format_json_pretty(&Value::Object(doc), 1, true)],
                        notes: Vec::new(),
                        rc: 0,
                    };
                }
                PrecomputeAnswer {
                    lines: self.render_status(&st, &rows, &seats),
                    notes: Vec::new(),
                    rc: 0,
                }
            }
            ParsedCmd::Refresh {
                as_json,
                dry_run,
                due,
            } => {
                let report = if dry_run {
                    self.dry_run(now)
                } else {
                    let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let st = self.read_state_cached(&mut state);
                    let fetching = !due || self.fetch_due(&st, now);
                    self.run_pass_inner(&mut state, now, fetching)
                };
                let lines = if as_json {
                    vec![format_json_pretty(&Value::Object(report.clone()), 1, true)]
                } else {
                    render_run(&report)
                };
                let guard_failed = report
                    .get("guard")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|g| {
                            g.as_object()
                                .and_then(|m| m.get("ok"))
                                .and_then(Value::as_bool)
                                == Some(false)
                        })
                    });
                if guard_failed {
                    return PrecomputeAnswer {
                        lines,
                        notes: Vec::new(),
                        rc: 1,
                    };
                }
                let non_proxy_rows: Vec<&JsonMap> = report
                    .get("rows")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_object)
                            .filter(|r| r.get("proxy").and_then(Value::as_bool) != Some(true))
                            .collect()
                    })
                    .unwrap_or_default();
                let all_errored = !non_proxy_rows.is_empty()
                    && non_proxy_rows.iter().all(|r| {
                        r.get("error")
                            .is_some_and(|v| !matches!(v, Value::Null))
                    });
                PrecomputeAnswer {
                    lines,
                    notes: Vec::new(),
                    rc: if all_errored { 1 } else { 0 },
                }
            }
        }
    }

    /// Start the resident background precompute refresher thread.
    pub fn start(self: Arc<Self>) -> io::Result<PrecomputeLoopHandle> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let me = Arc::clone(&self);
        let join = thread::Builder::new()
            .name("fleetd-precompute".into())
            .spawn(move || loop {
                let wait_s = fleetd_infra::dutyio::fold("fleetd-precompute", || me.watch_s());
                let (lock, cvar) = &*stop_bg;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard {
                    return;
                }
                let (guard, _) = cvar
                    .wait_timeout(guard, fleetd_infra::time::safe_duration_secs(wait_s))
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    return;
                }
                drop(guard);
                let _ = fleetd_infra::dutyio::fold("fleetd-precompute", || me.tick(now_epoch_s()));
            })?;
        Ok(PrecomputeLoopHandle {
            stop,
            join: Some(join),
        })
    }
}

/// Shutdown handle for the resident precompute background thread.
pub struct PrecomputeLoopHandle {
    stop: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl PrecomputeLoopHandle {
    pub fn stop(mut self) {
        {
            let (lock, cvar) = &*self.stop;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for PrecomputeLoopHandle {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.stop;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}


enum ParsedCmd {
    Status {
        as_json: bool,
    },
    Refresh {
        as_json: bool,
        dry_run: bool,
        due: bool,
    },
}

/// Whether `args` is a mutating `refresh` call (non-dry-run).
pub fn is_write_call(args: &[String]) -> bool {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return false;
    }
    matches!(
        parse_args(args),
        Ok(ParsedCmd::Refresh { dry_run: false, .. })
    )
}

fn read_words(setting: &SettingsFn, key: &str, default: &[&str]) -> Vec<String> {
    let raw: Vec<String> = match setting(key) {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Some(Value::String(s)) => s.split_whitespace().map(String::from).collect(),
        _ => default.iter().map(|s| (*s).to_string()).collect(),
    };
    raw.into_iter().filter(|w| !w.is_empty() && w != "none").collect()
}

/// Read kernel boot time (`btime`) from `<proc_root>/stat`.
fn read_btime(proc_root: &Path) -> Option<i64> {
    let stat = read_bounded(&proc_root.join("stat"), MAX_SMALL_FILE_BYTES).ok()?;
    let text = String::from_utf8_lossy(&stat);
    text.lines()
        .find_map(|line| line.strip_prefix("btime ").and_then(|rest| rest.trim().parse().ok()))
}

/// Boot time for `proc_root`: cached for the live kernel `/proc` (immutable until reboot; failures never cached),
/// always read fresh for non-`/proc` test fixtures.
fn btime_for(proc_root: &Path) -> Option<i64> {
    if proc_root == Path::new("/proc") {
        static REAL_BTIME: Mutex<Option<i64>> = Mutex::new(None);
        let mut held = REAL_BTIME.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bt) = *held {
            return Some(bt);
        }
        let bt = read_btime(proc_root)?;
        *held = Some(bt);
        return Some(bt);
    }
    read_btime(proc_root)
}

fn started_from_ticks(ticks: i64, proc_root: &Path) -> Option<f64> {
    let boot = btime_for(proc_root)?;
    Some(boot as f64 + ticks as f64 / 100.0)
}

/// Env keys [`Detector`] reads from `/proc/<pid>/environ` (cached per live `(pid, starttime)`).
const DETECTOR_ENV_KEYS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    PAIR[0].0,
    PAIR[1].0,
    COMPACT_ENV[0],
    COMPACT_ENV[1],
];

type Kept = ((i64, PathBuf, u64, i64), (Option<u32>, Option<String>));

/// Stat-keyed `.claude.json` flags and `settings.json` compact-env cache shareable between
/// [`PrecomputeRefresher`] and [`Detector`], so a rewritten `.claude.json` already read by the 15s watch
/// pass is a 0-byte cache hit on the 60s `timer:kernel:source:latch` poll. Pure leaf lock.
#[derive(Clone, Default)]
pub struct SharedHomes(Arc<Mutex<HomeReads>>);

impl SharedHomes {
    fn read_flags(&self, path: &Path) -> FlagsRead {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        held.flags(path)
    }

    /// Read only `cachedGrowthBookFeatures`, hitting either full or streamed cache on matching
    /// `FileStamp` and streaming without reading the file tail on miss (populating `streamed_features`
    /// so `Detector::flags_and_compact_env` also hits at 0 bytes).
    fn read_features_only(&self, path: &Path) -> Option<Arc<JsonMap>> {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        held.features_only(path)
    }

    fn invalidate_flags(&self, path: &Path) {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        held.flags.remove(path);
        held.streamed_features.remove(path);
    }

    fn compact_env(&self, home: &Path) -> BTreeMap<String, String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).compact_env(home)
    }

    fn flags_and_compact_env(&self, home: &Path) -> (Option<Arc<JsonMap>>, BTreeMap<String, String>) {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let features = held.features_only(&config_path(home));
        (features, held.compact_env(home))
    }

    fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = HomeReads::default();
    }
}

pub struct Detector {
    setting: SettingsFn,
    seat_names: SeatNamesFn,
    seat_record: SeatRecordFn,
    proc_root: PathBuf,
    kept: Mutex<BTreeMap<String, Kept>>,
    /// {outcome window: Outcomes}: one cursor per transcript, so a pass reads what each transcript gained since the last, never its last `bones.latch.tail_bytes` again.
    outcomes: Mutex<BTreeMap<usize, Arc<Mutex<Outcomes>>>>,
    notes: Mutex<BTreeMap<String, String>>,
    /// Each home's flags and settings env, by file stamp (optionally shared with [`PrecomputeRefresher`]).
    homes: SharedHomes,
    /// Live process env subset keyed by `(pid, starttime_ticks)` (pruned each `detect()`, cleared on `confirm()` mismatch).
    envs: Mutex<HashMap<(i64, i64), BTreeMap<String, String>>>,
    /// Where the transcript cursors outlive the process ([`Detector::with_checkpoints`]).
    checkpoints: Option<PathBuf>,
}

#[derive(Default)]
struct HomeReads {
    flags: HashMap<PathBuf, (FileStamp, FlagsRead)>,
    /// Features-only cache populated by streaming watch-tick / latch reads so neither `PrecomputeRefresher`
    /// nor `Detector` re-reads a rewritten `.claude.json` tail when only `cachedGrowthBookFeatures` is needed.
    streamed_features: HashMap<PathBuf, (FileStamp, Option<Arc<JsonMap>>)>,
    /// What those hold, each different one once: nearly every home was handed the same 1,984 features, 0.4 MiB parsed,
    /// and the homes of all seats held 70 MiB of copies.
    features: Vec<Weak<JsonMap>>,
    envs: HashMap<PathBuf, (FileStamp, BTreeMap<String, String>)>,
}

impl HomeReads {
    fn intern_features(features: &mut Vec<Weak<JsonMap>>, read: &mut Option<Arc<JsonMap>>) {
        if let Some(new) = read {
            features.retain(|held| held.strong_count() > 0);
            match features.iter().filter_map(Weak::upgrade).find(|held| held == new) {
                Some(held) => *new = held,
                None => features.push(Arc::downgrade(new)),
            }
        }
    }

    fn flags(&mut self, path: &Path) -> FlagsRead {
        let Self { flags, features, .. } = self;
        stamped(flags, path, |path| {
            let (mut read, at, email) = try_read_flags(path)?;
            Self::intern_features(features, &mut read);
            Some((read, at, email))
        }).unwrap_or_default()
    }

    fn features_only(&mut self, path: &Path) -> Option<Arc<JsonMap>> {
        let Some(stamp) = file_stamp(path) else {
            self.flags.remove(path);
            self.streamed_features.remove(path);
            return None;
        };
        if let Some((_, (feats, _, _))) = self.flags.get(path).filter(|(at, _)| *at == stamp) {
            return feats.clone();
        }
        if let Some((_, feats)) = self.streamed_features.get(path).filter(|(at, _)| *at == stamp) {
            return feats.clone();
        }
        let mut read = match try_read_features_streaming(path) {
            Some(feats) => feats,
            None => return self.flags(path).0,
        };
        Self::intern_features(&mut self.features, &mut read);
        if file_stamp(path) == Some(stamp) {
            if self.streamed_features.len() >= FLAG_CACHE_MAX && !self.streamed_features.contains_key(path) {
                self.streamed_features.clear();
            }
            self.streamed_features.insert(path.to_path_buf(), (stamp, read.clone()));
        }
        read
    }

    /// Cache only the home defaults used by arm_points and head_start_cause, never process overrides.
    fn compact_env(&mut self, home: &Path) -> BTreeMap<String, String> {
        stamped(&mut self.envs, &home.join("settings.json"), |path| {
            let mut env = settings_env(&read_json_object_bounded(path, MAX_SMALL_FILE_BYTES)?);
            env.retain(|key, _| COMPACT_ENV.contains(&key.as_str()));
            Some(env)
        }).unwrap_or_default()
    }
}

impl Detector {
    /// `setting` reads the five `bones.latch.*` keys plus `precompute.force_flags`; `seat_names` every seat, `seat_record`
    /// each seat's register record (its `harness`, `session`, `session_pid`, `session_pid_identity`).
    pub fn new(
        setting: SettingsFn,
        seat_names: SeatNamesFn,
        seat_record: SeatRecordFn,
        proc_root: PathBuf,
    ) -> Detector {
        Detector {
            setting,
            seat_names,
            seat_record,
            proc_root,
            kept: Mutex::new(BTreeMap::new()),
            outcomes: Mutex::new(BTreeMap::new()),
            notes: Mutex::new(BTreeMap::new()),
            homes: SharedHomes::default(),
            envs: Mutex::new(HashMap::new()),
            checkpoints: None,
        }
    }

    /// Share the stat-keyed `.claude.json` and `settings.json` cache with [`PrecomputeRefresher`].
    pub fn with_shared_homes(mut self, homes: SharedHomes) -> Detector {
        self.homes = homes;
        self
    }

    /// Keep each window's transcript cursors in `dir`, as the refresher keeps its own: without it every start of the
    /// front read the last `bones.latch.tail_bytes` of every watched transcript again.
    pub fn with_checkpoints(mut self, dir: PathBuf) -> Detector {
        self.checkpoints = Some(dir);
        self
    }

    /// Cached subset of `/proc/<pid>/environ` for a verified `(pid, starttime_ticks)`.
    /// Unreadable `/proc/<pid>/environ` is never cached so transient failures retry on the next poll.
    fn env_for_pid(&self, pid: i64, ticks: i64) -> BTreeMap<String, String> {
        let key = (pid, ticks);
        {
            let held = self.envs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = held.get(&key) {
                return hit.clone();
            }
        }
        let Some(env) = proc_read_environ(pid, &self.proc_root) else {
            return BTreeMap::new();
        };
        let mut kept = BTreeMap::new();
        for &name in DETECTOR_ENV_KEYS {
            if let Some(v) = env.get(name) {
                kept.insert(name.to_string(), v.clone());
            }
        }
        let mut held = self.envs.lock().unwrap_or_else(|e| e.into_inner());
        if held.len() >= FLAG_CACHE_MAX && !held.contains_key(&key) {
            held.clear();
        }
        held.insert(key, kept.clone());
        kept
    }

    fn outcomes(&self, window: usize) -> Arc<Mutex<Outcomes>> {
        let mut held = self.outcomes.lock().unwrap_or_else(|e| e.into_inner());
        held.entry(window)
            .or_insert_with(|| {
                let fresh = Outcomes::new(window);
                Arc::new(Mutex::new(match &self.checkpoints {
                    Some(dir) => fresh.with_checkpoint(dir.join(format!("latch-outcomes-{window}.json"))),
                    None => fresh,
                }))
            })
            .clone()
    }

    fn seat(&self, seat: &str) -> (Option<u32>, Option<String>) {
        self.seat_tracked(seat, None)
    }

    fn seat_tracked(&self, seat: &str, seen_pids: Option<&mut BTreeSet<(i64, i64)>>) -> (Option<u32>, Option<String>) {
        let rec = (self.seat_record)(seat).unwrap_or_default();
        let pid = rec.get("session_pid").and_then(Value::as_i64).filter(|p| *p > 0);
        let ident = rec
            .get("session_pid_identity")
            .and_then(Value::as_str)
            .map(String::from);
        let Some(ticks) = proc_alive_ticks(pid, ident.as_deref(), &self.proc_root) else {
            return (None, None);
        };
        let pid = pid.unwrap_or(0);
        if let Some(seen) = seen_pids {
            seen.insert((pid, ticks));
        }
        let env = self.env_for_pid(pid, ticks);
        let carries = PAIR.iter().all(|(k, v)| env.get(*k).map(String::as_str) == Some(*v));
        let Some(dir) = env.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) else {
            return (None, None); // not carrying the pair: a natural or bypassed seat, not this check's
        };
        if !carries {
            return (None, None);
        }
        let home = realpath_lossy(Path::new(dir));
        let force = read_words(&self.setting, "precompute.force_flags", &["tengu_sepia_moth"]);
        let (features, mut launch_env) = self.homes.flags_and_compact_env(&home);
        if !all_true(features.as_deref(), &force) {
            return (
                None,
                Some(format!(
                    "its home's flag cache does not hold {} (the flag-refresh guard re-forces it)",
                    force.join(", ")
                )),
            );
        }
        let feats = features.unwrap_or_default();
        launch_env.extend(env); // the process's own words win over its home's, as `effective_env` says
        let points = arm_points(&launch_env, &feats);
        if let Some(cause) = head_start_cause(&launch_env, points) {
            return (None, Some(cause));
        }
        let Some(arm) = points.and_then(|(arm, _)| arm) else {
            return (None, Some("its arm point does not read, so no compaction is known to have had a head start".to_string()));
        };
        let proxy = rec.get("harness").and_then(Value::as_str) == Some("claude-proxy");
        let window = (self.setting)(if proxy {
            "bones.latch.outcome_proxy_window"
        } else {
            "bones.latch.outcome_window"
        })
        .and_then(|v| is_number_non_bool(&v).map(|f| f as i64))
        .unwrap_or(0);
        if window <= 0 {
            return (None, Some("the outcome check is off".to_string()));
        }
        let session = rec
            .get("session")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_default();
        let outcomes = self.outcomes(window as usize);
        let mut outcomes = outcomes.lock().unwrap_or_else(|e| e.into_inner());
        let Some(path) = transcript_path(&mut outcomes, &home, &session) else {
            let clip: String = session.chars().take(8).collect();
            return (None, Some(format!("no transcript for session {clip}")));
        };
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let mark = (pid, path.clone(), size, window);
        let held = self.kept.lock().unwrap_or_else(|e| e.into_inner()).get(seat).cloned();
        if let Some((held_mark, verdict)) = held {
            if held_mark == mark {
                return verdict;
            }
        }
        let budget = {
            let raw = (self.setting)("bones.latch.tail_bytes")
                .and_then(|v| is_number_non_bool(&v).map(|f| f as i64))
                .unwrap_or(DEFAULT_TAIL_BYTES as i64);
            (raw.max(0) as usize).clamp(MIN_TAIL_BYTES, MAX_TAIL_BYTES)
        };
        let kept = outcomes.read(&path, budget); // the newest `window` auto compactions, oldest first
        let Some(since) = started_from_ticks(ticks, &self.proc_root) else {
            return (None, Some("its process's start does not read, so no compaction is known to be its own".to_string()));
        };
        let own: Vec<&BoundaryRow> = kept.iter().filter(|r| r.at.is_some_and(|at| at >= since)).collect();
        let rows: Vec<&BoundaryRow> =
            own.iter().copied().filter(|r| r.precomputed || r.tokens.is_some_and(|tokens| tokens >= arm)).collect();
        let unarmed = own.len() - rows.len();
        let undated = kept.iter().filter(|r| r.at.is_none()).count();
        // Complete as auto_compactions' own read was: `window` rows since the start, a kept row older than the start (the
        // read reached past it), or a tail read that reached the file's start.
        let complete = own.len() >= window as usize
            || kept.iter().any(|r| r.at.is_some_and(|at| at < since))
            || outcomes.whole.get(&path).copied().unwrap_or(false);
        let hit = rows.iter().filter(|r| r.precomputed).count();
        let verdict = if rows.len() >= window as usize && hit == 0 {
            (Some(pid as u32), None)
        } else {
            (
                None,
                Some(format!(
                    "{} of its last {} auto compaction(s) precomputed{}{}{}",
                    hit,
                    rows.len(),
                    if complete { "" } else { " (a floor)" },
                    if unarmed > 0 { format!(", and {unarmed} more not known to have reached its arm point") } else { String::new() },
                    if undated > 0 { format!(", and {undated} more with no readable time") } else { String::new() }
                )),
            )
        };
        self.kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seat.to_string(), (mark, (verdict.0, verdict.1.clone())));
        (verdict.0, verdict.1)
    }

    /// The fresh look before an act: `seat`'s verdict read again from its transcript's last `bones.latch.tail_bytes`, with no
    /// cursor, checkpoint or held answer, `Ok` only when it is LATCHED at `pid` still. A cursor is believed by the bytes
    /// before it, so a row changed earlier in the file stays miscounted until a cold read; nothing may end a live process
    /// on that. `record` reads the seat's register record, and must not come from the poll's own short memo: a seat that
    /// took another session under the same pid is judged by that session's transcript. When the two disagree what was held is dropped, so the next poll reads the transcript as this did.
    pub fn confirm(&self, seat: &str, pid: u32, record: SeatRecordFn) -> Result<(), String> {
        let fresh = Detector::new(
            Arc::clone(&self.setting),
            Arc::clone(&self.seat_names),
            record,
            self.proc_root.clone(),
        );
        let (now, why) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fresh.seat(seat)))
            .unwrap_or((None, Some("unreadable: a panic".to_string())));
        if now == Some(pid) {
            return Ok(());
        }
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).remove(seat);
        self.envs.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.homes.clear();
        let read = fresh.kept.lock().unwrap_or_else(|e| e.into_inner()).get(seat).map(|(mark, _)| mark.1.clone());
        if let Some(path) = read {
            let held: Vec<Arc<Mutex<Outcomes>>> =
                self.outcomes.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
            for o in held {
                o.lock().unwrap_or_else(|e| e.into_inner()).forget(&path);
            }
        }
        Err(match now {
            Some(other) => format!("it runs as pid {other}"),
            None => why.unwrap_or_else(|| "its process is gone, or is not one this check reads".to_string()),
        })
    }

    pub fn detect(&self) -> (BTreeMap<String, u32>, BTreeMap<String, String>) {
        let (mut latched, mut why) = (BTreeMap::new(), BTreeMap::new());
        let mut seen_pids: BTreeSet<(i64, i64)> = BTreeSet::new();
        let names: BTreeSet<String> = (self.seat_names)().into_iter().collect();
        for seat in &names {
            let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.seat_tracked(seat, Some(&mut seen_pids))
            }))
            .unwrap_or((None, Some("unreadable: a panic".to_string())));
            match verdict {
                (Some(pid), _) => {
                    latched.insert(seat.clone(), pid);
                }
                (None, Some(note)) => {
                    why.insert(seat.clone(), note);
                }
                (None, None) => {}
            }
        }
        self.envs.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| seen_pids.contains(k));
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|s, _| names.contains(s));
        let live: BTreeSet<PathBuf> = kept.values().map(|(mark, _)| mark.1.clone()).collect();
        let held: Vec<Arc<Mutex<Outcomes>>> =
            self.outcomes.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
        for o in held {
            let mut o = o.lock().unwrap_or_else(|e| e.into_inner());
            o.whole.retain(|p, _| live.contains(p));
            o.save_if_dirty();
        }
        *self.notes.lock().unwrap_or_else(|e| e.into_inner()) = why.clone();
        (latched, why)
    }

    pub fn notes(&self) -> BTreeMap<String, String> {
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn detect_seam(&self) -> Result<BTreeMap<String, u32>, String> {
        let (latched, _) = self.detect();
        Ok(latched)
    }
}

fn transcript_path(outcomes: &mut Outcomes, home: &Path, session: &str) -> Option<PathBuf> {
    PrecomputeRefresher::transcript_path(outcomes, home, session)
}

fn parse_early(args: &[String]) -> Option<PrecomputeAnswer> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Some(PrecomputeAnswer {
            lines: USAGE.split('\n').map(String::from).collect(),
            notes: Vec::new(),
            rc: 0,
        });
    }
    if args.len() == 1 && args[0] == "--install-timer" {
        return Some(PrecomputeAnswer {
            lines: vec![no_timer_line("--install-timer")],
            notes: Vec::new(),
            rc: 0,
        });
    }
    None
}

fn parse_args(args: &[String]) -> Result<ParsedCmd, PrecomputeAnswer> {
    let (sub, rest): (&str, &[String]) = match args.first() {
        Some(first) if !first.starts_with('-') => (first.as_str(), &args[1..]),
        _ => ("status", args),
    };
    let allowed: &[&str] = match sub {
        "status" => &["--json"],
        "refresh" => &["--json", "--dry-run", "--due"],
        "watch" => &[],
        other => {
            return Err(PrecomputeAnswer {
                lines: Vec::new(),
                notes: vec![
                    format!("fleet precompute: unknown subverb {}", py_repr_str(other)),
                    USAGE.to_string(),
                ],
                rc: 2,
            });
        }
    };
    if let Some(bad) = rest.iter().find(|a| !allowed.contains(&a.as_str())) {
        return Err(PrecomputeAnswer {
            lines: Vec::new(),
            notes: vec![
                format!(
                    "fleet precompute {sub}: unknown argument {}",
                    py_repr_str(bad)
                ),
                USAGE.to_string(),
            ],
            rc: 2,
        });
    }
    if sub == "watch" {
        return Err(PrecomputeAnswer {
            lines: vec![no_timer_line("watch")],
            notes: Vec::new(),
            rc: 0,
        });
    }
    let as_json = rest.iter().any(|a| a == "--json");
    if sub == "status" {
        Ok(ParsedCmd::Status { as_json })
    } else {
        Ok(ParsedCmd::Refresh {
            as_json,
            dry_run: rest.iter().any(|a| a == "--dry-run"),
            due: rest.iter().any(|a| a == "--due"),
        })
    }
}

fn py_repr_str(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn gmtime_ymd_hm(ts: f64) -> String {
    let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(ts.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
    match (stamp.get(..10), stamp.get(11..16)) {
        (Some(day), Some(hm)) => format!("{day} {hm}Z"),
        _ => "?".into(),
    }
}

/// A number as Python prints it: an int's digits, a float's repr.
fn py_number(n: &serde_json::Number) -> String {
    match (n.as_i64(), n.as_u64(), n.as_f64()) {
        (Some(i), _, _) => i.to_string(),
        (_, Some(u), _) => u.to_string(),
        (_, _, Some(f)) => fleetd_infra::pyjson::float_repr(f),
        _ => "None".into(),
    }
}

fn clock_str(v: Option<&Value>) -> String {
    match v.and_then(is_number_non_bool) {
        Some(ts) => gmtime_ymd_hm(ts),
        None => "never".into(),
    }
}

fn opt_display(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) => py_number(n),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        _ => "?".into(),
    }
}

fn outcome_text(row: &JsonMap) -> String {
    let mut text = if let Some(Value::Object(out)) = row.get("outcome") {
        let n = out.get("n").and_then(Value::as_i64).unwrap_or(0);
        let pre = out
            .get("precomputed")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let med = format_opt_float(out.get("median_s"));
        let max = format_opt_float(out.get("max_s"));
        format!(" last {n} auto: {pre} precomputed, median {med}s, max {max}s")
    } else {
        String::new()
    };
    if let Some(red) = row.get("red").and_then(Value::as_str) {
        text.push_str("; SLOW: ");
        text.push_str(red);
    }
    if let Some(n) = row.get("under_arm").and_then(Value::as_i64) {
        text.push_str(&format!("; {n} began under its arm point (a quiet session compacts before its cache ends), no miss"));
    }
    if let Some(cause) = row
        .get("arm_cause")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        text.push_str("; ");
        text.push_str(cause);
    }
    text
}

fn format_opt_float(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) => py_number(n),
        _ => "None".into(),
    }
}

fn extract_telemetry_pids(g: &JsonMap) -> Vec<i64> {
    let mut pids: Vec<i64> = g
        .get("telemetry_on")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_array()?.get(1)?.as_i64())
                .collect()
        })
        .unwrap_or_default();
    pids.sort_unstable();
    pids
}

fn format_telemetry_on(g: &JsonMap, empty_word: &str) -> String {
    let items: Vec<String> = g
        .get("telemetry_on")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let pair = item.as_array()?;
                    let who = pair.first()?.as_str()?;
                    let pid = pair.get(1)?.as_i64()?;
                    Some(format!("{who} pid {pid}"))
                })
                .collect()
        })
        .unwrap_or_default();
    if items.is_empty() {
        empty_word.into()
    } else {
        items.join(", ")
    }
}

pub fn render_run(report: &JsonMap) -> Vec<String> {
    let dry_run = report.get("dry_run").and_then(Value::as_bool) == Some(true);
    let fetched = report.get("fetched").and_then(Value::as_bool) == Some(true);
    let fetch_due = report.get("fetch_due").and_then(Value::as_bool) == Some(true);
    let rows_len = report
        .get("rows")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    let detail = if fetched {
        format!("{rows_len} account(s)")
    } else if !dry_run {
        "guard pass, no fetch due".into()
    } else if fetch_due {
        "a fetch is due".into()
    } else {
        "a fetch is not due".into()
    };
    let mut out = vec![format!(
        "fleet precompute refresh{}: {detail}",
        if dry_run { " (dry run)" } else { "" }
    )];
    if let Some(guards) = report.get("guard").and_then(Value::as_array) {
        for g in guards.iter().filter_map(Value::as_object) {
            let tag = if g.get("lost").and_then(Value::as_bool) == Some(true) {
                "LOST"
            } else {
                "REFORCE"
            };
            let email = g
                .get("email")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("?");
            let home = g.get("home").and_then(Value::as_str).unwrap_or("?");
            let tel = format_telemetry_on(g, "none");
            let write = g.get("write").and_then(Value::as_str).unwrap_or("");
            out.push(format!(
                "  {tag:<8} {email:<28} {home}; telemetry-on: {tel}; {write}"
            ));
        }
    }
    if let Some(left) = report.get("left").and_then(Value::as_array) {
        for home in left.iter().filter_map(Value::as_str) {
            out.push(format!(
                "  LEFT     no live seat runs here, no longer forced: {home}"
            ));
        }
    }
    if let Some(gone) = report.get("gone").and_then(Value::as_array) {
        for home in gone.iter().filter_map(Value::as_str) {
            out.push(format!(
                "  GONE     its directory no longer exists, no longer forced: {home}"
            ));
        }
    }
    if let Some(Value::Bool(posted)) = report.get("guard_posted") {
        out.push(format!(
            "  lost forced home(s) posted to chat: {}",
            if *posted { "yes" } else { "FAILED" }
        ));
    }
    if let Some(rows) = report.get("rows").and_then(Value::as_array) {
        for r in rows.iter().filter_map(Value::as_object) {
            if let Some(err) = r
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let who = r
                    .get("email")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| r.get("home").and_then(Value::as_str))
                    .unwrap_or("?");
                out.push(format!("  SKIP     {who:<28} {err}"));
            } else if r.get("proxy").and_then(Value::as_bool) == Some(true) {
                let mode = r
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_uppercase();
                let email = r
                    .get("email")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("(no account)");
                let borrowed = r
                    .get("borrowed_from")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("its own cache");
                let w = match r.get("write").and_then(Value::as_str).filter(|s| !s.is_empty())
                {
                    Some(w) => format!("; {w}"),
                    None => String::new(),
                };
                out.push(format!(
                    "  {mode:<8} {email:<28} proxy home, flags from {borrowed}{w}"
                ));
            } else {
                let mode = r
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_uppercase();
                let email = r
                    .get("email")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("?");
                let nat = r
                    .get("natural")
                    .map(format_json_compact)
                    .unwrap_or_else(|| "null".into());
                let flipped = if r
                    .get("flipped")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                {
                    " FLIPPED"
                } else {
                    ""
                };
                let w = match r.get("write").and_then(Value::as_str).filter(|s| !s.is_empty())
                {
                    Some(w) => format!("; {w}"),
                    None => String::new(),
                };
                out.push(format!(
                    "  {mode:<8} {email:<28} natural {nat}{flipped}{w}"
                ));
            }
        }
    }
    if let Some(forced) = report.get("forced").and_then(Value::as_array) {
        for home in forced.iter().filter_map(Value::as_str) {
            out.push(format!("  FORCED   {home}"));
        }
    }
    if let Some(Value::Bool(posted)) = report.get("posted") {
        out.push(format!(
            "  natural rollout posted to chat: {}",
            if *posted { "yes" } else { "FAILED" }
        ));
    }
    if let Some(bypass) = report.get("bypass_named").and_then(Value::as_array) {
        let names: Vec<&str> = bypass.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            out.push(format!(
                "  bypassed seat(s) named in chat: {}",
                names.join(", ")
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn write_creds(home: &Path, expires_ms: i64) {
        let mut oauth = Map::new();
        oauth.insert("expiresAt".into(), Value::from(expires_ms));
        let mut doc = Map::new();
        doc.insert("claudeAiOauth".into(), Value::Object(oauth));
        fs::write(
            home.join(CREDS),
            format_json_compact(&Value::Object(doc)),
        )
        .unwrap();
    }

    #[test]
    fn opted_in_matches_python_rules() {
        let all = vec!["all".to_string()];
        let none: Vec<String> = vec![];
        let excl = vec!["bad-seat".to_string(), "bad-fam".to_string()];
        assert!(precompute_opted_in(Some("s1"), Some("claude"), false, &all, &none, &excl));
        assert!(!precompute_opted_in(Some("bad-seat"), Some("claude"), false, &all, &none, &excl));
        assert!(!precompute_opted_in(Some("s2"), Some("bad-fam"), false, &all, &none, &excl));
        assert!(!precompute_opted_in(Some("p1"), Some("codex"), true, &all, &none, &excl));
        assert!(precompute_opted_in(
            Some("p1"),
            Some("codex"),
            true,
            &none,
            &["codex".to_string()],
            &excl
        ));
    }

    #[test]
    fn arm_points_and_head_start_cause_match_python() {
        let mut env = BTreeMap::new();
        env.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), "400000".into());
        env.insert("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), "80".into());
        let mut default_entry = Map::new();
        default_entry.insert("repl".into(), Value::from(0.15));
        default_entry.insert("sdk".into(), Value::from(0.15));
        let mut table = Map::new();
        table.insert("default".into(), Value::Object(default_entry));
        let mut feats = Map::new();
        feats.insert(ARM_TABLE.into(), Value::Object(table));

        let pts = arm_points(&env, &feats);
        assert_eq!(pts, Some((Some(304_000), 304_000)));
        let cause = head_start_cause(&env, pts).unwrap();
        assert!(cause.contains("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE=80"));
        assert!(cause.contains("304,000 tokens"));

        // Healthy head start produces no cause
        env.insert("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), "700000".into());
        env.insert("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), "90".into());
        let pts_ok = arm_points(&env, &Map::new());
        assert_eq!(head_start_cause(&env, pts_ok), None);
    }

    #[test]
    fn outcomes_cursor_reads_tail_and_appends_incrementally() {
        let dir = tmp_dir("outcomes");
        let path = dir.join("sess.jsonl");
        let line = |pre: bool, ms: i64| {
            let row = serde_json::json!({"type": "system", "subtype": "compact_boundary", "timestamp": "2027-01-15T08:00:00Z",
                "compactMetadata": {"trigger": "auto", "precomputed": pre, "durationMs": ms}});
            format!("{row}\n")
        };
        fs::write(&path, format!("{}{}", line(false, 67000), line(true, 71000))).unwrap();

        let mut outcomes = Outcomes::new(STATUS_WINDOW);
        let rows = outcomes.read(&path, 1 << 20);
        assert_eq!(rows.len(), 2);
        let bytes_after_seed = outcomes.bytes_read;

        // Second read at rest reads 0 bytes.
        let rows2 = outcomes.read(&path, 1 << 20);
        assert_eq!(rows2.len(), 2);
        assert_eq!(outcomes.bytes_read, bytes_after_seed);

        // Append one line and verify only appended bytes are read.
        let extra = line(false, 60000);
        let mut fh = OpenOptions::new().append(true).open(&path).unwrap();
        io::Write::write_all(&mut fh, extra.as_bytes()).unwrap();
        let rows3 = outcomes.read(&path, 1 << 20);
        assert_eq!(rows3.len(), 3);
        assert_eq!(outcomes.bytes_read, bytes_after_seed + extra.len() as u64);

        let sum = summary(&rows3).unwrap();
        assert_eq!(sum.get("n"), Some(&Value::from(3)));
        assert_eq!(sum.get("precomputed"), Some(&Value::from(1)));
        assert_eq!(sum.get("median_s"), Some(&Value::from(67.0)));
        assert_eq!(sum.get("max_s"), Some(&Value::from(71.0)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_and_refresh_due_and_dry_run() {
        let dir = tmp_dir("verb");
        let global_dir = dir.join("global");
        let orca_dir = dir.join("orca");
        let home = orca_dir.join("claude-profiles").join("p1").join("home");
        let mut flags = Map::new();
        flags.insert("tengu_sepia_moth".into(), Value::Bool(false));
        flags.insert("kill".into(), Value::Bool(true));
        write_claude_config(&home, "a@example.invalid", flags);
        write_creds(&home, 2_000_000_000_000);

        let orca_str = orca_dir.to_string_lossy().into_owned();
        let telemetry = Arc::new(AtomicBool::new(false));
        let telemetry_word = Arc::clone(&telemetry);
        let settings: SettingsFn = Arc::new(move |key: &str| match key {
            "seats.do_not_track" => telemetry_word.load(Ordering::SeqCst).then_some(Value::Bool(false)),
            "seats.orca_user_data" => Some(Value::String(orca_str.clone())),
            "precompute.seats" => Some(Value::Array(vec![Value::String("cred-steward-seat".into())])),
            "precompute.proxy_seats" => Some(Value::Array(vec![Value::String("none".into())])),
            "precompute.exclude_seats" => Some(Value::Array(vec![Value::String("none".into())])),
            "precompute.force_flags" => Some(Value::Array(vec![Value::String("tengu_sepia_moth".into())])),
            "precompute.force_all_homes" => Some(Value::Bool(true)),
            "precompute.interval_s" => Some(Value::from(21_600)),
            "precompute.guard_interval_s" => Some(Value::from(600)),
            "bones.precompute.enabled" => Some(Value::Bool(true)),
            "bones.precompute.claude" => Some(Value::String("/bin/sh".into())),
            _ => None,
        });
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetches_bg = Arc::clone(&fetches);
        let fake_run: RunFn = Arc::new(move |_prog, scratch, _env, _timeout| {
            fetches_bg.fetch_add(1, Ordering::SeqCst);
            let mut f = Map::new();
            f.insert("tengu_sepia_moth".into(), Value::Bool(false));
            f.insert("kill".into(), Value::Bool(true));
            write_claude_config(scratch, "a@example.invalid", f);
            Ok(0)
        });

        let ref_ = PrecomputeRefresher::with_overrides(
            global_dir.clone(),
            dir.clone(),
            dir.join("proc"),
            settings,
            Arc::new(Vec::new),
            Arc::new(|_| None),
            Arc::new(|_, _| true),
            fake_run,
        );

        let now = 1_800_000_000.0;
        // danger: reached-people: as shipped, Claude Code is never started with its telemetry on, also when asked for a refresh now
        assert_eq!(ref_.serve(&["refresh".into()], Some(now)).rc, 0);
        assert!(ref_.tick(now).is_none_or(|report| report.get("fetched") == Some(&Value::Bool(false))));
        assert_eq!(fetches.load(Ordering::SeqCst), 0);
        telemetry.store(true, Ordering::SeqCst);
        let mut natural = Map::new();
        natural.insert("tengu_sepia_moth".into(), Value::Bool(false));
        natural.insert("kill".into(), Value::Bool(true));
        write_claude_config(&home, "a@example.invalid", natural);

        // Dry-run writes nothing
        let dry = ref_.serve(
            &["refresh".into(), "--dry-run".into()],
            Some(now),
        );
        assert_eq!(dry.rc, 0);
        assert_eq!(dry.lines[0], "fleet precompute refresh (dry run): a fetch is due");
        assert!(dry.lines.join("\n").contains("would re-force"));
        assert_eq!(fetches.load(Ordering::SeqCst), 0);

        // Refresh fetches and forces
        let run = ref_.serve(&["refresh".into()], Some(now));
        assert_eq!(run.rc, 0);
        assert_eq!(run.lines[0], "fleet precompute refresh: 1 account(s)");
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        let live_flags = read_flags(&config_path(&home)).0.unwrap();
        assert_eq!(live_flags.get("tengu_sepia_moth"), Some(&Value::Bool(true)));

        // Drop flag, then refresh --due runs guard pass (no fetch) and re-forces
        let mut dropped = Map::new();
        dropped.insert("tengu_sepia_moth".into(), Value::Bool(false));
        dropped.insert("kill".into(), Value::Bool(true));
        write_claude_config(&home, "a@example.invalid", dropped);
        let due = ref_.serve(&["refresh".into(), "--due".into()], Some(now + 60.0));
        assert_eq!(due.rc, 0);
        assert_eq!(due.lines[0], "fleet precompute refresh: guard pass, no fetch due");
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        let re_forced = read_flags(&config_path(&home)).0.unwrap();
        assert_eq!(re_forced.get("tengu_sepia_moth"), Some(&Value::Bool(true)));

        // watch / --install-timer / invalid args
        assert_eq!(ref_.serve(&["watch".into()], Some(now)).rc, 0);
        assert_eq!(ref_.serve(&["--install-timer".into()], Some(now)).rc, 0);
        assert_eq!(ref_.serve(&["nonsense".into()], Some(now)).rc, 2);
        assert_eq!(ref_.serve(&["status".into(), "--due".into()], Some(now)).rc, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    // danger: stuck: a new proxy seat waits minutes at every compaction, and nothing says so
    #[test]
    fn the_guard_fills_a_proxy_home_made_after_the_last_fetch() {
        const BOOT: i64 = 1_799_000_000;
        let dir = tmp_dir("late-home");
        let (global, source, home, proc) = (dir.join("global"), dir.join("account"), dir.join("proxy/claude"), dir.join("proc"));
        for d in [global.join(".state"), home.clone(), proc.clone()] { fs::create_dir_all(d).unwrap(); }
        fs::write(proc.join("stat"), format!("btime {BOOT}\n")).unwrap();
        let mut flags = Map::new();
        flags.insert("tengu_sepia_moth".into(), Value::Bool(false));
        flags.insert("kept".into(), Value::from(7));
        write_claude_config(&source, "a@example.invalid", flags);
        fs::write(config_path(&home), r#"{"hasCompletedOnboarding": true}"#).unwrap();
        let now = (BOOT + 10_000) as f64;
        let from = fs::canonicalize(&source).unwrap();
        let state = serde_json::json!({"last_run": {"at": now}, "launches": {}, "accounts": {from.to_str().unwrap():
            {"email": "a@example.invalid", "fetched_at_ms": 1_700_000_000_000_i64, "checked_at": now, "natural": {"tengu_sepia_moth": false}}}});
        fs::write(global.join(".state").join(STATE), state.to_string()).unwrap();

        let record = Arc::new(Mutex::new(Map::new()));
        // The seat's process, started so many seconds after the boot, with the words a start gives it.
        let runs = |pid: i64, started: i64| {
            let at = proc.join(pid.to_string());
            fs::create_dir_all(&at).unwrap();
            fs::write(at.join("stat"), format!("{pid} (claude) S 1 {}{}\n", "0 ".repeat(17), started * 100)).unwrap();
            let words = [format!("CLAUDE_CONFIG_DIR={}", home.display()), format!("{}={}", PAIR[0].0, PAIR[0].1), format!("{}={}", PAIR[1].0, PAIR[1].1)];
            fs::write(at.join("environ"), words.join("\0")).unwrap();
            *record.lock().unwrap() = serde_json::json!({"harness": "claude-proxy", "config_home": home, "session_pid": pid,
                "session_pid_identity": format!("proc:{}", started * 100)}).as_object().unwrap().clone();
        };
        let made = || {
            let read = Arc::clone(&record);
            PrecomputeRefresher::with_overrides(
                global.clone(), dir.clone(), proc.clone(),
                Arc::new(|key: &str| (key == "precompute.force_all_homes").then_some(Value::Bool(true))),
                Arc::new(|| vec!["late".to_string()]),
                Arc::new(move |_: &str| Some(read.lock().unwrap().clone())),
                Arc::new(|_, _| true),
                Arc::new(|_, _, _, _| panic!("no fetch is due")),
            )
        };
        let status = || made().serve(&["status".into()], Some(now + 90.0)).lines.join("\n");

        runs(77, 9_000);
        let ran = made().serve(&["refresh".into(), "--due".into()], Some(now + 60.0));
        assert_eq!(ran.rc, 0, "{:?}", ran.lines);
        let filled = read_flags(&config_path(&home)).0.unwrap_or_default();
        assert_eq!((filled.get("tengu_sepia_moth"), filled.get("kept")), (Some(&Value::Bool(true)), Some(&Value::from(7))), "the guard fills it: {:?}", ran.lines);
        assert!(fs::read_to_string(config_path(&home)).unwrap().contains("hasCompletedOnboarding"), "the rest of the file stays");
        let said = status();
        assert!(said.contains("flags from a@example.invalid") && said.contains("NEEDS-START") && !said.contains("CARRIED"), "it says so: {said}");

        runs(78, 10_100);
        let said = status();
        assert!(said.contains("CARRIED") && !said.contains("NEEDS-START"), "{said}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sense_reds_a_seat_whose_newest_compaction_was_not_precomputed() {
        let dir = tmp_dir("sense");
        let home = dir.join("home");
        let mut flags = Map::new();
        flags.insert("tengu_sepia_moth".into(), Value::Bool(false));
        write_claude_config(&home, "a@example.invalid", flags);
        let force = vec!["tengu_sepia_moth".to_string()];
        let now = 1_800_000_000.0;
        let row_at = |at: f64, pre: bool, ms: f64| BoundaryRow { at: Some(at), auto: true, precomputed: pre, ms: Some(ms), tokens: None };
        let lapsed = [row_at(now - 90_000.0, true, 2_500.0), row_at(now - 7_200.0, false, 71_000.0), row_at(now - 600.0, false, 118_000.0)];
        let mut row = Map::new();
        sense(&mut row, &lapsed, Some(408_000), &home, &force, now, 86_400.0);
        assert_eq!(row.get("last_precomputed"), Some(&Value::Bool(false)));
        assert_eq!(row.get("missed"), Some(&Value::from(2)));
        assert_eq!(row.get("missed_median_s"), Some(&Value::from(94.5)));
        assert_eq!(row.get("flag"), Some(&Value::Bool(false)));
        let red = row.get("red").and_then(Value::as_str).expect("a slow newest compaction reads red");
        assert!(red.contains("took 118.0 s") && red.contains("tengu_sepia_moth false"), "{red}");
        // Paged, unless its launch words give precompute no head start: then no compaction of it can be precomputed.
        assert_eq!(slow_red(&row, now, 86_400.0), Some(red));
        // TOOTH: a compaction of 25 hours before was paged as "0 in the last 86400 s were not".
        assert_eq!(slow_red(&row, now + 85_000.0, 86_400.0), Some(red), "inside the window");
        assert_eq!(slow_red(&row, now + 90_000.0, 86_400.0), None, "past the window it is told by the status, not paged");
        let mut undated = row.clone();
        undated.insert("last_at".into(), Value::Null);
        assert_eq!(slow_red(&undated, now, 86_400.0), None, "no readable time");
        let mut small = row.clone();
        small.insert("arm_cause".into(), Value::from("its window is under 200,000 tokens, where precompute never arms"));
        assert_eq!(slow_red(&small, now, 86_400.0), None);
        // Forced again: the newest compaction precomputed, so no verdict, though older misses stay counted in the window.
        let mut cured = Map::new();
        cured.insert("tengu_sepia_moth".into(), Value::Bool(true));
        write_claude_config(&home, "a@example.invalid", cured);
        let healed = [row_at(now - 7_200.0, false, 71_000.0), row_at(now - 60.0, true, 3_000.0)];
        let mut row = Map::new();
        sense(&mut row, &healed, Some(408_000), &home, &force, now, 86_400.0);
        assert_eq!(row.get("red"), Some(&Value::Null));
        assert_eq!(row.get("last_precomputed"), Some(&Value::Bool(true)));
        assert_eq!(row.get("missed"), Some(&Value::from(1)));
        assert_eq!(row.get("flag"), Some(&Value::Bool(true)));
        // TOOTH: a lead's quiet session was compacted under its arm point four times in a day, and paged as four misses of
        // a precompute that never had a size to start at. A miss at full size is still told, whatever came after it.
        let sized = |at: f64, tokens: i64| BoundaryRow { tokens: Some(tokens), ..row_at(at, false, 52_300.0) };
        let mut row = Map::new();
        sense(&mut row, &[sized(now - 7_200.0, 222_328), sized(now - 60.0, 233_700)], Some(408_000), &home, &force, now, 86_400.0);
        assert_eq!((row.get("red"), row.get("missed"), row.get("under_arm")), (Some(&Value::Null), Some(&Value::from(0)), Some(&Value::from(2))));
        assert_eq!(slow_red(&row, now, 86_400.0), None);
        assert!(outcome_text(&row).contains("2 began under its arm point"), "{}", outcome_text(&row));
        let mut row = Map::new();
        sense(&mut row, &[sized(now - 7_200.0, 431_000), sized(now - 60.0, 233_700)], Some(408_000), &home, &force, now, 86_400.0);
        assert!(slow_red(&row, now, 86_400.0).is_some_and(|red| red.contains("; 1 of its compactions")), "{row:?}");
        let mut row = Map::new();
        sense(&mut row, &[sized(now - 60.0, 233_700)], None, &home, &force, now, 86_400.0);
        assert!(slow_red(&row, now, 86_400.0).is_some(), "an arm point that does not read excuses nothing");
        // No compaction read: no verdict either way.
        let mut row = Map::new();
        sense(&mut row, &[], None, &dir.join("gone"), &force, now, 86_400.0);
        assert_eq!(row.get("red"), Some(&Value::Null));
        assert_eq!(row.get("flag"), Some(&Value::Null));
        let _ = fs::remove_dir_all(&dir);
    }

    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testsupport/thread_io.rs"));

    /// Hub Phase 5 regression + A/B `/proc/thread-self/io` proof for `fleetd-precompute`:
    /// Guard passes over 20 unchanged ~150 KiB `.claude.json` homes must hit the stat-keyed flag cache
    /// (cutting per-pass rchar by >10x) and immediately detect + re-force when a home loses the flag.
    #[test]
    fn p5_guard_pass_caches_unchanged_claude_json_and_invalidates_on_edit() {
        let dir = tmp_dir("p5-flag-cache");
        let global = dir.join("global");
        let user_home = dir.join("user");
        let orca_profiles = user_home.join(".config/orca/claude-profiles");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&orca_profiles).unwrap();

        let pad = "p".repeat(140_000);
        let mut homes = Vec::new();
        for i in 0..20usize {
            let h = orca_profiles.join(format!("prof-{i:02}/home"));
            fs::create_dir_all(&h).unwrap();
            let doc = serde_json::json!({
                "cachedGrowthBookFeatures": {"tengu_sepia_moth": true},
                "cachedGrowthBookFeaturesFetchedAt": 1_700_000_000_000.0,
                "oauthAccount": {"emailAddress": format!("acct-{i}@example.invalid")},
                "projects": {"pad": pad}
            });
            fs::write(config_path(&h), serde_json::to_vec(&doc).unwrap()).unwrap();
            homes.push(h);
        }

        let orca_dir = user_home.join(".config/orca").to_string_lossy().into_owned();
        let setting: SettingsFn = Arc::new(move |k: &str| match k {
            "seats.orca_user_data" => Some(Value::String(orca_dir.clone())),
            "precompute.force_all_homes" => Some(Value::Bool(true)),
            "precompute.guard_interval_s" => Some(Value::from(60)),
            "precompute.interval_s" => Some(Value::from(86_400)),
            _ => None,
        });
        let refresher = PrecomputeRefresher::with_overrides(
            global.clone(),
            user_home.clone(),
            dir.join("proc"),
            setting,
            Arc::new(Vec::new),
            Arc::new(|_| None),
            Arc::new(|_, _| true),
            Arc::new(|_, _, _, _| Ok(0)),
        );
        // Seed precompute.json with a recent last_run so ticks run guard passes (not headless fetches).
        fs::create_dir_all(global.join(".state")).unwrap();
        let now = 1_797_200_000.0;
        fs::write(
            refresher.state_path(),
            serde_json::json!({"schema": 1, "accounts": {}, "launches": {}, "last_run": {"at": now - 10.0}}).to_string(),
        )
        .unwrap();

        // Cold guard pass 1: populates flag_cache (~2.8 MiB read once instead of 2x).
        let (c0, cs0) = thread_io();
        let r1 = refresher.tick(now).expect("cold guard pass runs");
        let (c1, cs1) = thread_io();
        let cold_rchar = c1.saturating_sub(c0);
        let cold_syscr = cs1.saturating_sub(cs0);
        assert_eq!(r1.get("fetched"), Some(&Value::Bool(false)));
        assert!(cold_rchar > 2_000_000, "cold pass must read seeded configs: {cold_rchar}");

        // Warm guard pass 2 (after guard_interval_s) + 5 idle watch ticks: must read <256 KiB total.
        let (w0, ws0) = thread_io();
        for step in 1..=5 {
            assert!(refresher.tick(now + step as f64 * 5.0).is_none());
        }
        let r2 = refresher.tick(now + 120.0).expect("warm guard pass runs");
        let (w1, ws1) = thread_io();
        let warm_rchar = w1.saturating_sub(w0);
        let warm_syscr = ws1.saturating_sub(ws0);
        eprintln!("AB_PRECOMPUTE: cold=({cold_rchar} B, {cold_syscr} syscr) warm_guard+5ticks=({warm_rchar} B, {warm_syscr} syscr)");
        assert_eq!(r2.get("fetched"), Some(&Value::Bool(false)));
        assert!(
            warm_rchar * 10 < cold_rchar && warm_rchar < 256_000,
            "warm guard pass + 5 ticks must hit flag_cache (>10x drop): warm_rchar={warm_rchar} cold_rchar={cold_rchar} warm_syscr={warm_syscr} cold_syscr={cold_syscr}"
        );

        // Regression tooth: flip flag off in home 0 (new size/mtime) -> next tick must detect loss and re-force.
        let mutated = serde_json::json!({
            "cachedGrowthBookFeatures": {"tengu_sepia_moth": false},
            "cachedGrowthBookFeaturesFetchedAt": 1_700_000_000_123.0,
            "oauthAccount": {"emailAddress": "acct-0@example.invalid"},
            "projects": {"pad": format!("{pad}x")}
        });
        fs::write(config_path(&homes[0]), serde_json::to_vec(&mutated).unwrap()).unwrap();
        let r3 = refresher.tick(now + 135.0).expect("watch_mark must detect flag loss");
        let guards = r3.get("guard").and_then(Value::as_array).expect("guard array");
        assert_eq!(guards.len(), 1, "must re-force the one mutated home: {guards:?}");
        assert_eq!(
            read_flags(&config_path(&homes[0])).0.unwrap().get("tengu_sepia_moth"),
            Some(&Value::Bool(true))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn compact_line(ts: &str, pre: bool, ms: i64) -> String {
        let row = serde_json::json!({
            "type": "system",
            "subtype": "compact_boundary",
            "timestamp": ts,
            "compactMetadata": {"trigger": "auto", "precomputed": pre, "durationMs": ms}
        });
        format!("{row}\n")
    }

    fn write_large_transcript(path: &Path, filler_mib: usize, rows: &[(&str, bool, i64)]) {
        let mut fh = fs::File::create(path).unwrap();
        let filler_val = serde_json::json!({"type": "assistant", "text": "a".repeat(4000)});
        let mut filler = serde_json::to_vec(&filler_val).unwrap();
        filler.push(b'\n');
        let lines_per_mib = (1 << 20) / filler.len();
        let total_filler = lines_per_mib * filler_mib;
        let step = if rows.is_empty() { total_filler + 1 } else { (total_filler / rows.len()).max(1) };
        let mut row_idx = 0usize;
        for i in 0..total_filler {
            if row_idx < rows.len() && i == row_idx * step {
                let (ts, pre, ms) = rows[row_idx];
                io::Write::write_all(&mut fh, compact_line(ts, pre, ms).as_bytes()).unwrap();
                row_idx += 1;
            }
            io::Write::write_all(&mut fh, &filler).unwrap();
        }
        while row_idx < rows.len() {
            let (ts, pre, ms) = rows[row_idx];
            io::Write::write_all(&mut fh, compact_line(ts, pre, ms).as_bytes()).unwrap();
            row_idx += 1;
        }
    }

    /// Gate 2 regression + `/proc/thread-self/io` A/B proof:
    /// Restarting a fresh `Outcomes` against a multi-MiB transcript with persisted
    /// `<global>/.state/precompute-outcomes.json` reads O(delta) (<8 KiB unchanged, <64 KiB small append),
    /// writes nothing on quiet ticks, and matches a cold `Outcomes` identically.
    #[test]
    fn outcomes_checkpoint_restart_reads_o_delta_and_matches_cold() {
        let dir = tmp_dir("outcomes-ckpt-delta");
        let ckpt = dir.join(".state").join(OUTCOMES_STATE);
        let path = dir.join("sess-multi-mib.jsonl");
        let initial_rows = [
            ("2027-01-15T08:00:00Z", true, 2400),
            ("2027-01-15T09:00:00Z", false, 68000),
            ("2027-01-15T10:00:00Z", true, 3100),
        ];
        write_large_transcript(&path, 6, &initial_rows);

        // Seed checkpoint on first process instance.
        let mut seeded = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        let seeded_rows = seeded.read(&path, DEFAULT_TAIL_BYTES);
        seeded.save_if_dirty();
        assert_eq!(seeded_rows.len(), 3);
        let ckpt_meta_1 = fs::metadata(&ckpt).expect("checkpoint file persisted");
        assert_eq!(ckpt_meta_1.permissions().mode() & 0o777, 0o600);
        assert!(ckpt_meta_1.len() < 4096, "checkpoint must stay tiny: {} B", ckpt_meta_1.len());

        // Cold baseline measurement (fresh Outcomes without checkpoint).
        let (c0, _) = thread_io();
        let mut cold = Outcomes::new(STATUS_WINDOW);
        let cold_rows = cold.read(&path, DEFAULT_TAIL_BYTES);
        let (c1, _) = thread_io();
        let cold_rchar = c1.saturating_sub(c0);
        assert_eq!(cold_rows, seeded_rows);
        assert!(cold_rchar >= 5_000_000, "cold scan must read multi-MiB transcript: {cold_rchar}");

        // Restart unchanged: fresh Outcomes loads checkpoint, verifies 64B tail hash, reads < 8 KiB, writes nothing.
        let (u0, _) = thread_io();
        let mut restarted = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        let unchanged_rows = restarted.read(&path, DEFAULT_TAIL_BYTES);
        restarted.save_if_dirty();
        let (u1, _) = thread_io();
        let unchanged_rchar = u1.saturating_sub(u0);
        assert_eq!(unchanged_rows, cold_rows, "restarted rows must match cold identically");
        assert_eq!(restarted.bytes_read, 0, "unchanged restart must scan 0 transcript bytes");
        assert!(
            unchanged_rchar < 8_192 && unchanged_rchar * 100 < cold_rchar,
            "unchanged restart must read < 8 KiB: unchanged_rchar={unchanged_rchar} cold_rchar={cold_rchar}"
        );
        let ckpt_meta_2 = fs::metadata(&ckpt).unwrap();
        assert_eq!(
            (ckpt_meta_2.ino(), ckpt_meta_2.mtime(), ckpt_meta_2.mtime_nsec()),
            (ckpt_meta_1.ino(), ckpt_meta_1.mtime(), ckpt_meta_1.mtime_nsec()),
            "quiet tick must not rewrite checkpoint"
        );

        // Restart after small append: reads only delta (< 64 KiB) and matches cold identically.
        let append_line = compact_line("2027-01-15T11:00:00Z", false, 72500);
        let mut fh = OpenOptions::new().append(true).open(&path).unwrap();
        io::Write::write_all(&mut fh, append_line.as_bytes()).unwrap();
        drop(fh);

        let (a0, _) = thread_io();
        let mut restarted_append = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        let append_rows = restarted_append.read(&path, DEFAULT_TAIL_BYTES);
        restarted_append.save_if_dirty();
        let (a1, _) = thread_io();
        let append_rchar = a1.saturating_sub(a0);

        let mut cold_after = Outcomes::new(STATUS_WINDOW);
        let cold_after_rows = cold_after.read(&path, DEFAULT_TAIL_BYTES);
        eprintln!(
            "AB_PRECOMPUTE_OUTCOMES: cold={cold_rchar} B restart_unchanged={unchanged_rchar} B restart_append={append_rchar} B"
        );
        assert_eq!(append_rows.len(), 4);
        assert_eq!(append_rows, cold_after_rows, "appended restart rows must match cold identically");
        assert_eq!(restarted_append.bytes_read, append_line.len() as u64);
        assert!(
            append_rchar < 65_536 && append_rchar * 50 < cold_rchar,
            "small append restart must read < 64 KiB: append_rchar={append_rchar} cold_rchar={cold_rchar}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Gate 2 fail-closed teeth: rotation (new inode), truncation (size < offset),
    /// in-place rewrite before offset (tail-hash mismatch), corrupt checkpoint, symlinked checkpoint,
    /// and vanished-path eviction.
    #[test]
    fn outcomes_checkpoint_fails_closed_on_rotation_truncation_rewrite_corrupt_and_symlink() {
        let dir = tmp_dir("outcomes-ckpt-failclosed");
        let ckpt = dir.join(".state").join(OUTCOMES_STATE);
        let path = dir.join("sess.jsonl");

        let seed_payload = format!(
            "{}{}",
            compact_line("2027-01-15T08:00:00Z", true, 11000),
            compact_line("2027-01-15T09:00:00Z", false, 22000),
        );
        fs::write(&path, &seed_payload).unwrap();

        let mut o = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        assert_eq!(o.read(&path, DEFAULT_TAIL_BYTES).len(), 2);
        o.save_if_dirty();

        // 1. Rotation (new inode via atomic rename) -> cold re-read.
        let rotated_tmp = dir.join("sess.rotated.tmp");
        let rotated_payload = compact_line("2027-01-15T10:00:00Z", true, 33000);
        fs::write(&rotated_tmp, &rotated_payload).unwrap();
        fs::rename(&rotated_tmp, &path).unwrap();
        let mut o_rot = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        let rot_rows = o_rot.read(&path, DEFAULT_TAIL_BYTES);
        o_rot.save_if_dirty();
        assert_eq!(rot_rows.len(), 1);
        assert_eq!(rot_rows[0].ms, Some(33000.0));
        assert!(o_rot.bytes_read > 0);

        // 2. Truncation (same inode, size < offset) -> cold re-read.
        let longer = format!(
            "{}{}{}",
            compact_line("2027-01-15T08:00:00Z", true, 11000),
            compact_line("2027-01-15T09:00:00Z", false, 22000),
            compact_line("2027-01-15T10:00:00Z", true, 44000),
        );
        fs::write(&path, &longer).unwrap();
        let mut o_seed2 = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        assert_eq!(o_seed2.read(&path, DEFAULT_TAIL_BYTES).len(), 3);
        o_seed2.save_if_dirty();

        let shorter = compact_line("2027-01-15T11:00:00Z", false, 55000);
        {
            let mut fh = OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
            io::Write::write_all(&mut fh, shorter.as_bytes()).unwrap();
        }
        let mut o_trunc = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        let trunc_rows = o_trunc.read(&path, DEFAULT_TAIL_BYTES);
        o_trunc.save_if_dirty();
        assert_eq!(trunc_rows.len(), 1);
        assert_eq!(trunc_rows[0].ms, Some(55000.0));
        assert!(o_trunc.bytes_read > 0);

        // 3. In-place rewrite inside [offset - 64..offset) (same dev, same ino, exact same size) -> tail-hash mismatch -> cold re-read.
        let before_rewrite = fs::read_to_string(&path).unwrap();
        let old_ts = "2027-01-15T11:00:00Z";
        let new_ts = "2027-01-15T12:34:56Z";
        let pos = before_rewrite.find(old_ts).expect("timestamp present in tail window") as u64;
        assert!(
            before_rewrite.len() as u64 - pos <= TAIL_WINDOW_BYTES,
            "rewritten timestamp must lie inside the 64-byte tail window"
        );
        {
            let fh = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            fh.write_all_at(new_ts.as_bytes(), pos).unwrap();
        }
        let expected_at = fleetd_infra::time::strict_ts_epoch(new_ts);
        let mut o_rw = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        let rw_rows = o_rw.read(&path, DEFAULT_TAIL_BYTES);
        o_rw.save_if_dirty();
        assert_eq!(rw_rows.len(), 1);
        assert_eq!(rw_rows[0].at, expected_at, "tail-hash mismatch must force full re-read");
        assert!(o_rw.bytes_read > 0);

        // 4. Corrupt checkpoint file -> fails closed into full cold seed and heals on save.
        fs::write(&ckpt, b"{corrupt json").unwrap();
        let mut o_corrupt = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        let corrupt_rows = o_corrupt.read(&path, DEFAULT_TAIL_BYTES);
        o_corrupt.save_if_dirty();
        assert_eq!(corrupt_rows.len(), 1);
        assert_eq!(corrupt_rows[0].at, expected_at);
        assert!(o_corrupt.bytes_read > 0);
        assert!(load_outcomes_checkpoint(&ckpt, STATUS_WINDOW).is_ok());

        // 5. Symlinked checkpoint file -> refused by read_no_follow (never trusts forged target).
        let forged_target = dir.join("forged-ckpt.json");
        let st = fs::metadata(&path).unwrap();
        let fh_real = fs::File::open(&path).unwrap();
        let real_hash = tail_hash_at(&fh_real, st.size()).unwrap();
        let forged_doc = serde_json::json!({
            "schema": OUTCOMES_CKPT_SCHEMA,
            "want": STATUS_WINDOW,
            "cursors": {
                path.to_string_lossy(): {
                    "dev": st.dev(),
                    "ino": st.ino(),
                    "offset": st.size(),
                    "tail_hash": format!("{real_hash:016x}"),
                    "rows": [{"at": 1_800_000_000.0, "auto": true, "precomputed": true, "ms": 12345.0}]
                }
            }
        });
        fs::write(&forged_target, serde_json::to_vec(&forged_doc).unwrap()).unwrap();
        fs::remove_file(&ckpt).unwrap();
        std::os::unix::fs::symlink(&forged_target, &ckpt).unwrap();
        let mut o_sym = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        let sym_rows = o_sym.read(&path, DEFAULT_TAIL_BYTES);
        assert_eq!(sym_rows.len(), 1);
        assert_eq!(sym_rows[0].ms, Some(55000.0), "symlinked checkpoint must be refused fail-closed");
        assert!(o_sym.bytes_read > 0);

        // 6. Vanished path eviction on save.
        o_sym.save_if_dirty();
        let vanished = dir.join("vanished.jsonl");
        fs::write(&vanished, compact_line("2027-01-15T12:00:00Z", true, 1500)).unwrap();
        let mut o_ev = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        assert_eq!(o_ev.read(&vanished, DEFAULT_TAIL_BYTES).len(), 1);
        o_ev.save_if_dirty();
        assert!(load_outcomes_checkpoint(&ckpt, STATUS_WINDOW).unwrap().contains_key(&vanished));
        fs::remove_file(&vanished).unwrap();
        assert!(o_ev.read(&vanished, DEFAULT_TAIL_BYTES).is_empty());
        o_ev.save_if_dirty();
        assert!(!load_outcomes_checkpoint(&ckpt, STATUS_WINDOW).unwrap().contains_key(&vanished));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outcomes_inode_aliasing_prunes_rotates_dedupes_checkpoint_and_forgets() {
        let dir = tmp_dir("outcomes-inode-qc");
        let shared = dir.join("shared/projects/proj");
        fs::create_dir_all(&shared).unwrap();
        let real_a = shared.join("a.jsonl");
        let real_b = shared.join("b.jsonl");
        let line1 = compact_line("2027-01-15T08:00:00Z", true, 1000);
        let line2 = compact_line("2027-01-15T09:00:00Z", false, 2000);
        fs::write(&real_a, format!("{line1}{line2}")).unwrap();
        fs::write(&real_b, &line1).unwrap();

        let p1 = dir.join("p1");
        let p2 = dir.join("p2");
        fs::create_dir_all(&p1).unwrap();
        fs::create_dir_all(&p2).unwrap();
        std::os::unix::fs::symlink(dir.join("shared/projects"), p1.join("projects")).unwrap();
        std::os::unix::fs::symlink(dir.join("shared/projects"), p2.join("projects")).unwrap();
        let alias1_a = p1.join("projects/proj/a.jsonl");
        let alias2_a = p2.join("projects/proj/a.jsonl");

        // 1. Alias adoption transfers `whole` flag and keeps `inode_owners` 1:1 with `cursors`.
        let mut o = Outcomes::new(STATUS_WINDOW);
        assert_eq!(o.read(&alias1_a, DEFAULT_TAIL_BYTES).len(), 2);
        assert_eq!(o.whole.get(&alias1_a), Some(&true));
        let bytes_before = o.bytes_read;
        assert_eq!(o.read(&alias2_a, DEFAULT_TAIL_BYTES).len(), 2);
        assert_eq!(o.bytes_read, bytes_before, "alias adoption at rest must read 0 bytes");
        assert_eq!(o.whole.get(&alias2_a), Some(&true), "alias adoption must preserve `whole`");
        assert_eq!(o.cursors.len(), 1);
        assert_eq!(o.inode_owners.len(), 1);

        // 2. `forget(&alias1_a)` invalidates cursor even while `alias2_a` owns the inode.
        o.forget(&alias1_a);
        assert!(o.cursors.is_empty());
        assert!(o.inode_owners.is_empty());
        let bytes_after_forget = o.bytes_read;
        assert_eq!(o.read(&alias1_a, DEFAULT_TAIL_BYTES).len(), 2);
        assert!(o.bytes_read > bytes_after_forget, "forget via non-owning alias must force cold read");

        // 3. `prune_and_bound` actually removes dead `inode_owners` entries when files disappear.
        let ephemeral = shared.join("ephemeral.jsonl");
        fs::write(&ephemeral, &line1).unwrap();
        assert_eq!(o.read(&ephemeral, DEFAULT_TAIL_BYTES).len(), 1);
        assert_eq!(o.inode_owners.len(), 2);
        fs::remove_file(&ephemeral).unwrap();
        o.prune_and_bound();
        assert_eq!(o.cursors.len(), 1);
        assert_eq!(o.inode_owners.len(), 1, "prune_and_bound must prune dead inode_owners");

        // 4. Rotation at `path_x` cleans stale `(old_dev, old_ino) -> path_x` so an alias to the
        //    old inode cannot steal `path_x`'s new cursor, and `path_x` adopts a sibling cursor
        //    if the new inode is already tracked.
        let path_x = dir.join("x.jsonl");
        let old_hardlink = dir.join("x-old-hardlink.jsonl");
        fs::write(&path_x, &line1).unwrap();
        fs::hard_link(&path_x, &old_hardlink).unwrap();
        let old_meta = fs::metadata(&path_x).unwrap();
        assert_eq!(o.read(&path_x, DEFAULT_TAIL_BYTES).len(), 1);
        // Replace `path_x` atomically with a new inode that already has a cursor via `real_b`.
        assert_eq!(o.read(&real_b, DEFAULT_TAIL_BYTES).len(), 1);
        let bytes_before_rot = o.bytes_read;
        fs::remove_file(&path_x).unwrap();
        fs::hard_link(&real_b, &path_x).unwrap();
        assert_eq!(o.read(&path_x, DEFAULT_TAIL_BYTES).len(), 1);
        assert_eq!(
            o.bytes_read, bytes_before_rot,
            "rotated path landing on an already-tracked inode must adopt sibling cursor"
        );
        assert!(
            !o.inode_owners.contains_key(&(old_meta.dev(), old_meta.ino())),
            "old inode ownership must not remain dangling on rotated path"
        );
        // Reading the old hardlink must NOT clobber `path_x`'s cursor for `real_b`.
        let new_meta = fs::metadata(&path_x).unwrap();
        assert_eq!(o.read(&old_hardlink, DEFAULT_TAIL_BYTES).len(), 1);
        assert_eq!(
            o.inode_owners.get(&(new_meta.dev(), new_meta.ino())),
            Some(&path_x),
            "reading old inode alias must not clobber rotated path's new cursor"
        );

        // 5. The farther legacy cursor is not necessarily the fresher history.
        //    Recover the rows from the transcript once, then reuse the same cursor under either alias.
        let ckpt = dir.join(".state").join(OUTCOMES_STATE);
        fs::create_dir_all(ckpt.parent().unwrap()).unwrap();
        let st_a = fs::metadata(&real_a).unwrap();
        let fh_a = fs::File::open(&real_a).unwrap();
        let off_low = line1.len() as u64;
        let off_high = st_a.size();
        let hash_low = tail_hash_at(&fh_a, off_low).unwrap();
        let hash_high = tail_hash_at(&fh_a, off_high).unwrap();
        let legacy_doc = serde_json::json!({
            "schema": OUTCOMES_CKPT_SCHEMA,
            "want": STATUS_WINDOW,
            "cursors": {
                alias1_a.to_string_lossy(): {
                    "dev": st_a.dev(),
                    "ino": st_a.ino(),
                    "offset": off_low,
                    "tail_hash": format!("{hash_low:016x}"),
                    "rows": [{"at": 1_800_000_000.0, "auto": true, "precomputed": true, "ms": 1000.0}]
                },
                alias2_a.to_string_lossy(): {
                    "dev": st_a.dev(),
                    "ino": st_a.ino(),
                    "offset": off_high,
                    "tail_hash": format!("{hash_high:016x}"),
                    "rows": [
                        {"at": 1_800_000_000.0, "auto": true, "precomputed": true, "ms": 9000.0},
                        {"at": 1_800_003_600.0, "auto": true, "precomputed": false, "ms": 2000.0}
                    ]
                }
            }
        });
        fs::write(&ckpt, serde_json::to_vec(&legacy_doc).unwrap()).unwrap();
        let expected = Outcomes::new(STATUS_WINDOW).read(&real_a, DEFAULT_TAIL_BYTES);
        assert_eq!(expected.len(), 2);
        let mut o_ckpt = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt.clone());
        assert_eq!(o_ckpt.read(&alias1_a, DEFAULT_TAIL_BYTES), expected);
        let bytes_after_recovery = o_ckpt.bytes_read;
        assert_eq!(o_ckpt.read(&alias2_a, DEFAULT_TAIL_BYTES), expected);
        assert_eq!(o_ckpt.bytes_read, bytes_after_recovery, "a second alias must not rescan");
        o_ckpt.save_if_dirty();
        let mut restarted = Outcomes::new(STATUS_WINDOW).with_checkpoint(ckpt);
        assert_eq!(restarted.read(&alias1_a, DEFAULT_TAIL_BYTES), expected);
        assert_eq!(restarted.bytes_read, 0, "the repaired checkpoint must stay warm on restart");

        let _ = fs::remove_dir_all(&dir);
    }

    /// Gate 2 cold-seed tooth: `line_end_file` probes 4 KiB first (not 1 MiB) and still falls back
    /// cleanly to 1 MiB chunks when an incomplete trailing line exceeds 4 KiB.
    #[test]
    fn outcomes_line_end_probes_4k_before_1m_and_handles_long_partial_tail() {
        let dir = tmp_dir("outcomes-line-end");
        let path = dir.join("big.jsonl");
        write_large_transcript(&path, 4, &[("2027-01-15T08:00:00Z", true, 2000)]);
        let fh = fs::File::open(&path).unwrap();
        let size = fh.metadata().unwrap().size();

        let (r0, _) = thread_io();
        let end = Outcomes::line_end_file(&fh, size, DEFAULT_TAIL_BYTES as u64);
        let (r1, _) = thread_io();
        let probe_rchar = r1.saturating_sub(r0);
        assert_eq!(end, size);
        assert!(
            probe_rchar <= 8_192,
            "line_end on normal newline-terminated file must probe 4 KiB, not 1 MiB: probe_rchar={probe_rchar}"
        );

        // Append a 10 KiB partial line with no trailing newline -> must fall back and return previous `size`.
        let mut w = OpenOptions::new().append(true).open(&path).unwrap();
        io::Write::write_all(&mut w, "x".repeat(10_000).as_bytes()).unwrap();
        drop(w);
        let new_size = fh.metadata().unwrap().size();
        assert_eq!(Outcomes::line_end_file(&fh, new_size, DEFAULT_TAIL_BYTES as u64), size);

        let _ = fs::remove_dir_all(&dir);
    }

    /// End-to-end production wiring tooth: restarting `PrecomputeRefresher` reuses
    /// `<global>/.state/precompute-outcomes.json` across restarts with O(delta) IO.
    #[test]
    fn precompute_refresher_restart_persists_and_reuses_outcomes_checkpoint() {
        let dir = tmp_dir("refresher-outcomes-restart");
        let global = dir.join("global");
        let user_home = dir.join("user");
        let proc_root = dir.join("proc");
        let seat_home = dir.join("seat-home");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&user_home).unwrap();
        fs::create_dir_all(proc_root.join("4242")).unwrap();
        fs::create_dir_all(seat_home.join("projects").join("p")).unwrap();

        let mut flags = Map::new();
        flags.insert("tengu_sepia_moth".into(), Value::Bool(true));
        write_claude_config(&seat_home, "seat@example.invalid", flags);

        let transcript = seat_home.join("projects").join("p").join("sess-1.jsonl");
        write_large_transcript(
            &transcript,
            4,
            &[
                ("2027-01-15T08:00:00Z", true, 2500),
                ("2027-01-15T09:00:00Z", true, 3500),
            ],
        );

        // Fake /proc/4242/stat (starttime at field index 19 after ')') and /proc/4242/environ.
        fs::write(
            proc_root.join("4242/stat"),
            "4242 (claude) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 0 20 0 1 12345 0 0\n",
        )
        .unwrap();
        assert_eq!(proc_starttime(4242, &proc_root), Some(12345));
        fs::write(
            proc_root.join("4242/environ"),
            format!(
                "CLAUDE_CONFIG_DIR={}\0DISABLE_TELEMETRY=1\0CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF=1\0",
                seat_home.display()
            ),
        )
        .unwrap();

        let make_refresher = || {
            let setting: SettingsFn = Arc::new(|k: &str| match k {
                "precompute.force_all_homes" => Some(Value::Bool(false)),
                "precompute.seats" => Some(Value::Array(vec![Value::String("all".into())])),
                _ => None,
            });
            let seat_names: SeatNamesFn = Arc::new(|| vec!["seat-a".into()]);
            let seat_record: SeatRecordFn = Arc::new(|s: &str| {
                if s != "seat-a" {
                    return None;
                }
                let mut m = Map::new();
                m.insert("harness".into(), Value::String("claude-native".into()));
                m.insert("session".into(), Value::String("sess-1".into()));
                m.insert("session_pid".into(), Value::from(4242));
                m.insert("session_pid_identity".into(), Value::String("proc:12345".into()));
                Some(m)
            });
            PrecomputeRefresher::with_overrides(
                global.clone(),
                user_home.clone(),
                proc_root.clone(),
                setting,
                seat_names,
                seat_record,
                Arc::new(|_, _| true),
                Arc::new(|_, _, _, _| Ok(0)),
            )
        };

        let now = 1_800_000_000.0;
        let first = make_refresher();
        let (c0, _) = thread_io();
        let ans1 = first.serve(&["status".into(), "--json".into()], Some(now));
        let (c1, _) = thread_io();
        let cold_rchar = c1.saturating_sub(c0);
        assert_eq!(ans1.rc, 0);
        assert!(cold_rchar >= 3_500_000, "cold status must scan 4 MiB transcript: {cold_rchar}");
        assert!(
            global.join(".state").join(OUTCOMES_STATE).is_file(),
            "PrecomputeRefresher must persist <global>/.state/{OUTCOMES_STATE}"
        );

        let (w0, _) = thread_io();
        let restarted = make_refresher();
        let ans2 = restarted.serve(&["status".into(), "--json".into()], Some(now + 15.0));
        let (w1, _) = thread_io();
        let warm_rchar = w1.saturating_sub(w0);
        assert_eq!(ans2.rc, 0);
        assert_eq!(ans2.lines, ans1.lines, "restarted status JSON must match cold identically");
        assert!(
            warm_rchar < 65_536 && warm_rchar * 50 < cold_rchar,
            "restarted PrecomputeRefresher must reuse persisted cursors: warm_rchar={warm_rchar} cold_rchar={cold_rchar}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn auto_compactions_does_not_block_on_fifo() {
        let dir = std::env::temp_dir().join(format!("g5-precompute-fifo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("pipe.jsonl");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed");
        let fifo_bg = fifo.clone();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let got = auto_compactions(&fifo_bg, 5, None, 4096, None);
            let _ = tx.send(got);
        });
        let timed_out = match rx.recv_timeout(Duration::from_millis(300)) {
            Ok((rows, ok)) => {
                assert!(rows.is_empty() && !ok, "FIFO must read as empty/unread");
                false
            }
            Err(_) => {
                let _unblock = fs::OpenOptions::new().write(true).open(&fifo);
                true
            }
        };
        let _ = handle.join();
        let _ = fs::remove_dir_all(&dir);
        assert!(!timed_out, "auto_compactions blocked on FIFO instead of failing nonblocking");
    }
}

/// A unique temp dir for a detector tooth, at module scope so both `tests` and `detector_tests` reach it (the one inside
/// `mod tests` is not visible to a sibling module).
#[cfg(test)]
fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "fleetd-precompute-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// A seat home's `.claude.json` with `flags` as its cached growth-book features, at module scope so both `tests` and
/// `detector_tests` reach it.
#[cfg(test)]
fn write_claude_config(home: &Path, email: &str, flags: JsonMap) {
    fs::create_dir_all(home).unwrap();
    let mut acct = Map::new();
    acct.insert("emailAddress".into(), Value::String(email.into()));
    let mut doc = Map::new();
    doc.insert("oauthAccount".into(), Value::Object(acct));
    doc.insert("userID".into(), Value::String("u1".into()));
    doc.insert(FEATURES.into(), Value::Object(flags));
    doc.insert(FEATURES_AT.into(), Value::from(1_700_000_000_000_i64));
    fs::write(
        config_path(home),
        format_json_pretty(&Value::Object(doc), 2, false),
    )
    .unwrap();
}

#[cfg(test)]
mod detector_tests {
    use super::*;

    const BTIME: i64 = 1_799_000_000;
    const TCK: f64 = 100.0;

    /// A stamp as Claude Code writes one, milliseconds and all: with whole seconds here the suite passed while every
    /// real compaction's time read as none.
    fn iso(t: i64) -> String {
        let d = UNIX_EPOCH + Duration::from_secs(t as u64);
        let secs = d.duration_since(UNIX_EPOCH).unwrap().as_secs();
        let (days, rem) = (secs / 86_400, secs % 86_400);
        let (y, mo, da) = fleetd_infra::time::civil_from_days(days as i64);
        format!(
            "{y:04}-{mo:02}-{da:02}T{:02}:{:02}:{:02}.400Z",
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        )
    }

    /// The fake /proc, one seat home and one transcript per `seat`; returns the detector and the maps the closures read.
    /// The maps are `Arc<Mutex<_>>` (not `RefCell`) because the seam closures must be `Send + Sync` (`SettingsFn` and its
    /// kin), and `Arc` gives the closures a shareable handle to the same map the fixture writes through.
    struct Fixture {
        det: Detector,
        settings: Arc<Mutex<BTreeMap<String, Value>>>,
        names: Arc<Mutex<BTreeMap<String, Value>>>,
        records: Arc<Mutex<BTreeMap<String, Value>>>,
        root: PathBuf,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            let root = tmp_dir(&format!("latch-det-{tag}"));
            let proc = root.join("proc");
            fs::create_dir_all(&proc).unwrap();
            fs::write(proc.join("stat"), format!("cpu 1 2 3\nbtime {BTIME}\nprocesses 9\n")).unwrap();
            // The maps the closures read; the fixture holds the same Arcs so a test can override a setting.
            let settings_map = Arc::new(Mutex::new(BTreeMap::from([
                ("bones.latch.outcome_window".to_string(), Value::from(6)),
                ("bones.latch.outcome_proxy_window".to_string(), Value::from(12)),
                ("bones.latch.tail_bytes".to_string(), Value::from(1 << 20)),
                ("precompute.force_flags".to_string(), Value::Array(vec![Value::String("tengu_sepia_moth".into())])),
            ])));
            let names_map = Arc::new(Mutex::new(BTreeMap::<String, Value>::new()));
            let records_map = Arc::new(Mutex::new(BTreeMap::<String, Value>::new()));
            let setting: SettingsFn = {
                let slot = settings_map.clone();
                Arc::new(move |key: &str| slot.lock().unwrap().get(key).cloned())
            };
            let seat_names: SeatNamesFn = {
                let slot = names_map.clone();
                Arc::new(move || slot.lock().unwrap().keys().cloned().collect())
            };
            let seat_record: SeatRecordFn = {
                let slot = records_map.clone();
                Arc::new(move |seat: &str| {
                    let rec = slot.lock().unwrap().get(seat).cloned()?;
                    match rec {
                        Value::Object(m) => Some(m),
                        _ => None,
                    }
                })
            };
            Fixture {
                det: Detector::new(setting, seat_names, seat_record, proc),
                settings: settings_map,
                names: names_map,
                records: records_map,
                root,
            }
        }

        fn set(&self, key: &str, value: Value) {
            self.settings.lock().unwrap().insert(key.to_string(), value);
        }

        #[allow(clippy::too_many_arguments)]
        fn seat(
            &self,
            seat: &str,
            pid: i64,
            started: i64,
            env: &[(&str, &str)],
            harness: &str,
            flags: bool,
            rows: &[(String, bool, bool)],
        ) {
            let ticks = ((started - BTIME) as f64 * TCK) as i64;
            let proc = self.root.join("proc").join(pid.to_string());
            fs::create_dir_all(&proc).unwrap();
            // stat: after the comm's ')' the parser reads fields.get(19) as starttime; pid + comm + 3 fields + 17 filler
            // put ticks at index 19 (verified against proc_starttime's field indexing).
            let mut fields = vec![pid.to_string(), "(claude)".into(), "S".into(), "1".into()];
            fields.extend(std::iter::repeat_n("0", 17).map(String::from));
            fields.push(ticks.to_string());
            fs::write(self.root.join("proc").join(pid.to_string()).join("stat"), format!("{} {}\n", fields.join(" "), "")).unwrap();
            let home = self.root.join(format!("home-{seat}"));
            let mut environ = env.to_vec();
            environ.push(("CLAUDE_CONFIG_DIR", home.to_str().unwrap()));
            if !env.iter().any(|(k, _)| *k == "CLAUDE_CODE_AUTO_COMPACT_WINDOW") {
                environ.push(("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "400000")); // its arm point: 323,000 tokens
            }
            // /proc environ: NUL-separated `K=V` pairs, a trailing NUL.
            let mut blob: Vec<u8> = Vec::new();
            for (k, v) in &environ {
                blob.extend_from_slice(format!("{k}={v}").as_bytes());
                blob.push(0);
            }
            fs::write(proc.join("environ"), &blob).unwrap();
            let mut flags_map = JsonMap::new();
            flags_map.insert("tengu_sepia_moth".into(), Value::Bool(flags));
            write_claude_config(&home, "never-read@example.invalid", flags_map);
            let mut lines = vec![serde_json::json!({"type": "user", "timestamp": iso(started)}).to_string()];
            for (at, auto, pre) in rows {
                lines.push(
                    serde_json::json!({"type": "system", "subtype": "compact_boundary", "timestamp": at,
                        "compactMetadata": {"trigger": if *auto { "auto" } else { "manual" }, "preTokens": FULL, "precomputed": *pre}})
                        .to_string(),
                );
                lines.push(serde_json::json!({"type": "assistant", "timestamp": "x", "message": "x".repeat(200)}).to_string());
            }
            let project = home.join("projects").join("-x");
            fs::create_dir_all(&project).unwrap();
            fs::write(project.join(format!("sess-{seat}.jsonl")), format!("{}\n", lines.join("\n"))).unwrap();
            let mut rec = Map::new();
            rec.insert("session".into(), Value::String(format!("sess-{seat}")));
            rec.insert("session_pid".into(), Value::from(pid));
            rec.insert("session_pid_identity".into(), Value::String(format!("proc:{ticks}")));
            rec.insert("harness".into(), Value::String(harness.into()));
            rec.insert("config_home".into(), Value::String(home.to_string_lossy().into_owned()));
            self.records.lock().unwrap().insert(seat.to_string(), Value::Object(rec));
            self.names.lock().unwrap().insert(seat.to_string(), Value::Null);
        }

        fn misses(n: usize) -> Vec<(String, bool, bool)> {
            Self::misses_from(n, BTIME + 2000)
        }

        fn misses_from(n: usize, start: i64) -> Vec<(String, bool, bool)> {
            (0..n).map(|i| (iso(start + 60 * i as i64), true, false)).collect()
        }

        fn latched(&self) -> (BTreeMap<String, u32>, BTreeMap<String, String>) {
            self.det.detect()
        }

        /// The register as it stands now, read past whatever the detector was built over.
        fn fresh_record(&self) -> SeatRecordFn {
            let records = Arc::clone(&self.records);
            Arc::new(move |s: &str| records.lock().unwrap().get(s).and_then(Value::as_object).cloned())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// The size a session compacts at when it fills its window, past the arm point of every fixture here.
    const FULL: i64 = 612_000;

    const PAIR: &[(&str, &str)] = &[
        ("DISABLE_TELEMETRY", "1"),
        ("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF", "1"),
    ];

    #[test]
    fn one_precomputed_row_or_fewer_than_the_window_or_a_manual_row_is_not_latched() {
        let f = Fixture::new("latch-not");
        let mut one_pre = Fixture::misses_from(3, BTIME + 2000);
        one_pre.push((iso(BTIME + 2500), true, true));
        one_pre.extend(Fixture::misses_from(3, BTIME + 3000));
        f.seat("a", 601, BTIME + 1000, PAIR, "claude-native", true, &one_pre);
        let mut manual = Fixture::misses_from(5, BTIME + 2000);
        manual.push((iso(BTIME + 2900), false, false));
        f.seat("b", 602, BTIME + 1000, PAIR, "claude-native", true, &manual);
        let mut early = Fixture::misses_from(4, BTIME + 2000);
        early.extend(Fixture::misses_from(3, BTIME + 6000));
        f.seat("c", 603, BTIME + 5000, PAIR, "claude-native", true, &early);
        let (latched, why) = f.latched();
        assert!(latched.is_empty(), "none of these latches: {latched:?}");
        assert!(why.get("a").map(String::as_str).unwrap_or_default().starts_with("1 of its last 6 auto compaction(s) precomputed"), "{:?}", why.get("a"));
        assert!(why.get("b").map(String::as_str).unwrap_or_default().starts_with("0 of its last 5 auto compaction(s) precomputed"), "{:?}", why.get("b"));
        assert!(why.get("c").map(String::as_str).unwrap_or_default().starts_with("0 of its last 3 auto compaction(s) precomputed"), "{:?}", why.get("c"));
    }

    /// TOOTH: Claude Code compacts a session that sat quiet for 54 minutes, at whatever size it has. Six of those read
    /// LATCHED, and the remedy restarted a project's lead twice for what no restart changes. A compaction convicts only
    /// when it is known to have begun at or past the arm point.
    #[test]
    fn a_quiet_session_compacted_under_its_arm_point_never_convicts() {
        let f = Fixture::new("latch-quiet");
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(6));
        assert_eq!(f.latched().0.get("s"), Some(&501), "six at full size do");
        let transcript = f.root.join("home-s/projects/-x/sess-s.jsonl");
        let full = fs::read_to_string(&transcript).unwrap();
        let size = format!("\"preTokens\":{FULL}");
        assert_eq!(full.matches(&size).count(), 6);
        for (written, what) in [("\"preTokens\":233700", "under the arm point"), ("\"x\":1", "no size written")] {
            fs::write(&transcript, full.replacen(&size, written, 5)).unwrap();
            let why = f.det.confirm("s", 501, f.fresh_record()).expect_err(what);
            assert_eq!(why, "0 of its last 1 auto compaction(s) precomputed, and 5 more not known to have reached its arm point", "{what}");
            assert!(f.latched().0.is_empty(), "{what}");
        }
        let unread: Vec<(&str, &str)> = PAIR.iter().copied().chain([("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "")]).collect();
        f.seat("t", 502, BTIME + 1000, &unread, "claude-native", true, &Fixture::misses(6));
        assert!(f.latched().1["t"].starts_with("its arm point does not read"), "{:?}", f.latched());
    }

    /// Claude Code's own stamp reads, to the millisecond: the slow-compaction page and the LATCHED read both go blind without it.
    #[test]
    fn a_compactions_millisecond_stamp_reads() {
        let row = boundary_row(br#"{"type":"system","subtype":"compact_boundary","timestamp":"2027-01-15T08:00:00.400Z","compactMetadata":{"trigger":"auto"}}"#);
        assert_eq!(row.unwrap().at, Some(1_800_000_000.4));
    }

    /// TOOTH: the latch remedy restarted a seat, and one minute later its NEW process read LATCHED on the six
    /// compactions its old process had made in the same conversation, so /exit was typed into it again.
    #[test]
    fn a_relaunched_process_is_not_latched_by_the_compactions_its_old_process_made() {
        let f = Fixture::new("latch-relaunched");
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(6));
        assert_eq!(f.latched().0.get("s"), Some(&501), "the old process made all six");
        f.seat("s", 502, BTIME + 9000, PAIR, "claude-native", true, &Fixture::misses(6));
        let (latched, why) = f.latched();
        assert!(latched.is_empty(), "the new process made none of them: {latched:?}");
        assert_eq!(why.get("s").map(String::as_str), Some("0 of its last 0 auto compaction(s) precomputed"));
    }

    #[test]
    fn a_failed_home_read_is_retried_even_if_the_stamp_did_not_change() {
        let f = Fixture::new("guard-retry");
        let path = f.root.join("settings.json");
        fs::write(&path, serde_json::json!({}).to_string()).unwrap();
        let mut cache = HashMap::new();
        assert_eq!(stamped(&mut cache, &path, |_| None), None);
        assert_eq!(stamped(&mut cache, &path, |_| Some(42)), Some(42));
        assert_eq!(stamped(&mut cache, &path, |_| panic!("already read")), Some(42));
    }

    #[test]
    fn guard_tick_reads_only_changed_home_settings() {
        let f = Fixture::new("guard-settings");
        f.set("precompute.seats", serde_json::json!(["all"]));
        let settings = |pct: &str| serde_json::json!({
            "env": {"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE": pct}, "pad": "e".repeat(80_000)
        }).to_string();
        for i in 0..4 {
            f.seat(&format!("s{i}"), 501 + i, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(5));
            fs::write(f.root.join(format!("home-s{i}/settings.json")), settings("80")).unwrap();
        }
        let r = PrecomputeRefresher::with_overrides(
            f.root.clone(), f.root.join("user"), f.det.proc_root.clone(), Arc::clone(&f.det.setting),
            Arc::clone(&f.det.seat_names), f.fresh_record(), Arc::new(|_, _| true),
            Arc::new(|_, _, _, _| panic!("guard must not fetch")),
        );
        let now = (BTIME + 3000) as f64;
        fs::create_dir_all(f.root.join(".state")).unwrap();
        fs::write(r.state_path(), serde_json::json!({"last_run": {"at": now}}).to_string()).unwrap();
        let bytes = || fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let guard = |step: i32, slow: Value| {
            let before = bytes();
            let report = r.tick(now + f64::from(step) * 600.0).expect("guard due");
            let read = bytes() - before;
            assert_eq!(report["fetched"], false);
            assert_eq!(report["seats"].as_array().unwrap().len(), 4);
            assert_eq!(report["slow"], slow);
            read
        };
        let cold = guard(0, serde_json::json!([]));
        let warm = guard(1, serde_json::json!([]));
        // Same-size replacement restores a head start for just s0. Its miss must page immediately.
        let path = f.root.join("home-s0/settings.json");
        fs::write(path.with_extension("tmp"), settings("95")).unwrap();
        fs::rename(path.with_extension("tmp"), &path).unwrap();
        let changed = guard(2, serde_json::json!(["s0"]));
        eprintln!("guard rchar: cold={cold} warm={warm} changed={changed}");
        assert!(cold >= 320_000 && warm < 64_000 && (80_000..144_000).contains(&changed));
    }

    /// TOOTH: a poll over seats where nothing changed read every home's whole `.claude.json` and `settings.json` again,
    /// 4 MB a minute on the hub. A home whose flags change is still seen at the next poll.
    #[test]
    fn a_poll_over_unchanged_homes_reads_none_of_their_files_again() {
        let f = Fixture::new("latch-steady");
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(5));
        let home = f.root.join("home-s");
        let mut doc = read_json_object_bounded(&config_path(&home), MAX_CONFIG_BYTES).unwrap();
        doc.insert("projects".into(), Value::String("p".repeat(300_000)));
        fs::write(config_path(&home), format_json_compact(&Value::Object(doc))).unwrap();
        fs::write(home.join("settings.json"), format_json_compact(&serde_json::json!({"env": {"PAD": "e".repeat(80_000)}}))).unwrap();
        let first = f.latched();
        let (r0, _) = super::tests::thread_io();
        let second = f.latched();
        let (r1, _) = super::tests::thread_io();
        assert_eq!(first, second);
        assert!(first.1["s"].starts_with("0 of its last 5"), "{first:?}");
        assert!(r1 - r0 < 16_384, "an unchanged poll read {} bytes", r1 - r0);
        write_claude_config(&home, "never-read@example.invalid", JsonMap::from_iter([("tengu_sepia_moth".to_string(), Value::Bool(false))]));
        assert!(f.latched().1["s"].contains("flag cache does not hold"), "a rewritten home is read at the next poll");
    }

    #[test]
    fn a_miss_corrected_earlier_in_the_file_is_seen_by_the_look_before_the_act() {
        use std::io::Write;
        let f = Fixture::new("latch-corrected");
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(5));
        let transcript = f.root.join("home-s/projects/-x/sess-s.jsonl");
        let grow = |text: String| fs::OpenOptions::new().append(true).open(&transcript).unwrap().write_all(text.as_bytes()).unwrap();
        grow(format!("{}\n", serde_json::json!({"type": "assistant", "message": "x".repeat(4000)})).repeat(40));
        let (names, records, settings) = (Arc::clone(&f.names), Arc::clone(&f.records), Arc::clone(&f.settings));
        let start = || {
            let (names, records, settings) = (Arc::clone(&names), Arc::clone(&records), Arc::clone(&settings));
            Detector::new(
                Arc::new(move |k: &str| settings.lock().unwrap().get(k).cloned()),
                Arc::new(move || names.lock().unwrap().keys().cloned().collect()),
                Arc::new(move |s: &str| records.lock().unwrap().get(s).and_then(Value::as_object).cloned()),
                f.root.join("proc"),
            )
            .with_checkpoints(f.root.join("state"))
        };
        assert!(start().detect().1["s"].starts_with("0 of its last 5"));
        let text = fs::read_to_string(&transcript).unwrap();
        let (miss, hit) = ("\"precomputed\":false", "\"precomputed\":true ");
        let at = text.find(miss).expect("a miss written as Claude Code writes one");
        std::os::unix::fs::FileExt::write_all_at(&fs::OpenOptions::new().write(true).open(&transcript).unwrap(), hit.as_bytes(), at as u64).unwrap();
        grow(format!("{}\n", serde_json::json!({"type": "system", "subtype": "compact_boundary", "timestamp": iso(BTIME + 4000),
            "compactMetadata": {"trigger": "auto", "preTokens": FULL, "precomputed": false}})));
        let det = start();
        assert_eq!(det.detect().0.get("s"), Some(&501), "the held rows alone convict it");
        let why = det.confirm("s", 501, f.fresh_record()).expect_err("the transcript does not");
        assert!(why.starts_with("1 of its last 6"), "{why}");
        assert!(det.detect().0.is_empty(), "and the next poll reads what the look read");
        assert!(start().detect().0.is_empty(), "so does the next start");
    }

    #[test]
    fn the_look_before_the_act_agrees_only_for_this_very_process() {
        let f = Fixture::new("latch-confirm");
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(6));
        assert_eq!(f.latched().0.get("s"), Some(&501));
        assert_eq!(f.det.confirm("s", 501, f.fresh_record()), Ok(()));
        assert!(f.det.confirm("s", 777, f.fresh_record()).unwrap_err().contains("pid 501"));
        assert!(f.det.confirm("nobody", 501, f.fresh_record()).is_err());
        f.set("bones.latch.outcome_window", Value::from(0));
        assert!(f.det.confirm("s", 501, f.fresh_record()).unwrap_err().contains("the outcome check is off"), "a check switched off since the poll acts on nothing");
    }

    #[test]
    fn the_look_before_the_act_reads_the_session_the_seat_has_now() {
        let f = Fixture::new("latch-session");
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(6));
        assert_eq!(f.latched().0.get("s"), Some(&501));
        let hits: Vec<String> = Fixture::misses(6).iter().map(|(at, ..)| serde_json::json!({"type": "system", "subtype": "compact_boundary",
            "timestamp": at, "compactMetadata": {"trigger": "auto", "precomputed": true}}).to_string()).collect();
        fs::write(f.root.join("home-s/projects/-x/sess-next.jsonl"), format!("{}\n", hits.join("\n"))).unwrap();
        let mut now = f.fresh_record()("s").unwrap();
        now.insert("session".into(), Value::String("sess-next".into()));
        let why = f.det.confirm("s", 501, Arc::new(move |_: &str| Some(now.clone()))).expect_err("its present session precomputes");
        assert!(why.starts_with("6 of its last 6"), "{why}");
    }

    #[test]
    fn a_changed_outcome_window_is_read_under_an_unchanged_transcript() {
        let f = Fixture::new("latch-window");
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(6));
        assert_eq!(f.latched().0.get("s"), Some(&501));
        f.set("bones.latch.outcome_window", Value::from(12));
        assert!(f.latched().0.is_empty(), "six misses do not fill a window of twelve");
        f.set("bones.latch.outcome_window", Value::from(6));
        assert_eq!(f.latched().0.get("s"), Some(&501));
    }

    /// TOOTH: the detector kept its cursors in memory only, so every start of the front read the last
    /// `bones.latch.tail_bytes` of every watched transcript again (365 MB). The verdict is the same after a restart.
    #[test]
    fn a_restarted_detector_reads_only_what_each_transcript_gained() {
        let f = Fixture::new("latch-restart");
        f.set("bones.latch.tail_bytes", Value::from(8 << 20));
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(5));
        let transcript = f.root.join("home-s/projects/-x/sess-s.jsonl");
        let grow = |text: String| {
            use std::io::Write;
            fs::OpenOptions::new().append(true).open(&transcript).unwrap().write_all(text.as_bytes()).unwrap();
        };
        grow(format!("{}\n", serde_json::json!({"type": "assistant", "message": "x".repeat(4000)})).repeat(1000));
        let start = || {
            let names = Arc::clone(&f.names);
            let records = Arc::clone(&f.records);
            let settings = Arc::clone(&f.settings);
            Detector::new(
                Arc::new(move |k: &str| settings.lock().unwrap().get(k).cloned()),
                Arc::new(move || names.lock().unwrap().keys().cloned().collect()),
                Arc::new(move |s: &str| records.lock().unwrap().get(s).and_then(Value::as_object).cloned()),
                f.root.join("proc"),
            )
            .with_checkpoints(f.root.join("state"))
        };
        let read = |det: &Detector| {
            let (a, _) = super::tests::thread_io();
            let said = det.detect();
            (super::tests::thread_io().0 - a, said)
        };
        let (cold, said) = read(&start());
        assert!(cold > 4_000_000, "the first start reads the transcript: {cold}");
        assert!(said.1["s"].starts_with("0 of its last 5"), "{said:?}");
        grow(format!("{}\n", serde_json::json!({"type": "system", "subtype": "compact_boundary", "timestamp": iso(BTIME + 4000),
            "compactMetadata": {"trigger": "auto", "preTokens": FULL, "precomputed": false}})));
        let (warm, said) = read(&start());
        assert_eq!(said.0.get("s"), Some(&501), "the sixth miss latches it, the first five read from the checkpoint: {said:?}");
        assert!(warm < 65_536, "a restart read {warm} bytes, the first start {cold}");
    }

    #[test]
    fn a_packed_transcript_is_judged_as_its_plain_file_was() {
        use fleetd_infra::transcript::stored_frame;
        let f = Fixture::new("latch-packed");
        f.seat("s", 501, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(6));
        let plain = f.root.join("home-s/projects/-x/sess-s.jsonl");
        let packed = plain.with_extension("jsonl.zst");
        fs::write(&packed, stored_frame(&fs::read(&plain).unwrap())).unwrap();
        fs::remove_file(&plain).unwrap();
        for look in ["first", "held"] {
            let (latched, why) = f.latched();
            assert_eq!(latched.get("s"), Some(&501), "{look}: {why:?}");
        }
        assert_eq!(f.det.confirm("s", 501, f.fresh_record()), Ok(()));
        // The session goes on: its new rows stand alone in a new plain file, and the older ones count with them once.
        let boundary = |at: i64, hit: bool| format!("{}\n", serde_json::json!({"type": "system", "subtype": "compact_boundary",
            "timestamp": iso(BTIME + at), "compactMetadata": {"trigger": "auto", "preTokens": FULL, "precomputed": hit}}));
        fs::write(&plain, boundary(4000, true)).unwrap();
        assert!(f.latched().1["s"].starts_with("1 of its last 6 auto"), "{:?}", f.latched());
        fs::write(&plain, boundary(4000, true) + &boundary(4100, true)).unwrap();
        assert!(f.latched().1["s"].starts_with("2 of its last 6 auto"), "{:?}", f.latched());
    }

    /// A compaction whose time does not read is nobody's, and a process whose start does not read owns none: neither may
    /// convict, because the verdict ends a live process.
    #[test]
    fn a_compaction_or_a_process_with_no_readable_time_never_convicts() {
        let f = Fixture::new("latch-undated");
        let undated: Vec<_> = (0..6).map(|_| ("yesterday".to_string(), true, false)).collect();
        f.seat("undated", 651, BTIME + 1000, PAIR, "claude-native", true, &undated);
        let (latched, why) = f.latched();
        assert!(latched.is_empty(), "{latched:?}");
        assert!(why["undated"].contains("6 more with no readable time"), "{why:?}");
        f.seat("s", 652, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(6));
        fs::write(f.root.join("proc").join("stat"), "cpu 1 2 3\n").unwrap();
        let (latched, why) = f.latched();
        assert!(latched.is_empty(), "{latched:?}");
        assert!(why["s"].contains("its process's start does not read"), "{why:?}");
    }

    #[test]
    fn an_unforced_home_says_its_flag_cache_does_not_hold_the_flags() {
        let f = Fixture::new("latch-unforced");
        f.seat("unforced", 611, BTIME + 1000, PAIR, "claude-native", false, &Fixture::misses(6));
        let (latched, why) = f.latched();
        assert!(latched.is_empty());
        assert!(why.get("unforced").map(String::as_str).unwrap_or_default().contains("does not hold tengu_sepia_moth"), "{:?}", why.get("unforced"));
    }

    #[test]
    fn a_seat_without_the_pair_or_a_config_dir_is_not_this_checks_seat() {
        let f = Fixture::new("latch-natural");
        // No pair: a natural seat, (None, None) — never a why.
        f.seat("natural", 621, BTIME + 1000, &[("DISABLE_TELEMETRY", "0")], "claude-native", true, &Fixture::misses(6));
        let (latched, why) = f.latched();
        assert!(latched.is_empty() && why.is_empty(), "a natural seat reads nothing: {latched:?} {why:?}");
    }

    #[test]
    fn the_window_off_judges_nothing_and_an_unchanged_transcript_is_not_reread() {
        let f = Fixture::new("latch-off");
        f.seat("s", 631, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(6));
        assert_eq!(f.latched().0.get("s"), Some(&631));
        // The held verdict comes back without re-reading: appending nothing, the mark is unchanged.
        let (latched, _) = f.latched();
        assert_eq!(latched.get("s"), Some(&631));
        f.set("bones.latch.outcome_window", Value::from(0));
        let (latched, why) = f.latched();
        assert!(latched.is_empty());
        assert_eq!(why.get("s").map(String::as_str), Some("the outcome check is off"), "{:?}", why.get("s"));
    }

    #[test]
    fn a_proxy_seat_reads_its_proxy_window_and_a_head_start_seat_reads_its_cause() {
        let f = Fixture::new("latch-proxy");
        f.seat("proxy", 641, BTIME + 1000, PAIR, "claude-proxy", true, &Fixture::misses(12));
        f.seat("fable", 642, BTIME + 1000,
                &[("DISABLE_TELEMETRY", "1"), ("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF", "1"),
                  ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "700000"), ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", "90")],
                "claude-native", true, &Fixture::misses(6));
        let (latched, why) = f.latched();
        assert_eq!(latched.get("proxy"), Some(&641), "12 misses under the proxy window: {why:?}");
        assert_eq!(latched.get("fable"), Some(&642), "a seat with a head start still latches: {why:?}");
    }

    #[test]
    fn detector_caches_proc_environ_by_pid_and_starttime() {
        let f = Fixture::new("latch-env-cache");
        let pad_val = "v".repeat(12_000);
        let padded_env = [
            ("DISABLE_TELEMETRY", "1"),
            ("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF", "1"),
            ("BIG_ENV_PADDING", pad_val.as_str()),
        ];
        for i in 0..12 {
            f.seat(&format!("s{i}"), 700 + i, BTIME + 1000, &padded_env, "claude-native", true, &Fixture::misses(5));
        }
        // Cold pass warms environ, home flags, and transcript cursors.
        let cold = f.latched();
        assert_eq!(cold.1.len(), 12, "{cold:?}");

        // Steady pass: nothing changed -> must NOT re-read 12 * 12 KiB (~144 KiB) of /proc/<pid>/environ.
        let (r0, _) = super::tests::thread_io();
        let warm = f.latched();
        let (r1, _) = super::tests::thread_io();
        let steady_read = r1.saturating_sub(r0);
        assert_eq!(cold, warm);
        assert!(
            steady_read < 32_768,
            "steady latch poll over 12 live seats with 12 KiB environ read {steady_read} B (expected < 32 KiB)"
        );

        // PID reuse with a new starttime ticks and different environ (missing PAIR) must NOT reuse stale cached env.
        f.seat("s0", 700, BTIME + 5000, &[("DISABLE_TELEMETRY", "0")], "claude-native", true, &Fixture::misses(6));
        let reused = f.latched();
        assert!(
            !reused.0.contains_key("s0") && !reused.1.contains_key("s0"),
            "s0 restarted at same pid with new starttime and without PAIR must be treated as natural: {reused:?}"
        );
    }

    #[test]
    fn shared_homes_avoids_duplicate_claude_config_read_between_refresher_and_detector() {
        let f = Fixture::new("latch-shared-homes");
        f.seat("s", 801, BTIME + 1000, PAIR, "claude-native", true, &Fixture::misses(5));
        let home = f.root.join("home-s");
        let shared = SharedHomes::default();
        let det = Detector::new(
            Arc::clone(&f.det.setting),
            Arc::clone(&f.det.seat_names),
            f.fresh_record(),
            f.det.proc_root.clone(),
        )
        .with_shared_homes(shared.clone());
        let refresher = PrecomputeRefresher::with_overrides(
            f.root.clone(),
            f.root.join("user"),
            f.det.proc_root.clone(),
            Arc::clone(&f.det.setting),
            Arc::clone(&f.det.seat_names),
            f.fresh_record(),
            Arc::new(|_, _| true),
            Arc::new(|_, _, _, _| panic!("watch tick must not fetch")),
        )
        .with_shared_homes(shared);

        // Cold warm for both refresher and detector.
        fs::create_dir_all(f.root.join(".state")).unwrap();
        let now = (BTIME + 3000) as f64;
        fs::write(refresher.state_path(), serde_json::json!({"last_run": {"at": now}}).to_string()).unwrap();
        let _ = refresher.tick(now);
        let _ = det.detect();

        // Simulate Claude Code rewriting a 320 KiB `.claude.json` with flags still true.
        let mut doc = read_json_object_bounded(&config_path(&home), MAX_CONFIG_BYTES).unwrap();
        doc.insert("projects".into(), Value::String("p".repeat(320_000)));
        fs::write(config_path(&home), format_json_compact(&Value::Object(doc))).unwrap();

        // Refresher watch tick (15s later) reads the changed 320 KiB `.claude.json` once into SharedHomes.
        let _ = refresher.tick(now + 15.0);

        // Detector poll (60s latch) must hit SharedHomes and read < 16 KiB (NOT 320 KiB again!).
        let (r0, _) = super::tests::thread_io();
        let after = det.detect();
        let (r1, _) = super::tests::thread_io();
        let det_read = r1.saturating_sub(r0);
        assert!(after.1["s"].starts_with("0 of its last 5"), "{after:?}");
        assert!(
            det_read < 16_384,
            "detector re-read rewritten 320 KiB .claude.json despite SharedHomes ({det_read} B)"
        );
    }

    // danger: refusal: a relaunch advised over running helpers cuts their work.
    #[test]
    fn precompute_status_and_lost_row_use_keep_up_instead_of_restart_when_helpers_run() {
        let dir = tmp_dir("precompute-keep-up");
        let make = |helpers: Option<usize>| {
            let posted = Arc::new(Mutex::new(Vec::<String>::new()));
            let sink = Arc::clone(&posted);
            let sub = dir.join(format!("case-{helpers:?}"));
            let refresher = PrecomputeRefresher::with_overrides(
                sub.join("global"),
                sub.join("user"),
                sub.join("proc"),
                Arc::new(|key: &str| match key {
                    "precompute.force_flags" => Some(Value::Array(vec![Value::String("tengu_sepia_moth".into())])),
                    "precompute.notify_seat" => Some(Value::String("lead".into())),
                    _ => None,
                }),
                Arc::new(Vec::new),
                Arc::new(|_| None),
                Arc::new(move |text, _| {
                    sink.lock().unwrap().push(text.to_owned());
                    true
                }),
                Arc::new(|_, _, _, _| panic!("no fetch")),
            )
            .with_helpers(Arc::new(move |_| helpers));
            (refresher, posted)
        };
        let needs_start = serde_json::json!({"seat": "s1", "state": NEEDS_START, "proxy": true, "pid": 1234, "missing": []})
            .as_object().cloned().unwrap();
        let bypassed = serde_json::json!({"seat": "s1", "state": "BYPASSED", "proxy": true, "pid": 1234, "missing": ["X"]})
            .as_object().cloned().unwrap();
        let guard = serde_json::json!({
            "home": "/h", "email": "a@example.invalid", "lost": true, "write": "re-forced", "telemetry_on": [["s1", 1234]]
        })
        .as_object().cloned().unwrap();

        // Known 0 helpers: advises restart / relaunch.
        let (r0, p0) = make(Some(0));
        let st0 = r0.render_status(&Map::new(), &[], &[needs_start.clone(), bypassed.clone()]).join("\n");
        assert!(st0.contains("restart it with `fleet seat relaunch s1`") && st0.contains("relaunch it with `fleet seat relaunch s1`"), "{st0}");
        r0.name_lost(std::slice::from_ref(&guard), 1_800_000_000.0);
        let lost0 = p0.lock().unwrap().join("\n");
        assert!(lost0.contains("relaunch that seat through `fleet launch`"), "{lost0}");

        // Live helpers (2): uses keep_up, never advises restart/relaunch.
        let (r2, p2) = make(Some(2));
        let st2 = r2.render_status(&Map::new(), &[], &[needs_start.clone(), bypassed.clone()]).join("\n");
        assert!(!st2.contains("restart it with") && !st2.contains("relaunch") && st2.contains("2 helper(s) of it run"), "{st2}");
        r2.name_lost(std::slice::from_ref(&guard), 1_800_000_000.0);
        let lost2 = p2.lock().unwrap().join("\n");
        assert!(!lost2.contains("relaunch that seat") && lost2.contains("2 helper(s) of it run"), "{lost2}");

        // Unknown helper count (None): says unknown, uses keep_up, never advises restart/relaunch.
        let (ru, pu) = make(None);
        let stu = ru.render_status(&Map::new(), &[], &[needs_start, bypassed]).join("\n");
        assert!(!stu.contains("restart it with") && !stu.contains("relaunch") && stu.contains("unknown") && stu.contains("ask it or look at its pane first"), "{stu}");
        ru.name_lost(std::slice::from_ref(&guard), 1_800_000_000.0);
        let lostu = pu.lock().unwrap().join("\n");
        assert!(!lostu.contains("relaunch that seat") && lostu.contains("unknown") && lostu.contains("ask it or look at its pane first"), "{lostu}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: 15s watch tick reads full 400 KB .claude.json files including natural homes and 200 KB tails
    #[cfg(target_os = "linux")]
    #[test]
    fn watch_tick_skips_natural_home_and_streams_forced_flags_without_reading_tail() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-precompute-watch-rchar-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let nat_home = dir.join("nat-home");
        let forced_home = dir.join("forced-home");
        fs::create_dir_all(&nat_home).unwrap();
        fs::create_dir_all(&forced_home).unwrap();
        fs::create_dir_all(dir.join(".state")).unwrap();

        let big_tail = "x".repeat(280_000);
        let make_cfg = |flag: bool, counter: u32| -> String {
            format!(
                "{{\n  \"numStartups\": {counter},\n  \"cachedGrowthBookFeatures\": {{\n    \"tengu_sepia_moth\": {flag},\n    \"other_flag\": true\n  }},\n  \"tipsHistory\": \"{big_tail}\"\n}}\n"
            )
        };
        let nat_cfg = nat_home.join(".claude.json");
        let forced_cfg = forced_home.join(".claude.json");
        fs::write(&nat_cfg, make_cfg(true, 1)).unwrap();
        fs::write(&forced_cfg, make_cfg(true, 1)).unwrap();

        let nat_key = realpath_lossy(&nat_home).to_string_lossy().into_owned();
        let forced_key = realpath_lossy(&forced_home).to_string_lossy().into_owned();
        let now = 1_800_000_000.0;
        let state_doc = serde_json::json!({
            "schema": 1,
            "last_run": { "at": now - 10.0 },
            "accounts": {
                nat_key.clone(): { "natural": { "tengu_sepia_moth": true } },
                forced_key.clone(): { "natural": { "tengu_sepia_moth": false } }
            },
            "launches": {
                nat_key.clone(): { "at": now, "seat": "s-nat", "family": "claude", "proxy": false, "seen_live": false },
                forced_key.clone(): { "at": now, "seat": "s-forced", "family": "claude", "proxy": false, "seen_live": false }
            }
        });
        fs::write(dir.join(".state").join(STATE), state_doc.to_string()).unwrap();

        let refresher = PrecomputeRefresher::with_overrides(
            dir.clone(),
            dir.join("user-home"),
            dir.join("proc"),
            Arc::new(|key: &str| match key {
                "precompute.force_flags" => Some(Value::Array(vec![Value::String("tengu_sepia_moth".into())])),
                "precompute.seats" => Some(Value::Array(vec![Value::String("all".into())])),
                "precompute.interval_s" => Some(Value::from(3600)),
                "precompute.guard_interval_s" => Some(Value::from(3600)),
                _ => None,
            }),
            Arc::new(Vec::new),
            Arc::new(|_| None),
            Arc::new(|_, _| true),
            Arc::new(|_, _, _, _| panic!("no fetch")),
        );
        // Prime watched marks via initial guard pass.
        assert!(refresher.tick(now + 1.0).is_some());

        // Claude Code rewrites tipsHistory / numStartups (changing byte size) while keeping forced flag true.
        fs::write(&nat_cfg, make_cfg(true, 1002)).unwrap();
        fs::write(&forced_cfg, make_cfg(true, 1002)).unwrap();

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(refresher.tick(now + 16.0).is_none(), "intact forced flags must not trigger a pass");
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            delta < 128 * 1024,
            "watch tick over 2x280KB-tail .claude.json read {delta} B (expected < 128 KiB: skip natural home + stop after cachedGrowthBookFeatures)"
        );

        // Dropping the forced flag on forced_home must still be detected immediately.
        fs::write(&forced_cfg, make_cfg(false, 3)).unwrap();
        assert!(refresher.tick(now + 31.0).is_some(), "dropped forced flag must still trigger guard pass");

        let _ = fs::remove_dir_all(&dir);
    }
}
