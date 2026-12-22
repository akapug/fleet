
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Racy-clean guard window (2 s) so sub-second file writes never populate stale cached entries.
const VERBS_CACHE_RACY_NS: i128 = 2_000_000_000;
const SWITCH_CACHE_MAX: usize = 256;
const LEDGER_CACHE_MAX: usize = 16;

type FileStamp = (u64, u64, u64, i128, i128);

fn verbs_file_stamp(meta: &fs::Metadata) -> (FileStamp, bool) {
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    let settled = fleetd_infra::time::unix_now_ns()
        .is_some_and(|now| now - mtime_ns.max(ctime_ns) > VERBS_CACHE_RACY_NS);
    ((meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns), settled)
}

struct CachedSwitchRecord {
    path: PathBuf,
    stamp: FileStamp,
    target_path: String,
    seats: Vec<String>,
}

struct CachedSwitchTarget {
    path: PathBuf,
    stamp: FileStamp,
    events: Vec<String>,
}

struct CachedRefusedRows {
    path: PathBuf,
    stamp: FileStamp,
    rows: Vec<PyJson>,
}

struct CachedFrontWindows {
    path: PathBuf,
    stamp: FileStamp,
    windows: Vec<(f64, f64)>,
}

type UnansweredRows = Arc<Vec<(f64, Map<String, Value>)>>;

struct CachedUnansweredFile {
    path: PathBuf,
    stamp: FileStamp,
    rows: UnansweredRows,
}

static SWITCH_RECORD_CACHE: OnceLock<Mutex<Vec<CachedSwitchRecord>>> = OnceLock::new();
static SWITCH_TARGET_CACHE: OnceLock<Mutex<Vec<CachedSwitchTarget>>> = OnceLock::new();
static REFUSED_ROWS_CACHE: OnceLock<Mutex<Vec<CachedRefusedRows>>> = OnceLock::new();
static FRONT_WINDOWS_CACHE: OnceLock<Mutex<Vec<CachedFrontWindows>>> = OnceLock::new();
static UNANSWERED_FILE_CACHE: OnceLock<Mutex<Vec<CachedUnansweredFile>>> = OnceLock::new();

fn switch_record_cache() -> &'static Mutex<Vec<CachedSwitchRecord>> {
    SWITCH_RECORD_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn switch_target_cache() -> &'static Mutex<Vec<CachedSwitchTarget>> {
    SWITCH_TARGET_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn refused_rows_cache() -> &'static Mutex<Vec<CachedRefusedRows>> {
    REFUSED_ROWS_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn front_windows_cache() -> &'static Mutex<Vec<CachedFrontWindows>> {
    FRONT_WINDOWS_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn unanswered_file_cache() -> &'static Mutex<Vec<CachedUnansweredFile>> {
    UNANSWERED_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Heap census for the `fleet hooks` verb stat-keyed file caches.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![
        fleetd_infra::heap::Reading::new("hooks.verbs.switch_records", "SWITCH_RECORD_CACHE", "capped")
            .bound(SWITCH_CACHE_MAX)
            .read(switch_record_cache(), |r, held| {
                let bytes: u64 = held
                    .iter()
                    .map(|e| (e.path.as_os_str().len() + e.target_path.len() + e.seats.iter().map(String::len).sum::<usize>() + 64) as u64)
                    .sum();
                r.entries(held.len()).bytes(bytes)
            }),
        fleetd_infra::heap::Reading::new("hooks.verbs.switch_targets", "SWITCH_TARGET_CACHE", "capped")
            .bound(SWITCH_CACHE_MAX)
            .read(switch_target_cache(), |r, held| {
                let bytes: u64 = held
                    .iter()
                    .map(|e| (e.path.as_os_str().len() + e.events.iter().map(String::len).sum::<usize>() + 48) as u64)
                    .sum();
                r.entries(held.len()).bytes(bytes)
            }),
        fleetd_infra::heap::Reading::new("hooks.verbs.refused_rows", "REFUSED_ROWS_CACHE", "capped")
            .bound(LEDGER_CACHE_MAX)
            .read(refused_rows_cache(), |r, held| {
                let bytes: u64 = held.iter().map(|e| (e.path.as_os_str().len() + e.rows.len() * 128 + 48) as u64).sum();
                r.entries(held.len()).bytes(bytes)
            }),
        fleetd_infra::heap::Reading::new("hooks.verbs.front_windows", "FRONT_WINDOWS_CACHE", "capped")
            .bound(LEDGER_CACHE_MAX)
            .read(front_windows_cache(), |r, held| {
                let bytes: u64 = held.iter().map(|e| (e.path.as_os_str().len() + e.windows.len() * 16 + 48) as u64).sum();
                r.entries(held.len()).bytes(bytes)
            }),
        fleetd_infra::heap::Reading::new("hooks.verbs.unanswered_files", "UNANSWERED_FILE_CACHE", "capped")
            .bound(LEDGER_CACHE_MAX)
            .read(unanswered_file_cache(), |r, held| {
                let bytes: u64 = held.iter().map(|e| (e.path.as_os_str().len() + e.rows.len() * 256 + 48) as u64).sum();
                r.entries(held.len()).bytes(bytes)
            }),
    ]
}

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, dumps_value, float_repr, PyJson};
use fleetd_infra::text::repr as py_repr;
use fleetd_store::settings::val;
use fleetd_infra::time::{civil_from_days, strict_ts_epoch, Zone};
use serde_json::{json, Map, Value};

/// The verbs this duty answers on `cli.run` (ledger rows `invocation:routes:fleet hooks` and
/// `invocation:routes:fleet friction`); `friction` answers through [`crate::friction::serve`].
pub const VERBS: [&str; 2] = ["hooks", "friction"];

