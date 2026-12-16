//! `fleet hooks` (gen3 `fleetd/hookverbs.py`): who answers each hook event, and what this front's answers cost.
//!
//! Gen3 served three reads here, by real use (about 13 a day): `status` (bare included), `latency` and `unanswered`.
//! Every gen 1 spelling is refused with what serves it now. Each read is a record something else writes:
//!
//!   - this duty's own counters (`hook.stats`, [`crate::duty::HooksDuty::stats`]);
//!   - the client's NO ANSWER rows (gen3 client/internal/hookcount): `<state root>/hooks-unanswered.jsonl` and its `.1`;
//!   - the door's hook switch records (`<artifacts>/seat-moves/hooks/*.json`) and its release journal
//!     (`<artifacts>/journal.jsonl`), whose flips are the front's own windows of NO ANSWER, `<artifacts>` being the
//!     door's artifact root (`seats.artifact_root`, [`artifact_root`]);
//!   - the settings catalog law's refusals (fleetd-store's `settings-refused.jsonl`).
//!
//! The unanswered classification ([`classify`]) is gen3's ONE RULE (11-25): every surface that counts the ledger counts
//! by it, so a seat is blamed only for its own misses.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, dumps_value, float_repr, PyJson};
use fleetd_infra::text::repr as py_repr;
use fleetd_store::settings::val;
use fleetd_infra::time::{civil_from_days, strict_ts_epoch, Zone};
use serde_json::{json, Map, Value};

/// The verbs this duty answers on `cli.run` (ledger rows `invocation:routes:fleet hooks` and
/// `invocation:routes:fleet friction`); `friction` answers through [`crate::friction::serve`].
pub const VERBS: [&str; 2] = ["hooks", "friction"];

/// The client's NO ANSWER ledger beneath the front's state root (gen3 `UNANSWERED`).
pub const UNANSWERED: &str = "hooks-unanswered.jsonl";

pub const USAGE: &str = "usage: fleet hooks [status] [--json] | latency [--json] | unanswered [--hours H] [--json]
  status      who answers each hook event, fleetd's counters, and which switched settings files still run the legacy hook wrapper
  latency     calls and mean wall and CPU ms per event, since this fleetd started
  unanswered  the client's NO ANSWER rows per event and reason, over the last H hours (default 24)";

/// Gen 1's spellings, each with what serves it now (gen3 `GONE`).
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
/// How many of the catalog law's refusals `status` names (gen3 `refused_rows(limit=50)`).
const REFUSED_SHOWN: usize = 50;
/// A gen 1 hook wrapper in a rendered hook command (gen3 `GEN1_HOOK`: `/bin/fleet-hook` not followed by a word character
/// or a dash).
const GEN1_HOOK: &str = "/bin/fleet-hook";

/// One door switch record: the settings file it names, the seats it serves, and the events whose command runs gen 1's
/// hook wrapper (None when the file does not read).
type Switched = (String, Vec<String>, Option<Vec<String>>);

/// The setting naming the door's artifact root, relative to the global dir.
pub const ARTIFACT_ROOT_KEY: &str = "seats.artifact_root";

/// The door's artifact root when `seats.artifact_root` is empty: gen3's sidecar binds the verb to
/// `os.path.join(global_dir, setting or "artifacts/fleet")` (fleetd/bones/sidecar.py:483-484).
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

/// gen3 `refused(text)`: the text on stderr, one note per line, exit 2.
fn refused(text: &str) -> CliAnswer {
    CliAnswer {
        lines: Vec::new(),
        notes: text.split('\n').map(str::to_owned).collect(),
        rc: 2,
    }
}

/// gen3 `json_answer`: `json.dumps(value, indent=2, sort_keys=True)`, one stdout line per line.
fn json_answer(value: &Value) -> CliAnswer {
    CliAnswer::out(0, dumps_value(value, Some(2), true).split('\n').map(str::to_owned).collect())
}

const HELP: [&str; 2] = ["-h", "--help"];

pub use fleetd_infra::argv::asks_help;

enum Scan {
    Help,
    /// A flag that wants one value got none, or came twice.
    Bad,
    /// An unknown `--` word (gen3 raised NotMoved to an older release; gen5 has none, so it is a usage refusal).
    Unknown(String),
    Args(Vec<String>, BTreeMap<String, String>),
}

/// gen3 `parse(args, valued, flags)` (fleetd/seats/verbs.py): positionals and the flags seen; a help word stops it.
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
            .map(|(path, seats, gen1)| json!({"path": path, "seats": seats, "gen1_events": gen1}))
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
        // gen3 "  %s = %r: %s" % (row["key"], row.get("value"), row.get("why")), with the refused value's type in place
        // of its contents ([`redacted`]); the why as its str, absent read as None.
        for row in refused_flat.iter().map(redacted) {
            let value = format!("<{}>", row.get("type").and_then(PyJson::as_str).unwrap_or("NoneType"));
            let why = row.get("why").map_or_else(|| "None".to_owned(), val::str_py);
            lines.push(format!("  {} = {value}: {why}", row.get("key").and_then(PyJson::as_str).unwrap_or("")));
        }
    }
    CliAnswer::out(0, lines)
}

/// gen3 `_latency_lines`: each event with calls, the busiest first, with its mean wall and CPU ms.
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

/// gen3 `_clock`: `MM-DD HH:MM` in the process's local time, `?` when unknown.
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

