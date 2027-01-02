
use fleetd_infra::filecache::{FileStamp, StatCache};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const LEDGER_CACHE_MAX: usize = 16;

type FrontWindows = Vec<(f64, f64)>;
type UnansweredRows = Arc<Vec<(f64, Map<String, Value>)>>;

static REFUSED_ROWS_CACHE: OnceLock<Mutex<StatCache<PathBuf, Vec<PyJson>>>> = OnceLock::new();
static FRONT_WINDOWS_CACHE: OnceLock<Mutex<StatCache<PathBuf, FrontWindows>>> = OnceLock::new();
static UNANSWERED_FILE_CACHE: OnceLock<Mutex<StatCache<PathBuf, UnansweredRows>>> = OnceLock::new();

fn refused_rows_cache() -> &'static Mutex<StatCache<PathBuf, Vec<PyJson>>> {
    REFUSED_ROWS_CACHE.get_or_init(|| Mutex::new(StatCache::new(LEDGER_CACHE_MAX)))
}

fn front_windows_cache() -> &'static Mutex<StatCache<PathBuf, FrontWindows>> {
    FRONT_WINDOWS_CACHE.get_or_init(|| Mutex::new(StatCache::new(LEDGER_CACHE_MAX)))
}

fn unanswered_file_cache() -> &'static Mutex<StatCache<PathBuf, UnansweredRows>> {
    UNANSWERED_FILE_CACHE.get_or_init(|| Mutex::new(StatCache::new(LEDGER_CACHE_MAX)))
}

fn read_settled_cached<T: Clone>(
    cache: &Mutex<StatCache<PathBuf, T>>,
    path: &Path,
    max_len: Option<u64>,
    load: impl FnOnce() -> Option<(T, Option<FileStamp>)>,
) -> Option<T> {
    let pre = FileStamp::of_file(path).filter(|s| max_len.is_none_or(|m| s.len <= m) && s.settled());
    if let Some(stamp) = pre {
        if let Ok(mut held) = cache.lock() {
            if let Some(val) = held.get_matching(path, &stamp) {
                return Some(val.clone());
            }
        }
    }
    let (val, post) = load()?;
    if let (Some(pre_s), Some(post_s)) = (pre, post) {
        if pre_s == post_s {
            if let Ok(mut held) = cache.lock() {
                held.put(path.to_path_buf(), post_s, val.clone(), 0);
            }
        }
    }
    Some(val)
}

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, dumps_value, float_repr, PyJson};
use fleetd_infra::text::repr as py_repr;
use fleetd_store::settings::val;
use fleetd_infra::time::{civil_from_days, strict_ts_epoch, Zone};
use serde_json::{json, Map, Value};

/// The verbs this duty answers on `cli.run` (ledger rows `invocation:routes:fleet hooks` and
/// `invocation:routes:fleet friction`); `friction` answers through [`crate::friction::serve_with`].
pub const VERBS: &[&str] = &["hooks", "friction"];

pub const UNANSWERED: &str = "hooks-unanswered.jsonl";

pub const USAGE: &str = "usage: fleet hooks [status] [--json] | latency [--json] | unanswered [--hours H] [--json]
  status      who answers each hook event and fleetd's counters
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
const CLIENT_REFUSED: &str = "client_refused";
/// A seat's hook miss within this many seconds of another named seat's hook miss is CORRELATED with it.
const SHARED_S: f64 = 60.0;
/// A miss inside a release flip, widened by these seconds before and after, is the front's, confirmed.
const FRONT_BEFORE_S: f64 = 5.0;
const FRONT_AFTER_S: f64 = 120.0;
/// How much of the release journal's tail is read for the flip windows.
const JOURNAL_TAIL_BYTES: u64 = 4 << 20;
/// The kinds of NO ANSWER row, the one classification every reader counts by.
pub const KINDS: [&str; 5] = ["own", "correlated", "front", "seatless", "cli"];
const REFUSED_SHOWN: usize = 50;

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
    /// The door's artifact root ([`artifact_root`]): its release journal.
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
    let refused_flat = refused_rows(&places.global_dir);
    if as_json {
        let refused_flat: Vec<Value> = refused_flat.iter().map(redacted).map(|row| val::to_serde(&row)).collect();
        return json_answer(&json!({
            "fleetd": front.served,
            "old_release": {},
            "stats": front.stats,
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
    let (stamp, _) = fleetd_infra::filecache::meta_stamp(&meta);
    let mut out = Vec::new();
    file.read_to_end(&mut out).ok()?;
    Some((out, stamp))
}

fn state_tail(path: &Path) -> Option<String> {
    let (raw, cut) = fleetd_infra::fs::read_no_follow(path, JOURNAL_TAIL_BYTES, true).ok()?;
    let start = if cut { raw.iter().position(|b| *b == b'\n').map_or(raw.len(), |i| i + 1) } else { 0 };
    Some(String::from_utf8_lossy(&raw[start..]).into_owned())
}

fn refused_rows(global_dir: &Path) -> Vec<PyJson> {
    let path = global_dir.join(".state").join(fleetd_store::settings::products::REFUSED_LEDGER);
    read_settled_cached(refused_rows_cache(), &path, None, || {
        let (bytes, post_stamp) = state_whole_stamped(&path)?;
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
        Some((out, Some(post_stamp)))
    })
    .unwrap_or_default()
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
    read_settled_cached(unanswered_file_cache(), path, None, || {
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
        Some((Arc::new(parsed), Some(post_stamp)))
    })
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
            if *ts >= since_ms && row.get("why").and_then(Value::as_str) != Some(CLIENT_REFUSED) {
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
    read_settled_cached(front_windows_cache(), journal, None, || {
        let raw = state_tail(journal)?;
        let post_stamp = FileStamp::of_file(journal);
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
        Some((out, post_stamp))
    })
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
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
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
        fs::create_dir_all(global_dir.join(".state")).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&artifacts).unwrap();

        // Write the refused ledger (~150 KiB), the release journal tail and the NO ANSWER rows the caches hold.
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

        // Appending to a cached ledger must immediately invalidate its cached rows.
        {
            let mut uf = fs::OpenOptions::new().append(true).open(state_root.join(UNANSWERED)).unwrap();
            write_row(&mut uf, &json!({
                "ts": 1_796_493_606_000.0,
                "event": "Stop",
                "seat": "beta",
                "why": "deadline",
            }));
        }
        let grew = serve(&places, &front_fn, &unans_args, now);
        let doc_grew: Value = serde_json::from_str(&grew.lines.join("\n")).unwrap();
        assert_eq!(doc_grew["rows"].as_array().unwrap().len(), 2, "a new NO ANSWER row must be read at once");

        let _ = fs::remove_dir_all(&dir);
    }
}