pub const UNANSWERED: &str = "hooks-unanswered.jsonl";

pub const USAGE: &str = "usage: fleet hooks [status] [--json] | latency [--json] | unanswered [--hours H] [--json]
  status      who answers each hook event, fleetd's counters, and which switched settings files still run the legacy hook wrapper
  latency     calls and mean wall and CPU ms per event, since this fleetd started
  unanswered  the client's NO ANSWER rows per event and reason, over the last H hours (default 24)";

const GONE: [(&str, &str); 10] = [
    ("install", "the release door renders every hook command on deploy (`fab release door deploy`); a seat's own install would take the switch out of its settings file until the next deploy"),
    ("sync", "the release door renders every hook command on deploy (`fab release door deploy`); there is no second set to reconcile"),
    ("run", "fleetd answers each hook event directly in-process, and no rendered command runs the legacy hook wrapper"),
    ("preflight", "a seat's launch script runs it by path; through the front it has no caller"),
    ("resident", "the legacy hook resident is its own unit (fleet-hook-resident.service), turned off by the deploy door once nothing runs the legacy hook wrapper (routes.json old_timers_off)"),
    ("residents", "see `systemctl --user status fleet-hook-resident fleet-fold-resident fleet-fleetd`"),
    ("facts", "legacy stop facts are off (routes.json old_timers_off fleet-stop-facts); fleetd's Stop judge reads none of them"),
    ("fold", "fleetd folds the dispatch ledger itself; the legacy fold resident is held off (routes.json old_timers_off fleet-fold-resident)"),
    ("fleetd", "the legacy chat-wake socket is its own unit (fleet-fleetd.service), turned off by the deploy door once no legacy waiter is live"),
    ("list", "`fleet hooks status` lists who answers each event"),
];

/// The why the client writes for a CLI verb's call the front did not answer (client/cmd/fleet/route.go): the same
/// ledger, but never a hook.
const ROUTE_MISS: &str = "route_no_answer";
/// A seat's hook miss within this many seconds of another named seat's hook miss is CORRELATED with it.
const SHARED_S: f64 = 60.0;
/// A miss inside a release flip, widened by these seconds before and after, is the front's, confirmed.
const FRONT_BEFORE_S: f64 = 5.0;
const FRONT_AFTER_S: f64 = 120.0;
/// How much of the release journal's tail is read for the flip windows.
const JOURNAL_TAIL_BYTES: u64 = 4 << 20;
/// Maximum bytes read from a switched seat's settings file.
const SWITCHED_MAX_BYTES: u64 = 4 << 20;
/// The kinds of NO ANSWER row, the one classification every reader counts by.
pub const KINDS: [&str; 5] = ["own", "correlated", "front", "seatless", "cli"];
const REFUSED_SHOWN: usize = 50;
const EARLY_HOOK: &str = "/bin/fleet-hook";

type Switched = (String, Vec<String>, Option<Vec<String>>);

/// The setting naming the door's artifact root, relative to the global dir.
pub const ARTIFACT_ROOT_KEY: &str = "seats.artifact_root";

const ARTIFACT_ROOT_WHEN_EMPTY: &str = "artifacts/fleet";

/// The door's artifact root the verb reads: `seats.artifact_root` beneath the global dir (an absolute one stands, as
/// `os.path.join` keeps it), or [`ARTIFACT_ROOT_WHEN_EMPTY`] when the setting is empty.
pub fn artifact_root(global_dir: &Path, setting: Option<&str>) -> PathBuf {
    global_dir.join(setting.filter(|s| !s.is_empty()).unwrap_or(ARTIFACT_ROOT_WHEN_EMPTY))
}

/// Where the verb's records live.
pub struct Places {
    /// The front's state root: the client's NO ANSWER rows.
    pub state_root: PathBuf,
    /// The fleet's global dir: the settings refusals beneath it.
    pub global_dir: PathBuf,
    /// The door's artifact root ([`artifact_root`]): its switch records and release journal.
    pub artifacts: PathBuf,
}

/// What the duty's own counters say: `hook.stats` (with `started`), and the events this front answers.
pub struct Front {
    pub stats: Value,
    pub served: Vec<String>,
}

/// One `fleet hooks` call: the words after `hooks`. `now` is the epoch the unanswered window ends at.
pub fn serve(places: &Places, front: &dyn Fn() -> Front, args: &[String], now: f64) -> CliAnswer {
    if asks_help(args) {
        return refused(USAGE);
    }
    let (verb, rest) = match args.first() {
        Some(first) if !first.starts_with('-') => (first.as_str(), &args[1..]),
        _ => ("status", args),
    };
    if let Some((_, what)) = GONE.iter().find(|(word, _)| *word == verb) {
        return refused(&format!("fleet hooks {verb}: not served — {what}"));
    }
    match verb {
        "status" => match parse(rest, &[], &["--json"]) {
            Scan::Args(words, flags) if words.is_empty() => status(places, &front(), flags.contains_key("--json")),
            Scan::Unknown(flag) => refused(&format!("fleet hooks status: {flag} is not a flag it takes")),
            _ => refused(USAGE),
        },
        "latency" => match parse(rest, &[], &["--json"]) {
            Scan::Args(words, flags) if words.is_empty() => {
                let front = front();
                if flags.contains_key("--json") {
                    return json_answer(&front.stats);
                }
                let mut lines = vec![format!(
                    "fleet hooks latency: fleetd since {} (pid {})",
                    clock(front.stats.get("started").and_then(Value::as_f64)),
                    pid(&front.stats)
                )];
                lines.extend(latency_lines(&front.stats));
                CliAnswer::out(0, lines)
            }
            Scan::Unknown(flag) => refused(&format!("fleet hooks latency: {flag} is not a flag it takes")),
            _ => refused(USAGE),
        },
        "unanswered" => match parse(rest, &["--hours"], &["--json"]) {
            Scan::Args(words, flags) if words.is_empty() => {
                let hours = match flags.get("--hours") {
                    None => 24.0,
                    Some(text) => match fleetd_infra::json::py_float_text(text) {
                        Some(h) => h,
                        None => return refused(USAGE),
                    },
                };
                unanswered_answer(places, hours, now, flags.contains_key("--json"))
            }
            Scan::Unknown(flag) => refused(&format!("fleet hooks unanswered: {flag} is not a flag it takes")),
            _ => refused(USAGE),
        },
        other => refused(&format!("fleet hooks: no verb {}\n{USAGE}", py_repr(other))),
    }
}