/// A state file's whole bytes, as gen3 reads it, through fleetd-infra's no-follow open: a symlink, a FIFO, a device or a
/// directory, or a file that does not read, is none.
fn state_whole(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    // fail-open-allow: gen3 hookverbs.py:147-166 switched_files reads a record inside try/except OSError, and hooks/settings.py:142-148 refused_rows answers [] "when the file is absent or unreadable"; a file that does not read is no events / no refused rows, as gen3 answers
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut out = Vec::new();
    file.read_to_end(&mut out).ok()?;
    Some(out)
}

/// A journal's text, its last [`JOURNAL_TAIL_BYTES`] when it is longer (the line the cut splits dropped, as gen3 reads a
/// line before the tail); none when it does not read.
fn state_tail(path: &Path) -> Option<String> {
    let (raw, cut) = fleetd_infra::fs::read_no_follow(path, JOURNAL_TAIL_BYTES, true).ok()?;
    let start = if cut { raw.iter().position(|b| *b == b'\n').map_or(raw.len(), |i| i + 1) } else { 0 };
    Some(String::from_utf8_lossy(&raw[start..]).into_owned())
}

/// gen3 `switched_files`: (settings path, seats, the events whose command runs gen 1's hook wrapper, or None when
/// the file does not read) for each door switch record.
fn switched_files(artifacts: &Path) -> Vec<Switched> {
    let Ok(dir) = fs::read_dir(artifacts.join("seat-moves").join("hooks")) else {
        return Vec::new();
    };
    let mut records: Vec<PathBuf> =
        dir.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    records.sort();
    let mut out = Vec::new();
    for where_ in records {
        let Some(record) = state_whole(&where_).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
            continue;
        };
        let Some(path) = record.get("path").and_then(Value::as_str) else {
            continue;
        };
        let seats: Vec<String> = record
            .get("seats")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|s| s.as_str().map(str::to_owned).unwrap_or_else(|| s.to_string())).collect())
            .unwrap_or_default();
        let gen1 = fleetd_infra::fs::shared_target(Path::new(path))
            .ok()
            .and_then(|target| fleetd_infra::fs::read_no_follow(&target, SWITCHED_MAX_BYTES, false).ok())
            .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|doc| {
            let hooks = doc.as_object()?.get("hooks").cloned().unwrap_or(Value::Null);
            let Some(hooks) = hooks.as_object() else {
                return if hooks.is_null() { Some(Vec::new()) } else { None };
            };
            let mut events: Vec<String> = hooks
                .iter()
                .filter(|(_, groups)| {
                    groups.as_array().is_some_and(|groups| {
                        groups.iter().filter_map(Value::as_object).any(|group| {
                            group.get("hooks").and_then(Value::as_array).is_some_and(|hooks| {
                                hooks.iter().filter_map(Value::as_object).any(|hook| {
                                    hook.get("command").and_then(Value::as_str).is_some_and(runs_gen1)
                                })
                            })
                        })
                    })
                })
                .map(|(event, _)| event.clone())
                .collect();
            events.sort();
            Some(events)
        });
        out.push((path.to_owned(), seats, gen1));
    }
    out
}

/// Whether a command names gen 1's hook wrapper: `/bin/fleet-hook` not followed by a word character or a dash.
fn runs_gen1(command: &str) -> bool {
    command.match_indices(GEN1_HOOK).any(|(at, _)| {
        command[at + GEN1_HOOK.len()..].chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-'))
    })
}

/// The catalog law's refusals (fleetd-store `settings-refused.jsonl` beneath the global dir's `.state`), as gen3's
/// `_refused_flat` lists them: the journal's last [`REFUSED_SHOWN`] rows that name a key (`refused_rows(limit=50)`), each
/// (key, why) once, the first kept; none when the file is absent or does not read. Each row as the file holds it, its
/// members in their order, so a value reads as Python read it.
fn refused_rows(global_dir: &Path) -> Vec<PyJson> {
    let path = global_dir.join(".state").join(fleetd_store::settings::products::REFUSED_LEDGER);
    let Some(text) = state_whole(&path).map(|b| String::from_utf8_lossy(&b).into_owned()) else {
        return Vec::new();
    };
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

/// The client's NO ANSWER rows in the last `hours`, the rotation first, then the current file.
fn rows(state_root: &Path, hours: f64, now: f64) -> Vec<Map<String, Value>> {
    let since_ms = (now - hours * 3600.0) * 1000.0;
    let mut out = Vec::new();
    for name in [format!("{UNANSWERED}.1"), UNANSWERED.to_owned()] {
        let Some(text) = state_whole(&state_root.join(name)).map(|b| String::from_utf8_lossy(&b).into_owned()) else {
            continue;
        };
        for line in text.lines() {
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match row.get("ts").and_then(Value::as_f64) {
                Some(ts) if ts >= since_ms => out.push(row),
                _ => {}
            }
        }
    }
    out
}

/// gen3 `_why_of`: an unavailable hook's detail, a held miss's always-hold denial, else the why.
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

/// gen3 `front_windows`: each release flip the journal records (`flip-intent` or `restart-pending` to the next
/// `restart-complete`), widened, in ms; None when the journal does not read (the front evidence is unread).
fn front_windows(journal: &Path) -> Option<Vec<(f64, f64)>> {
    let raw = state_tail(journal)?;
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
    Some(out)
}

/// gen3 `classify`: each row's kind, in the rows' order (the module doc's ONE RULE).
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
    fn classify_follows_gen3s_one_rule() {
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
    fn gen1_wrapper_is_named_only_whole() {
        assert!(runs_gen1("/home/x/bin/fleet-hook PreToolUse"));
        assert!(runs_gen1("/home/x/bin/fleet-hook"));
        assert!(!runs_gen1("/home/x/bin/fleet-hooks"));
        assert!(!runs_gen1("/home/x/bin/fleet-hook-v2"));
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
}