fn refused(text: &str) -> CliAnswer {
    CliAnswer {
        lines: Vec::new(),
        notes: text.split('\n').map(str::to_owned).collect(),
        rc: 2,
    }
}

fn json_answer(value: &Value) -> CliAnswer {
    CliAnswer::out(0, dumps_value(value, Some(2), true).split('\n').map(str::to_owned).collect())
}

const HELP: [&str; 2] = ["-h", "--help"];

pub use fleetd_infra::argv::asks_help;

enum Scan {
    Help,
    /// A flag that wants one value got none, or came twice.
    Bad,
    Unknown(String),
    Args(Vec<String>, BTreeMap<String, String>),
}

fn parse(args: &[String], valued: &[&str], flags: &[&str]) -> Scan {
    let mut out = Vec::new();
    let mut seen = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        if HELP.contains(&word) {
            return Scan::Help;
        }
        if valued.contains(&word) {
            if i + 1 >= args.len() || seen.contains_key(word) {
                return Scan::Bad;
            }
            seen.insert(word.to_owned(), args[i + 1].clone());
            i += 2;
        } else if flags.contains(&word) {
            seen.insert(word.to_owned(), String::new());
            i += 1;
        } else if word.starts_with("--") {
            if asks_help(&args[i..]) {
                return Scan::Help;
            }
            return Scan::Unknown(word.to_owned());
        } else {
            out.push(word.to_owned());
            i += 1;
        }
    }
    Scan::Args(out, seen)
}

fn pid(stats: &Value) -> String {
    stats.get("pid").map(|p| p.to_string()).unwrap_or_else(|| "?".into())
}

fn count(stats: &Value, key: &str) -> u64 {
    stats.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn status(places: &Places, front: &Front, as_json: bool) -> CliAnswer {
    let files = switched_files(&places.artifacts);
    let refused_flat = refused_rows(&places.global_dir);
    if as_json {
        let switched: Vec<Value> = files
            .iter()
            .map(|(path, seats, early)| json!({"path": path, "seats": seats, "early_events": early}))
            .collect();
        let refused_flat: Vec<Value> = refused_flat.iter().map(redacted).map(|row| val::to_serde(&row)).collect();
        return json_answer(&json!({
            "fleetd": front.served,
            "old_release": {},
            "stats": front.stats,
            "switched": switched,
            "refused_flat": refused_flat,
        }));
    }
    let mut events = front.served.clone();
    events.sort();
    let mut lines = vec![
        "fleet hooks: who answers each hook event (routes.json hooks)".to_owned(),
        format!("  fleetd: {}", if events.is_empty() { "none".to_owned() } else { events.join(" ") }),
    ];
    let stats = &front.stats;
    let moved: BTreeMap<String, u64> = stats
        .get("not_moved")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0))).collect())
        .unwrap_or_default();
    let moved_said = if moved.is_empty() {
        String::new()
    } else {
        format!(" ({})", moved.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", "))
    };
    lines.push(format!(
        "fleetd since {} (pid {}): served {}, denied {}, deadline {}, failed {}, not moved {}{}",
        clock(stats.get("started").and_then(Value::as_f64)),
        pid(stats),
        count(stats, "served"),
        count(stats, "denied"),
        count(stats, "deadline"),
        count(stats, "failed"),
        moved.values().sum::<u64>(),
        moved_said
    ));
    lines.extend(latency_lines(stats));
    // What QuickJS runtimes left past their free, which their heaps then freed (quickjs::leaked_totals): shown once seen.
    let runtimes = stats.get("heap_census").and_then(|c| c.get("hooks.quickjs.runtimes"));
    let leaked = |key: &str| runtimes.and_then(|r| r.get(key)).and_then(Value::as_u64).unwrap_or(0);
    if leaked("leaked_blocks") > 0 {
        lines.push(format!(
            "quickjs: runtimes left {} bytes in {} blocks past JS_FreeRuntime (freed by their heaps)",
            leaked("leaked_bytes"),
            leaked("leaked_blocks")
        ));
    }
    let still: Vec<&Switched> =
        files.iter().filter(|(_, _, g)| g.as_ref().is_some_and(|g| !g.is_empty())).collect();
    let unread: Vec<&String> = files.iter().filter(|(_, _, g)| g.is_none()).map(|(p, _, _)| p).collect();
    let seats: std::collections::BTreeSet<&String> = files.iter().flat_map(|(_, s, _)| s).collect();
    lines.push(format!(
        "switched settings files: {}, serving {} seat(s); {}",
        files.len(),
        seats.len(),
        if still.is_empty() && unread.is_empty() {
            "none runs the legacy hook wrapper".to_owned()
        } else {
            format!("{} still run the legacy hook wrapper", still.len())
        }
    ));
    for (path, _, events) in &still {
        lines.push(format!("  {path}: {}", events.as_deref().unwrap_or_default().join(", ")));
    }
    for path in unread {
        lines.push(format!("  {path}: unreadable"));
    }
    if !refused_flat.is_empty() {
        lines.push(format!(
            "flat settings refused by the catalog law: {} (the fold's answer stands; fix the file)",
            refused_flat.len()
        ));
        for row in refused_flat.iter().map(redacted) {
            let value = format!("<{}>", row.get("type").and_then(PyJson::as_str).unwrap_or("NoneType"));
            let why = row.get("why").map_or_else(|| "None".to_owned(), val::str_py);
            lines.push(format!("  {} = {value}: {why}", row.get("key").and_then(PyJson::as_str).unwrap_or("")));
        }
    }
    CliAnswer::out(0, lines)
}

fn latency_lines(stats: &Value) -> Vec<String> {
    let mut rows: Vec<(String, f64, f64, f64)> = stats
        .get("events")
        .and_then(Value::as_object)
        .map(|events| {
            events
                .iter()
                .map(|(event, row)| {
                    let num = |k: &str| row.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                    (event.clone(), num("calls"), num("wall_ms"), num("cpu_ms"))
                })
                .collect()
        })
        .unwrap_or_default();
    // Python's sort is stable over the dict's order: ties keep the events' own order.
    rows.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let out: Vec<String> = rows
        .iter()
        .filter(|(_, calls, _, _)| *calls > 0.0)
        .map(|(event, calls, wall, cpu)| {
            format!("  {event:<20} {:>7} calls  {:>7.1} ms mean  {:>7.1} ms cpu", *calls as u64, wall / calls, cpu / calls)
        })
        .collect();
    if out.is_empty() {
        vec!["  no call answered yet".to_owned()]
    } else {
        out
    }
}

fn clock(at: Option<f64>) -> String {
    let Some(at) = at.filter(|a| a.is_finite() && *a != 0.0) else {
        return "?".into();
    };
    let t = at.floor() as i64;
    if fleetd_infra::time::UtcTimestamp::from_unix_parts(t, 0).is_none() {
        return "?".into();
    }
    let Some(local) = t.checked_add(Zone::local().offset_at(t)) else {
        return "?".into();
    };
    let (_, m, d) = civil_from_days(local.div_euclid(86_400));
    let secs = local.rem_euclid(86_400);
    format!("{m:02}-{d:02} {:02}:{:02}", secs / 3600, secs % 3600 / 60)
}

/// Read a regular no-follow file and return its bytes plus its post-open file stamp.
fn state_whole_stamped(path: &Path) -> Option<(Vec<u8>, FileStamp)> {
    use std::io::Read as _;
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let (stamp, _) = verbs_file_stamp(&meta);
    let mut out = Vec::new();
    file.read_to_end(&mut out).ok()?;
    Some((out, stamp))
}

fn state_tail(path: &Path) -> Option<String> {
    let (raw, cut) = fleetd_infra::fs::read_no_follow(path, JOURNAL_TAIL_BYTES, true).ok()?;
    let start = if cut { raw.iter().position(|b| *b == b'\n').map_or(raw.len(), |i| i + 1) } else { 0 };
    Some(String::from_utf8_lossy(&raw[start..]).into_owned())
}

fn read_switch_record(where_: &Path) -> Option<(String, Vec<String>)> {
    let (pre_stamp, pre_settled) = match fs::symlink_metadata(where_) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = verbs_file_stamp(&meta);
            (Some(stamp), settled)
        }
        _ => (None, false),
    };
    if let (Some(stamp), true) = (pre_stamp, pre_settled) {
        if let Ok(mut held) = switch_record_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == where_ && e.stamp == stamp) {
                let ans = (held[pos].target_path.clone(), held[pos].seats.clone());
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return Some(ans);
            }
        }
    }
    let (bytes, post_stamp) = state_whole_stamped(where_)?;
    let record = serde_json::from_slice::<Value>(&bytes).ok()?;
    let path = record.get("path").and_then(Value::as_str)?.to_owned();
    let seats: Vec<String> = record
        .get("seats")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|s| s.as_str().map(str::to_owned).unwrap_or_else(|| s.to_string())).collect())
        .unwrap_or_default();
    if pre_settled && pre_stamp == Some(post_stamp) {
        if let Ok(mut held) = switch_record_cache().lock() {
            held.retain(|e| e.path != where_);
            while held.len() >= SWITCH_CACHE_MAX {
                held.remove(0);
            }
            held.push(CachedSwitchRecord {
                path: where_.to_path_buf(),
                stamp: post_stamp,
                target_path: path.clone(),
                seats: seats.clone(),
            });
        }
    }
    Some((path, seats))
}

fn read_switch_target(path: &str) -> Option<Vec<String>> {
    let target = fleetd_infra::fs::shared_target(Path::new(path)).ok()?;
    let (pre_stamp, pre_settled) = match fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_file() && meta.len() <= SWITCHED_MAX_BYTES => {
            let (stamp, settled) = verbs_file_stamp(&meta);
            (Some(stamp), settled)
        }
        _ => (None, false),
    };
    if let (Some(stamp), true) = (pre_stamp, pre_settled) {
        if let Ok(mut held) = switch_target_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == target && e.stamp == stamp) {
                let events = held[pos].events.clone();
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return Some(events);
            }
        }
    }
    let (b, _) = fleetd_infra::fs::read_no_follow(&target, SWITCHED_MAX_BYTES, false).ok()?;
    let post_stamp = fs::symlink_metadata(&target)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| verbs_file_stamp(&m).0);
    let doc = serde_json::from_slice::<Value>(&b).ok()?;
    let hooks = doc.as_object()?.get("hooks").cloned().unwrap_or(Value::Null);
    let events = match hooks.as_object() {
        None if hooks.is_null() => Vec::new(),
        None => return None,
        Some(hooks) => {
            let mut events: Vec<String> = hooks
                .iter()
                .filter(|(_, groups)| {
                    groups.as_array().is_some_and(|groups| {
                        groups.iter().filter_map(Value::as_object).any(|group| {
                            group.get("hooks").and_then(Value::as_array).is_some_and(|hooks| {
                                hooks.iter().filter_map(Value::as_object).any(|hook| {
                                    hook.get("command").and_then(Value::as_str).is_some_and(runs_early)
                                })
                            })
                        })
                    })
                })
                .map(|(event, _)| event.clone())
                .collect();
            events.sort();
            events
        }
    };
    if let (true, Some(stamp)) = (pre_settled, post_stamp) {
        if pre_stamp == Some(stamp) {
            if let Ok(mut held) = switch_target_cache().lock() {
                held.retain(|e| e.path != target);
                while held.len() >= SWITCH_CACHE_MAX {
                    held.remove(0);
                }
                held.push(CachedSwitchTarget {
                    path: target,
                    stamp,
                    events: events.clone(),
                });
            }
        }
    }
    Some(events)
}

fn switched_files(artifacts: &Path) -> Vec<Switched> {
    let Ok(dir) = fs::read_dir(artifacts.join("seat-moves").join("hooks")) else {
        return Vec::new();
    };
    let mut records: Vec<PathBuf> =
        dir.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    records.sort();
    let mut out = Vec::new();
    for where_ in records {
        let Some((path, seats)) = read_switch_record(&where_) else {
            continue;
        };
        let early = read_switch_target(&path);
        out.push((path, seats, early));
    }
    out
}

fn runs_early(command: &str) -> bool {
    command.match_indices(EARLY_HOOK).any(|(at, _)| {
        command[at + EARLY_HOOK.len()..].chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-'))
    })
}

fn refused_rows(global_dir: &Path) -> Vec<PyJson> {
    let path = global_dir.join(".state").join(fleetd_store::settings::products::REFUSED_LEDGER);
    let (pre_stamp, pre_settled) = match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = verbs_file_stamp(&meta);
            (Some(stamp), settled)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        _ => (None, false),
    };
    if let (Some(stamp), true) = (pre_stamp, pre_settled) {
        if let Ok(mut held) = refused_rows_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == path && e.stamp == stamp) {
                let rows = held[pos].rows.clone();
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return rows;
            }
        }
    }
    let Some((bytes, post_stamp)) = state_whole_stamped(&path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let rows: Vec<PyJson> =
        text.lines().filter_map(pyjson::loads).filter(|row| matches!(row.get("key"), Some(PyJson::Str(_)))).collect();
    let mark = |row: &PyJson| (row.get("key").cloned(), row.get("why").cloned());
    let mut out: Vec<PyJson> = Vec::new();
    let skip = rows.len().saturating_sub(REFUSED_SHOWN);
    for row in rows.into_iter().skip(skip) {
        if !out.iter().any(|kept| mark(kept) == mark(&row)) {
            out.push(row);
        }
    }
    if pre_settled && pre_stamp == Some(post_stamp) {
        if let Ok(mut held) = refused_rows_cache().lock() {
            held.retain(|e| e.path != path);
            while held.len() >= LEDGER_CACHE_MAX {
                held.remove(0);
            }
            held.push(CachedRefusedRows {
                path,
                stamp: post_stamp,
                rows: out.clone(),
            });
        }
    }
    out
}

/// A refusal row as `fleet hooks` shows it: never the refused value's contents, which the catalog law did not take,
/// only its Python type (`type`, from a `value` a journal holds, `NoneType` when it holds neither), every other member as
/// it is (ledger/divergences.jsonl `settings-refused-value-redacted`).
fn redacted(row: &PyJson) -> PyJson {
    let mut out = row.clone();
    if let PyJson::Object(pairs) = &mut out {
        let held = pairs.iter().position(|(k, _)| k == "value").map(|at| pairs.remove(at).1);
        if !pairs.iter().any(|(k, v)| k == "type" && matches!(v, PyJson::Str(_))) {
            let kind = held.as_ref().map_or("NoneType", val::type_name_py);
            pairs.retain(|(k, _)| k != "type");
            pairs.push(("type".to_owned(), PyJson::str(kind)));
        }
    }
    out
}

fn read_unanswered_file(path: &Path) -> Option<UnansweredRows> {
    let (pre_stamp, pre_settled) = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = verbs_file_stamp(&meta);
            (Some(stamp), settled)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        _ => (None, false),
    };
    if let (Some(stamp), true) = (pre_stamp, pre_settled) {
        if let Ok(mut held) = unanswered_file_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == path && e.stamp == stamp) {
                let rows = Arc::clone(&held[pos].rows);
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return Some(rows);
            }
        }
    }
    let (bytes, post_stamp) = state_whole_stamped(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut parsed = Vec::new();
    for line in text.lines() {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(ts) = row.get("ts").and_then(Value::as_f64) {
            parsed.push((ts, row));
        }
    }
    let rows = Arc::new(parsed);
    if pre_settled && pre_stamp == Some(post_stamp) {
        if let Ok(mut held) = unanswered_file_cache().lock() {
            held.retain(|e| e.path != path);
            while held.len() >= LEDGER_CACHE_MAX {
                held.remove(0);
            }
            held.push(CachedUnansweredFile {
                path: path.to_path_buf(),
                stamp: post_stamp,
                rows: Arc::clone(&rows),
            });
        }
    }
    Some(rows)
}

/// The client's NO ANSWER rows in the last `hours`, the rotation first, then the current file.
fn rows(state_root: &Path, hours: f64, now: f64) -> Vec<Map<String, Value>> {
    let since_ms = (now - hours * 3600.0) * 1000.0;
    let mut out = Vec::new();
    for name in [format!("{UNANSWERED}.1"), UNANSWERED.to_owned()] {
        let Some(parsed) = read_unanswered_file(&state_root.join(name)) else {
            continue;
        };
        for (ts, row) in parsed.iter() {
            if *ts >= since_ms {
                out.push(row.clone());
            }
        }
    }
    out
}

fn why_of(row: &Map<String, Value>) -> String {
    let why = match row.get("why") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(v) if !v.is_null() && v != &json!(false) && v != &json!(0) => v.to_string(),
        _ => "?".into(),
    };
    let detail = row.get("detail").and_then(Value::as_str).unwrap_or("");
    if !detail.is_empty() && why == "hook_unavailable" {
        return detail.to_owned();
    }
    if let Some(held) = detail.split("; ").find(|p| p.starts_with("held:")) {
        return format!("{why}, {held}");
    }
    why
}

fn front_windows(journal: &Path) -> Option<Vec<(f64, f64)>> {
    let (pre_stamp, pre_settled) = match fs::symlink_metadata(journal) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = verbs_file_stamp(&meta);
            (Some(stamp), settled)
        }
        _ => (None, false),
    };
    if let (Some(stamp), true) = (pre_stamp, pre_settled) {
        if let Ok(mut held) = front_windows_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == journal && e.stamp == stamp) {
                let windows = held[pos].windows.clone();
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return Some(windows);
            }
        }
    }
    let raw = state_tail(journal)?;
    let post_stamp = fs::symlink_metadata(journal)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| verbs_file_stamp(&m).0);
    let mut out = Vec::new();
    let mut opened: Option<f64> = None;
    for line in raw.lines() {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(at) = row.get("ts").and_then(Value::as_str).and_then(strict_ts_epoch) else {
            continue;
        };
        match row.get("action").and_then(Value::as_str) {
            Some("flip-intent" | "restart-pending") if opened.is_none() => opened = Some(at),
            Some("restart-complete") => {
                if let Some(start) = opened.take() {
                    out.push(((start - FRONT_BEFORE_S) * 1000.0, (at + FRONT_AFTER_S) * 1000.0));
                }
            }
            _ => {}
        }
    }
    if let (true, Some(stamp)) = (pre_settled, post_stamp) {
        if pre_stamp == Some(stamp) {
            if let Ok(mut held) = front_windows_cache().lock() {
                held.retain(|e| e.path != journal);
                while held.len() >= LEDGER_CACHE_MAX {
                    held.remove(0);
                }
                held.push(CachedFrontWindows {
                    path: journal.to_path_buf(),
                    stamp,
                    windows: out.clone(),
                });
            }
        }
    }
    Some(out)
}

pub fn classify(rows: &[Map<String, Value>], windows: Option<&[(f64, f64)]>) -> Vec<&'static str> {
    let stamps: Vec<(f64, String, bool)> = rows
        .iter()
        .map(|row| {
            let ts = row.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
            let seat = match row.get("seat") {
                Some(Value::String(s)) => s.clone(),
                Some(v) if !v.is_null() && v != &json!(false) && v != &json!(0) => v.to_string(),
                _ => String::new(),
            };
            (ts, seat, row.get("why").and_then(Value::as_str) == Some(ROUTE_MISS))
        })
        .collect();
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|a, b| stamps[*a].0.partial_cmp(&stamps[*b].0).unwrap_or(std::cmp::Ordering::Equal));
    let spans = windows.unwrap_or_default();
    let window = SHARED_S * 1000.0;
    let mut kinds = vec![""; rows.len()];
    for (at, &i) in order.iter().enumerate() {
        let (ts, seat, cli) = (&stamps[i].0, &stamps[i].1, stamps[i].2);
        if cli {
            kinds[i] = "cli";
            continue;
        }
        if spans.iter().any(|(start, end)| start <= ts && ts <= end) {
            kinds[i] = "front";
            continue;
        }
        if seat.is_empty() {
            kinds[i] = "seatless";
            continue;
        }
        let mut shared = false;
        for step in [-1i64, 1] {
            let mut j = at as i64 + step;
            while j >= 0 && (j as usize) < order.len() && (stamps[order[j as usize]].0 - ts).abs() <= window {
                let (_, nseat, ncli) = &stamps[order[j as usize]];
                if !nseat.is_empty() && nseat != seat && !ncli {
                    shared = true;
                    break;
                }
                j += step;
            }
            if shared {
                break;
            }
        }
        kinds[i] = if shared { "correlated" } else { "own" };
    }
    kinds
}

fn unanswered_answer(places: &Places, hours: f64, now: f64, as_json: bool) -> CliAnswer {
    let rows = rows(&places.state_root, hours, now);
    let windows = front_windows(&places.artifacts.join("journal.jsonl"));
    // In the order each (event, why) is first seen: the text lists them busiest first, ties in that order (Python's
    // stable sort over a dict); the JSON lists them sorted.
    let mut counts: Vec<((String, String), u64)> = Vec::new();
    let mut kinds: BTreeMap<&str, u64> = BTreeMap::new();
    let mut seats: BTreeMap<String, u64> = BTreeMap::new();
    for (row, kind) in rows.iter().zip(classify(&rows, windows.as_deref())) {
        let event = match row.get("event") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => "?".into(),
        };
        let key = (event, why_of(row));
        match counts.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += 1,
            None => counts.push((key, 1)),
        }
        *kinds.entry(kind).or_insert(0) += 1;
        if kind == "own" {
            let seat = row.get("seat").map(|s| s.as_str().map(str::to_owned).unwrap_or_else(|| s.to_string()));
            *seats.entry(seat.unwrap_or_else(|| "None".into())).or_insert(0) += 1;
        }
    }
    if as_json {
        let mut sorted = counts.clone();
        sorted.sort();
        let rows: Vec<Value> =
            sorted.iter().map(|((e, w), n)| json!({"event": e, "why": w, "count": n})).collect();
        let kinds: Map<String, Value> =
            KINDS.iter().map(|k| ((*k).to_owned(), json!(kinds.get(k).copied().unwrap_or(0)))).collect();
        return json_answer(&json!({"hours": hours_value(hours), "rows": rows, "seats": seats, "kinds": kinds}));
    }
    let total: u64 = counts.iter().map(|(_, n)| n).sum();
    let mut lines = vec![format!("fleet hooks unanswered: {total} NO ANSWER row(s) in the last {} h", py_g(hours))];
    let mut busiest = counts.clone();
    busiest.sort_by_key(|row| std::cmp::Reverse(row.1));
    lines.extend(busiest.iter().map(|((e, w), n)| format!("  {e:<24} {w:<40} {n}")));
    lines.push(format!(
        "  kinds: {}",
        KINDS.iter().map(|k| format!("{k} {}", kinds.get(k).copied().unwrap_or(0))).collect::<Vec<_>>().join(", ")
    ));
    if !seats.is_empty() {
        let mut by: Vec<(&String, &u64)> = seats.iter().collect();
        by.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        lines.push(format!("  own, by seat: {}", by.iter().map(|(s, n)| format!("{s} {n}")).collect::<Vec<_>>().join(", ")));
    }
    CliAnswer::out(0, lines)
}

/// The hours as Python's `float` serializes it (always a float).
fn hours_value(hours: f64) -> Value {
    serde_json::from_str::<Value>(&float_repr(hours)).unwrap_or_else(|_| json!(hours))
}

/// Python's `%g`: six significant digits, trailing zeros dropped, an exponent past 1e-5..1e6.
fn py_g(x: f64) -> String {
    if !x.is_finite() {
        return if x.is_nan() { "nan".into() } else if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return "0".into();
    }
    let exp = x.abs().log10().floor() as i32;
    if !(-4..6).contains(&exp) {
        let s = format!("{:.5e}", x);
        let (mant, e) = s.split_once('e').unwrap_or((&s, "0"));
        let mant = mant.trim_end_matches('0').trim_end_matches('.');
        let e: i32 = e.parse().unwrap_or(0);
        return format!("{mant}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    let decimals = (5 - exp).max(0) as usize;
    let s = format!("{:.*}", decimals, x);
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(ts: f64, seat: &str, why: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("ts".into(), json!(ts));
        if !seat.is_empty() {
            m.insert("seat".into(), json!(seat));
        }
        m.insert("why".into(), json!(why));
        m.insert("event".into(), json!("PreToolUse"));
        m
    }

    #[test]
    fn classify_groups_correlated_own_seatless_cli_and_front() {
        let rows = vec![
            row(1_000.0, "a", "hook_unavailable"),
            row(2_000.0, "b", "hook_unavailable"),
            row(500_000.0, "a", "hook_unavailable"),
            row(600_000.0, "", "hook_unavailable"),
            row(700_000.0, "c", ROUTE_MISS),
            row(900_000.0, "c", "hook_deadline"),
        ];
        let windows = [(850_000.0, 950_000.0)];
        assert_eq!(
            classify(&rows, Some(&windows)),
            vec!["correlated", "correlated", "own", "seatless", "cli", "front"]
        );
    }

    #[test]
    fn g_and_repr_spell_as_python() {
        assert_eq!(py_g(24.0), "24");
        assert_eq!(py_g(1.5), "1.5");
        assert_eq!(py_g(0.25), "0.25");
        assert_eq!(py_g(1_000_000.0), "1e+06");
        assert_eq!(py_repr("stats"), "'stats'");
        assert_eq!(fleetd_infra::json::py_float_text(" 2 "), Some(2.0));
        assert_eq!(fleetd_infra::json::py_float_text("x"), None);
    }

    #[test]
    fn early_wrapper_is_named_only_whole() {
        assert!(runs_early("/home/x/bin/fleet-hook PreToolUse"));
        assert!(runs_early("/home/x/bin/fleet-hook"));
        assert!(!runs_early("/home/x/bin/fleet-hooks"));
        assert!(!runs_early("/home/x/bin/fleet-hook-v2"));
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-verbs-w3-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn switched_files_does_not_block_on_fifo_and_follows_regular_symlink() {
        let dir = fresh_dir("fifo");
        let hooks_dir = dir.join("seat-moves").join("hooks");
        fs::create_dir_all(&hooks_dir).unwrap();

        let fifo = dir.join("settings-fifo.json");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let rec_fifo = json!({"path": fifo.to_string_lossy(), "seats": ["alpha"]}).to_string();
        fs::write(hooks_dir.join("01-fifo.json"), rec_fifo).unwrap();

        let real_settings = dir.join("real-settings.json");
        let settings_doc = json!({
            "hooks": {
                "PreToolUse": [{"hooks": [{"command": "/home/x/bin/fleet-hook PreToolUse"}]}]
            }
        })
        .to_string();
        fs::write(&real_settings, settings_doc).unwrap();
        let link_settings = dir.join("link-settings.json");
        symlink(&real_settings, &link_settings).unwrap();
        let rec_link = json!({"path": link_settings.to_string_lossy(), "seats": ["beta"]}).to_string();
        fs::write(hooks_dir.join("02-link.json"), rec_link).unwrap();

        let (tx, rx) = mpsc::channel();
        let artifacts = dir.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(switched_files(&artifacts));
        });
        let got = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(rows) => {
                let _ = handle.join();
                rows
            }
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("switched_files blocked on FIFO");
            }
        };
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].2, None, "FIFO settings path must report unreadable");
        assert_eq!(got[1].2, Some(vec!["PreToolUse".to_owned()]));
    }

    #[test]
    fn clock_rejects_out_of_range_epochs_without_overflow() {
        assert_eq!(clock(Some(1e20)), "?");
        assert_eq!(clock(Some(-1e20)), "?");
        assert_eq!(clock(Some(f64::NAN)), "?");
        assert_ne!(clock(Some(1_700_000_000.0)), "?");
    }

    #[test]
    fn hooks_status_and_unanswered_steady_state_rchar_bounded_and_invalidates() {
        use std::io::Write as _;

        let dir = fresh_dir("cache-rchar");
        let global_dir = dir.join("global");
        let state_root = dir.join("state");
        let artifacts = dir.join("artifacts");
        let hooks_dir = artifacts.join("seat-moves").join("hooks");
        fs::create_dir_all(global_dir.join(".state")).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&hooks_dir).unwrap();

        // Write 30 switch records (~300 KiB) + 30 settings targets (~300 KiB) + refused ledger (~150 KiB).
        let mut target_zero = PathBuf::new();
        for idx in 0..30 {
            let settings_path = dir.join(format!("settings-{idx:02}.json"));
            if idx == 0 {
                target_zero = settings_path.clone();
            }
            let pad = "a".repeat(10_000);
            let sdoc = json!({
                "pad": pad,
                "hooks": {
                    "PreToolUse": [{"hooks": [{"command": "/usr/local/bin/fleetc hook PreToolUse"}]}]
                }
            });
            fs::write(&settings_path, serde_json::to_vec(&sdoc).unwrap()).unwrap();
            let rec = json!({
                "path": settings_path.to_string_lossy(),
                "seats": [format!("seat-{idx:02}")],
                "pad": "b".repeat(10_000),
            });
            fs::write(hooks_dir.join(format!("{idx:02}.json")), serde_json::to_vec(&rec).unwrap()).unwrap();
        }
        let write_row = |f: &mut fs::File, row: &Value| {
            serde_json::to_writer(&mut *f, row).unwrap();
            writeln!(f).unwrap();
        };
        {
            let mut f = fs::File::create(global_dir.join(".state").join(fleetd_store::settings::products::REFUSED_LEDGER)).unwrap();
            let pad = "c".repeat(160);
            for idx in 0..800 {
                write_row(&mut f, &json!({
                    "key": format!("k.{}", idx % 10),
                    "why": format!("bad {pad}"),
                    "value": "secret",
                }));
            }
        }
        {
            let mut jf = fs::File::create(artifacts.join("journal.jsonl")).unwrap();
            let pad = "d".repeat(200);
            for i in 0..5_000 {
                write_row(&mut jf, &json!({
                    "ts": "2026-12-05T10:00:00Z",
                    "action": "noop",
                    "seq": i,
                    "pad": pad,
                }));
            }
            write_row(&mut jf, &json!({"ts": "2026-12-05T18:00:00Z", "action": "flip-intent"}));
            write_row(&mut jf, &json!({"ts": "2026-12-05T18:00:10Z", "action": "restart-complete"}));
        }
        {
            let mut uf = fs::File::create(state_root.join(UNANSWERED)).unwrap();
            write_row(&mut uf, &json!({
                "ts": 1_796_493_605_000.0,
                "event": "PreToolUse",
                "seat": "alpha",
                "why": "timeout",
            }));
        }

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let places = Places { state_root: state_root.clone(), global_dir: global_dir.clone(), artifacts: artifacts.clone() };
        let front_fn = || Front { stats: json!({"pid": 1, "started": 1_796_490_000.0}), served: vec!["PreToolUse".into()] };
        let now = 1_796_504_400.0;
        let status_args = vec!["status".into(), "--json".into()];
        let unans_args = vec!["unanswered".into(), "--json".into()];

        let cold_status = serve(&places, &front_fn, &status_args, now);
        let cold_unans = serve(&places, &front_fn, &unans_args, now);
        assert_eq!(cold_status.rc, 0);
        assert_eq!(cold_unans.rc, 0);

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            assert_eq!(serve(&places, &front_fn, &status_args, now), cold_status);
            assert_eq!(serve(&places, &front_fn, &unans_args, now), cold_unans);
        }
        if let Some(warm_rchar) = fleetd_infra::proc::thread_read_delta(mark) {
            assert!(
                warm_rchar < 65_536,
                "10 warm hooks status/unanswered calls must stay < 64 KiB rchar, read {warm_rchar} B"
            );
        }

        // Updating a settings file must immediately invalidate its cached wrapper events.
        let legacy_doc = json!({
            "hooks": {
                "Stop": [{"hooks": [{"command": "/home/x/bin/fleet-hook Stop"}]}]
            }
        });
        fs::write(&target_zero, serde_json::to_vec(&legacy_doc).unwrap()).unwrap();
        let updated = serve(&places, &front_fn, &["status".into()], now);
        assert!(
            updated.lines.iter().any(|l| l.contains("1 still run the legacy hook wrapper"))
                && updated.lines.iter().any(|l| l.contains("Stop")),
            "settings change must invalidate cached wrapper events: {:?}",
            updated.lines
        );

        // Replacing a switch record with a symlink must fail closed (skipped, never stale cached row).
        let decoy = dir.join("decoy.json");
        fs::write(&decoy, serde_json::to_vec(&json!({"path": "/tmp/x", "seats": ["decoy"]})).unwrap()).unwrap();
        let rec0 = hooks_dir.join("00.json");
        fs::remove_file(&rec0).unwrap();
        symlink(&decoy, &rec0).unwrap();
        let after_link = serve(&places, &front_fn, &status_args, now);
        let doc_link: Value = serde_json::from_str(&after_link.lines.join("\n")).unwrap();
        assert_eq!(doc_link["switched"].as_array().unwrap().len(), 29);

        let _ = fs::remove_dir_all(&dir);
    }
}
