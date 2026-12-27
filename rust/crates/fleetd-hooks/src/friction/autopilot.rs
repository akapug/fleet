//! `--status` stays in `super::autopilot_status`; this module runs one autopilot pass over retained friction rows and
//! mood check-ins (`seat-mood.jsonl`), tends open/closed task rows against Follow (`fleetd_tasks::Tasks` when bound,
//! else `Record::open`), files/bumps/raises/comments via the bound native task door, and persists
//! `<global>/.state/friction-autopilot.json` under `<global>/.state/friction-autopilot.json.lock` when applying.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::time::{epoch_ts_f64, UtcTimestamp};
use serde_json::{json, Map, Value};

use serde::{Deserialize, Serialize};
use super::outcome::cause_ref;
use super::{
    category, excluded, json_answer, ledger_generations, load_ckpt, match_cursor,
    open_regular_stamped, read_cursor_probes, save_ckpt, token_of, CursorMatch, FileCursor,
    Settings, FRICTION_CACHE_MAX, MARK,
};

/// Native task-verb operator bound by the front composition (`task.report`, `task.comment`, `task.update`).
pub type NativeTaskOp = Arc<dyn Fn(&str, Vec<String>) -> Result<String, String> + Send + Sync>;

/// Room post operator bound by the front composition (`seat-events` machine row).
pub type RoomPoster = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// Composition seams optional to `fleet friction autopilot` (live front binds both; cold/unit callers leave them `None`).
#[derive(Clone, Default)]
pub struct FrictionSeams {
    pub task_op: Option<NativeTaskOp>,
    pub room_post: Option<RoomPoster>,
}

const REF_PREFIX: &str = "friction-cause:";
const MOOD_REF: &str = "mood:";
const GUARD_CORRECT: &str = "guard-correct";
const POSTER: &str = "system:frictionpilot";
const COMPONENT: &str = "fleet-friction";
const ACT: &str = "fix the cause this row names, then close the row with what changed";
const STATE_VERSION: i64 = 1;
const LAST_LINES_MAX: usize = 40;
const RUNG_PRECEDENT: &str = "086229e153";
const NO_SEAT_HOURS: &str =
    "a rate per wall-clock day: fleet keeps no seat-hours ledger, so a per-seat figure is a lower bound";

struct Bar {
    hits: i64,
    seats: i64,
    retry_s: i64,
    repeats_bar: i64,
    pain_seats: i64,
    pain_priority: String,
    window_s: i64,
    settle_s: i64,
    bump_every_s: i64,
    max_writes: usize,
    quiet_close_s: i64,
    cure_window_s: i64,
    observe_only_guards: BTreeSet<String>,
    project: String,
    steward_seat: String,
    room: String,
}

impl Bar {
    fn of(map: &BTreeMap<String, Value>) -> Self {
        let int = |k: &str, d: i64| {
            map.get(k)
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
                .filter(|&n| n > 0)
                .unwrap_or(d)
        };
        let text = |k: &str, d: &str| {
            map.get(k).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| d.to_owned())
        };
        let observe_only_guards: BTreeSet<String> = match map.get("frictionpilot.observe_only_guards").and_then(Value::as_array) {
            Some(arr) => arr.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            None => ["door", "argv-guard", "stop-guard", "push-tests"].into_iter().map(str::to_owned).collect(),
        };
        Self {
            hits: int("frictionpilot.hits_bar", 10),
            seats: int("frictionpilot.seats_bar", 3),
            retry_s: int("frictionpilot.retry_s", 1800),
            repeats_bar: int("frictionpilot.repeats_bar", 10),
            pain_seats: int("frictionpilot.pain_seats_bar", 3),
            pain_priority: text("frictionpilot.pain_priority", "P1"),
            window_s: int("frictionpilot.window_s", 86_400),
            settle_s: int("frictionpilot.settle_s", 172_800),
            bump_every_s: int("frictionpilot.bump_every_s", 86_400),
            max_writes: int("frictionpilot.max_writes", 5) as usize,
            quiet_close_s: int("frictionpilot.quiet_close_s", 86_400),
            cure_window_s: int("frictionpilot.cure_window_s", 172_800),
            observe_only_guards,
            project: text("frictionpilot.project", "fleet"),
            steward_seat: text("frictionpilot.steward_seat", ""),
            room: text("frictionpilot.room", "seats"),
        }
    }
}

struct State {
    last_pass: Option<f64>,
    last_lines: Option<Vec<String>>,
    causes: BTreeMap<String, Map<String, Value>>,
    owed_events: Vec<Value>,
    raw_extra: Map<String, Value>,
}

impl State {
    fn empty() -> Self {
        Self {
            last_pass: None,
            last_lines: None,
            causes: BTreeMap::new(),
            owed_events: Vec::new(),
            raw_extra: Map::new(),
        }
    }

    fn load(path: &Path) -> Self {
        let bytes = match read_regular(path) {
            Ok(b) => b,
            Err(_) => return Self::empty(),
        };
        let Ok(Value::Object(mut doc)) = fleetd_infra::json::decode::<Value>(&bytes) else {
            return Self::empty();
        };
        if doc.get("v").and_then(Value::as_i64) != Some(STATE_VERSION) {
            return Self::empty();
        }
        let last_pass = doc.remove("last_pass").and_then(|v| v.as_f64());
        let last_lines = doc.remove("last_lines").and_then(|v| {
            v.as_array().map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.contains('\n'))
                    .map(str::to_owned)
                    .collect()
            })
        });
        let causes = doc
            .remove("causes")
            .and_then(|v| v.as_object().cloned())
            .map(|m| m.into_iter().filter_map(|(k, v)| v.as_object().cloned().map(|o| (k, o))).collect())
            .unwrap_or_default();
        let owed_events = doc
            .remove("owed_events")
            .and_then(|v| v.as_array().cloned())
            .map(|a| a.into_iter().filter(Value::is_object).collect())
            .unwrap_or_default();
        doc.remove("v");
        Self { last_pass, last_lines, causes, owed_events, raw_extra: doc }
    }

    fn to_value(&self) -> Value {
        let mut doc = self.raw_extra.clone();
        doc.insert("v".into(), json!(STATE_VERSION));
        doc.insert("last_pass".into(), self.last_pass.map_or(Value::Null, |t| json!(t)));
        doc.insert("last_lines".into(), self.last_lines.as_ref().map_or(Value::Null, |l| json!(l)));
        let causes: Map<String, Value> = self.causes.iter().map(|(k, v)| (k.clone(), Value::Object(v.clone()))).collect();
        doc.insert("causes".into(), Value::Object(causes));
        doc.entry("loop_cursor").or_insert_with(|| json!({}));
        doc.entry("loop_events").or_insert_with(|| json!([]));
        doc.insert("owed_events".into(), Value::Array(self.owed_events.clone()));
        Value::Object(doc)
    }
}

/// One refusal in a cause: when, by which seat, in which folder (rawcwd), and which check (facts.checks).
#[derive(Clone, Default)]
struct Hit {
    at: f64,
    seat: String,
    lane: String,
    checks: String,
}

#[derive(Default)]
struct Cause {
    key: String,
    guard: String,
    reason: Option<String>,
    hits: Vec<Hit>,
    events: BTreeMap<String, (f64, i64)>,
    whys: Vec<(f64, String)>,
    examples: Vec<(f64, String, String)>,
}

struct Judged {
    hits: i64,
    weighted: i64,
    lines: i64,
    seats: Vec<String>,
    retried: i64,
    /// The single check with the most repeats among these hits: (check, repeats, hits), for the filed text.
    top_check: Option<(String, i64, i64)>,
    crossing: bool,
    priority: String,
    why: String,
}

fn top_check_words(j: &Judged) -> String {
    match &j.top_check {
        Some((check, repeats, hits)) => format!(" Largest single check: {check} ({repeats} of {hits})."),
        None => String::new(),
    }
}

fn names_remedy(text: &str) -> bool {
    if text.contains('`') && text.split('`').count() >= 3 {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    for pair in words.windows(2) {
        if matches!(pair[0], "fab" | "fleet") && pair[1].starts_with(|c: char| c.is_ascii_alphabetic()) {
            return true;
        }
    }
    const IMPERATIVES: [&str; 13] = [
        "run", "use", "set", "pass", "add", "paste", "spell", "rewrite", "split", "stage", "send", "move", "retry",
    ];
    words.iter().any(|w| IMPERATIVES.contains(w))
}

fn extract_tagged_tokens(text: &str, prefix: &str, max_len: usize, allow_dot_colon: bool) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let pbytes = prefix.as_bytes();
    let mut found = BTreeSet::new();
    let mut i = 0;
    while i + pbytes.len() < bytes.len() {
        if bytes[i..].starts_with(pbytes) && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let start = i + pbytes.len();
            let mut end = start;
            if bytes.get(start).is_some_and(u8::is_ascii_alphanumeric) {
                while end < bytes.len() && end - start < max_len {
                    let b = bytes[end];
                    let ok =
                        b.is_ascii_alphanumeric() || b == b'-' || (allow_dot_colon && matches!(b, b'.' | b'_' | b':'));
                    if !ok {
                        break;
                    }
                    end += 1;
                }
                let slug = &lower[start..end];
                if slug.len() >= if allow_dot_colon { 1 } else { 2 } {
                    found.insert(slug.to_owned());
                }
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    found.into_iter().collect()
}

fn event_key_of(row: &Value) -> Option<String> {
    let rung = token_of(row.get("rung"));
    let repo = token_of(row.get("repo"));
    let sha = token_of(row.get("sha"));
    if rung.is_empty() || repo.is_empty() || sha.is_empty() {
        return None;
    }
    let reason = token_of(row.get("reason"));
    let reason = if reason.is_empty() { "-" } else { reason.as_str() };
    Some(format!("{repo}|{sha}|{rung}|{reason}"))
}

fn push_key_of(row: &Value) -> Option<String> {
    row.get("push").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|p| format!("push|{p}"))
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedRefusalRow {
    at: f64,
    guard: String,
    seat: String,
    key: String,
    reason: Option<String>,
    why: Option<String>,
    event: Option<String>,
    #[serde(default)]
    lane: String,
    #[serde(default)]
    checks: String,
}

impl CachedRefusalRow {
    fn approx_bytes(&self) -> usize {
        96 + self.guard.len()
            + self.seat.len()
            + self.key.len()
            + self.reason.as_ref().map_or(0, String::len)
            + self.why.as_ref().map_or(0, String::len)
            + self.event.as_ref().map_or(0, String::len)
            + self.lane.len()
            + self.checks.len()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedAutopilotFile {
    #[serde(default)]
    version: u8,
    path: PathBuf,
    excluded: Vec<String>,
    bypass_prefix: String,
    cursor: FileCursor,
    rows: Vec<CachedRefusalRow>,
}

static AUTOPILOT_FILE_CACHE: OnceLock<Mutex<Vec<Arc<CachedAutopilotFile>>>> = OnceLock::new();

fn autopilot_cache() -> &'static Mutex<Vec<Arc<CachedAutopilotFile>>> {
    AUTOPILOT_FILE_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

#[cfg(test)]
pub(super) fn clear_cache() {
    autopilot_cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub(super) fn heap_reading() -> fleetd_infra::heap::Reading {
    fleetd_infra::heap::Reading::new("hooks.friction.autopilot_cache", "AUTOPILOT_FILE_CACHE", "capped")
        .bound(FRICTION_CACHE_MAX)
        .read(autopilot_cache(), |r, held| {
            let bytes: u64 = held
                .iter()
                .map(|e| {
                    (e.path.as_os_str().len()
                        + e.bypass_prefix.len()
                        + e.rows.iter().map(CachedRefusalRow::approx_bytes).sum::<usize>()) as u64
                })
                .sum();
            r.entries(held.len()).bytes(bytes)
        })
}

fn scan_autopilot_file(path: &Path, settings: &Settings, out: &mut Vec<CachedRefusalRow>) -> std::io::Result<()> {
    let (pre_stamp, pre_settled) = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {
            let (s, ok) = fleetd_infra::filecache::meta_stamp(&m);
            (Some(s), ok)
        }
        Ok(_) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut from_ckpt = false;
    let existing = autopilot_cache()
        .lock()
        .ok()
        .and_then(|mut held| {
            let pos = held.iter().position(|e| {
                e.path == path
                    && e.excluded == settings.exclude_project_prefixes
                    && e.bypass_prefix == settings.bypass_prefix
            })?;
            fleetd_infra::filecache::touch(&mut held, pos);
            Some(Arc::clone(held.last()?))
        })
        .or_else(|| {
            let mut loaded: CachedAutopilotFile = load_ckpt(path, "autopilot")?;
            if loaded.version != super::FRICTION_FOLD_VERSION
                || loaded.excluded != settings.exclude_project_prefixes
                || loaded.bypass_prefix != settings.bypass_prefix
            {
                return None;
            }
            loaded.path = path.to_path_buf();
            from_ckpt = true;
            Some(Arc::new(loaded))
        });
    let promote_cached = |cached: &Arc<CachedAutopilotFile>, out: &mut Vec<CachedRefusalRow>| {
        if from_ckpt {
            if let Ok(mut held) = autopilot_cache().lock() {
                fleetd_infra::filecache::hold_newest(&mut held, FRICTION_CACHE_MAX, Arc::clone(cached), |a, b| {
                    a.path == b.path && a.excluded == b.excluded && a.bypass_prefix == b.bypass_prefix
                });
            }
        }
        out.extend(cached.rows.iter().cloned());
    };
    if let (Some(stamp), true, Some(cached)) = (pre_stamp, pre_settled, existing.as_ref()) {
        if cached.cursor.stamp == stamp {
            promote_cached(cached, out);
            return Ok(());
        }
    }

    let Some((mut file, post_stamp)) = open_regular_stamped(path)? else {
        return Ok(());
    };
    let fresh = || CachedAutopilotFile {
        version: super::FRICTION_FOLD_VERSION,
        path: path.to_path_buf(),
        excluded: settings.exclude_project_prefixes.clone(),
        bypass_prefix: settings.bypass_prefix.clone(),
        cursor: FileCursor::default(),
        rows: Vec::new(),
    };
    let (mut entry, start_off) = match existing.as_ref() {
        Some(cached) => match match_cursor(&mut file, &cached.cursor, post_stamp) {
            CursorMatch::Unchanged => {
                promote_cached(cached, out);
                return Ok(());
            }
            CursorMatch::Append => ((**cached).clone(), cached.cursor.read_to),
            CursorMatch::Reset => (fresh(), 0),
        },
        None => (fresh(), 0),
    };
    file.seek(SeekFrom::Start(start_off))?;
    fleetd_infra::lines::Lines::new(&file, start_off).for_each(|line| {
        if line.terminated {
            entry.cursor.read_to = line.at.saturating_add(line.len);
        }
        if !line.terminated || line.over_long {
            return;
        }
        let Ok(row) = fleetd_infra::json::decode::<Value>(line.bytes()) else {
            return;
        };
        if excluded(&row, &settings.exclude_project_prefixes)
            || category(&row, &settings.bypass_prefix) != Some("refusal")
        {
            return;
        }
        let guard = token_of(row.get("guard"));
        let Some(at) = row
            .get("ts")
            .and_then(Value::as_str)
            .and_then(UtcTimestamp::parse_iso_utc)
            .map(UtcTimestamp::as_unix_f64)
        else {
            return;
        };
        if guard.is_empty() {
            return;
        }
        let cref = cause_ref(&row);
        let key = cref.strip_prefix(REF_PREFIX).unwrap_or(&cref).to_owned();
        let reason_tok = token_of(row.get("reason"));
        let why = row
            .get("why")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty())
            .map(str::to_owned);
        let event = event_key_of(&row).or_else(|| push_key_of(&row)).or_else(|| {
            row.get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|id| format!("row|{id}"))
        });
        let lane = row.get("rawcwd").and_then(Value::as_str).unwrap_or("").to_owned();
        let checks = row
            .get("facts")
            .and_then(|f| f.get("checks"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        entry.rows.push(CachedRefusalRow {
            at,
            guard,
            seat: token_of(row.get("seat")),
            key,
            reason: (!reason_tok.is_empty()).then_some(reason_tok),
            why,
            event,
            lane,
            checks,
        });
    })?;
    entry.cursor.stamp = post_stamp;
    if let Ok((head, tail)) = read_cursor_probes(&mut file, entry.cursor.read_to) {
        entry.cursor.head_probe = head;
        entry.cursor.tail_probe = tail;
    }
    save_ckpt(path, "autopilot", &entry.cursor, &entry);
    let entry = Arc::new(entry);
    if let Ok(mut held) = autopilot_cache().lock() {
        fleetd_infra::filecache::hold_newest(&mut held, FRICTION_CACHE_MAX, Arc::clone(&entry), |a, b| {
            a.path == b.path && a.excluded == b.excluded && a.bypass_prefix == b.bypass_prefix
        });
    }
    out.extend(entry.rows.iter().cloned());
    Ok(())
}

fn read_friction_refusals(
    global_dir: &Path,
    days: i64,
    now: f64,
    settings: &Settings,
) -> Result<Vec<CachedRefusalRow>, String> {
    let ledger = global_dir.join(".state").join("friction.jsonl");
    let mut rows = Vec::new();
    for file in ledger_generations(&ledger, Some(days), now, settings.retain_days) {
        scan_autopilot_file(&file, settings, &mut rows)
            .map_err(|e| format!("unreadable: {}", fleetd_infra::unit_census::io_class(&e)))?;
    }
    Ok(rows)
}

fn read_checkins(global_dir: &Path) -> Result<Vec<Value>, String> {
    use fleetd_infra::filecache::{AppendLogCache, FileStamp};
    static CHECKINS_CACHE: OnceLock<AppendLogCache<Vec<Value>>> = OnceLock::new();
    let cache = CHECKINS_CACHE.get_or_init(|| AppendLogCache::new(16));
    let mut out = Vec::new();
    let prev = global_dir.join(".state/seat-mood.jsonl.1");
    let live = global_dir.join(".state/seat-mood.jsonl");
    for path in [prev, live] {
        if let Some(rows) = cache.settled_hit(&path) {
            out.extend(rows);
            continue;
        }
        let mut fh = match fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("unreadable: {}", fleetd_infra::unit_census::io_class(&e))),
        };
        let meta = fh.metadata().map_err(|e| format!("unreadable: {}", fleetd_infra::unit_census::io_class(&e)))?;
        if !meta.is_file() {
            return Err("unreadable: InvalidInput".to_owned());
        }
        let post_stamp = FileStamp::from_meta(&meta);
        let (mut rows, mut read_to) = match cache.resume_or_hit(&path, &mut fh, post_stamp) {
            Ok(rows) => {
                out.extend(rows);
                continue;
            }
            Err(resume) => resume,
        };
        fh.seek(SeekFrom::Start(read_to))
            .map_err(|e| format!("unreadable: {}", fleetd_infra::unit_census::io_class(&e)))?;
        fleetd_infra::lines::Lines::new(&fh, read_to)
            .for_each(|line| {
                if !line.terminated {
                    return;
                }
                read_to = line.at.saturating_add(line.len);
                if line.over_long {
                    return;
                }
                if let Ok(row) = fleetd_infra::json::decode::<Value>(line.bytes()) {
                    rows.push(row);
                }
            })
            .map_err(|e| format!("unreadable: {}", fleetd_infra::unit_census::io_class(&e)))?;
        cache.store(&path, &mut fh, post_stamp, read_to, rows.clone());
        out.extend(rows);
    }
    Ok(out)
}

fn load_follow_tasks(global_dir: &Path, tasks: Option<&fleetd_tasks::Tasks>) -> Result<BTreeMap<String, Value>, String> {
    let own;
    let tasks = match tasks.filter(|t| t.root() == global_dir) {
        Some(tasks) => tasks,
        None => {
            own = fleetd_tasks::Tasks::open(global_dir);
            &own
        }
    };
    let rows = tasks
        .native_rows_where(fleetd_tasks::NativeOnly::FrictionAutopilot, |_| true)
        .map_err(|e| format!("the native task record would not read ({e})"))?;
    let mut out = BTreeMap::new();
    for row in rows.iter().filter_map(Value::as_object).map(fleetd_tasks::union::task_row) {
        if let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_owned) {
            out.insert(id, Value::Object(row));
        }
    }
    Ok(out)
}

fn task_is_closed(task: &Value) -> bool {
    task.get("status").and_then(Value::as_str) == Some("closed")
        || task.as_object().is_some_and(|o| o.get("state").is_some() && fleetd_tasks::record::closed(o))
}

fn task_is_open(task: &Value) -> bool {
    if let Some(st) = task.get("status").and_then(Value::as_str) {
        return matches!(st, "open" | "in_progress" | "in-progress" | "blocked" | "review");
    }
    task.as_object().is_some_and(|o| o.get("state").is_some() && !fleetd_tasks::record::closed(o))
}

fn closed_of(task: &Value) -> (Option<f64>, String) {
    let Some(obj) = task.as_object() else {
        return (None, String::new());
    };
    let closed = obj.get("closed").and_then(Value::as_object);
    let at = obj
        .get("closed_at")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64))
        })
        .or_else(|| closed.and_then(|c| c.get("at")).and_then(Value::as_f64));
    let why = obj
        .get("closed_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| closed.and_then(|c| c.get("why")).and_then(Value::as_str))
        .unwrap_or("");
    (at, why.to_owned())
}

fn collect_causes(rows: &[CachedRefusalRow], checkins: &[Value], now: f64, bar: &Bar) -> BTreeMap<String, Cause> {
    let mut out: BTreeMap<String, Cause> = BTreeMap::new();
    for r in rows {
        if r.at > now || bar.observe_only_guards.contains(&r.guard) {
            continue;
        }
        let cause = out.entry(r.key.clone()).or_insert_with(|| Cause {
            key: r.key.clone(),
            guard: r.guard.clone(),
            reason: r.reason.clone(),
            ..Cause::default()
        });
        if let Some(why) = r.why.as_deref() {
            cause.whys.push((r.at, why.to_owned()));
        }
        let event = r.event.clone().unwrap_or_else(|| format!("row|{}", cause.events.len()));
        match cause.events.get_mut(&event) {
            Some((earliest, lines)) => {
                *lines += 1;
                *earliest = earliest.min(r.at);
            }
            None => {
                cause.events.insert(event, (r.at, 1));
                cause.hits.push(Hit { at: r.at, seat: r.seat.clone(), lane: r.lane.clone(), checks: r.checks.clone() });
            }
        }
    }
    let window_s = bar.window_s as f64;
    for r in checkins {
        let seat = token_of(r.get("seat"));
        let at = r
            .get("ts")
            .and_then(Value::as_str)
            .and_then(UtcTimestamp::parse_iso_utc)
            .map(UtcTimestamp::as_unix_f64)
            .or_else(|| r.get("at").and_then(Value::as_f64));
        let Some(at) = at else { continue };
        if seat.is_empty() || !(now - window_s < at && at <= now) || r.get("kind").and_then(Value::as_str) == Some("kudos") {
            continue;
        }
        let blocker = r.get("blocker").and_then(Value::as_str).unwrap_or("");
        let why = r.get("why").and_then(Value::as_str).unwrap_or("");
        let pains = extract_tagged_tokens(blocker, "pain:", 48, false);
        for slug in &pains {
            let key = format!("pain|{slug}");
            let cause = out.entry(key.clone()).or_insert_with(|| Cause {
                key,
                guard: "pain".to_owned(),
                reason: Some(slug.clone()),
                ..Cause::default()
            });
            cause.hits.push(Hit { at, seat: seat.clone(), ..Hit::default() });
            let snippet: String = blocker.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
            cause.examples.push((at, seat.clone(), snippet));
        }
        let combined = format!("{blocker} {why}");
        let mut names = extract_tagged_tokens(&combined, "guard:", 64, true);
        // `guard:none` is a brief's answer that no test covers it, quoted; no guard has that name.
        names.retain(|name| name != "none");
        if !pains.is_empty() && names.is_empty() {
            continue;
        }
        let guard = if names.len() == 1 { names[0].clone() } else { "checkin".to_owned() };
        let candidates: Vec<String> = out.iter().filter(|(_, c)| c.guard == guard).map(|(k, _)| k.clone()).collect();
        let key = if names.len() == 1 && candidates.len() == 1 {
            candidates[0].clone()
        } else {
            format!("checkin|{}", if names.len() == 1 { guard.as_str() } else { "unkeyed" })
        };
        let cause = out.entry(key.clone()).or_insert_with(|| Cause {
            key,
            guard,
            reason: None,
            ..Cause::default()
        });
        cause.hits.push(Hit { at, seat, ..Hit::default() });
    }
    for cause in out.values_mut() {
        cause.hits.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
    }
    out
}

fn judge_cause(cause: Option<&Cause>, now: f64, bar: &Bar) -> Judged {
    let window_s = bar.window_s as f64;
    let hits: Vec<&Hit> = cause
        .map(|c| c.hits.iter().filter(|h| now - window_s < h.at && h.at <= now).collect())
        .unwrap_or_default();
    let seats: Vec<String> = hits
        .iter()
        .filter(|h| !h.seat.is_empty())
        .map(|h| h.seat.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // The key of a repeat is seat, cause (this map), the folder of the refusal and facts.checks when the row holds them;
    // a row without them has empty strings and counts as it did before (seat and cause alone).
    let mut last: BTreeMap<(&str, &str, &str), f64> = BTreeMap::new();
    let mut retried = 0_i64;
    let mut per_check: BTreeMap<&str, (i64, i64)> = BTreeMap::new();
    for h in &hits {
        let repeated = if !h.seat.is_empty() {
            let k = (h.seat.as_str(), h.lane.as_str(), h.checks.as_str());
            let was = last.get(&k).is_some_and(|prev| h.at - prev <= bar.retry_s as f64);
            last.insert(k, h.at);
            was
        } else {
            false
        };
        if repeated {
            retried += 1;
        }
        if !h.checks.is_empty() {
            let e = per_check.entry(h.checks.as_str()).or_insert((0, 0));
            e.1 += 1;
            if repeated {
                e.0 += 1;
            }
        }
    }
    let top_check = per_check
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then(a.0.cmp(b.0)))
        .filter(|(_, (repeats, _))| *repeats > 0)
        .map(|(check, (repeats, hits))| ((*check).to_owned(), *repeats, *hits));
    let key = cause.map_or("", |c| c.key.as_str());
    let reason = cause.and_then(|c| c.reason.as_deref()).unwrap_or("").to_ascii_lowercase();
    let lines = cause
        .filter(|c| !c.events.is_empty())
        .map(|c| {
            c.events
                .values()
                .filter(|(at, _)| now - window_s < *at && *at <= now)
                .map(|(_, n)| *n)
                .sum::<i64>()
        })
        .unwrap_or(hits.len() as i64);
    let mut why = Vec::new();
    if matches!(reason.as_str(), "pre-push" | "pre-merge-commit") {
        why.push(format!("it refuses {reason}, which a lane needs on its way to a land"));
    }
    let pain = key.starts_with("pain|");
    let repeated = retried > 0;
    if repeated {
        why.push(format!("{retried} repeat(s) by a seat inside {} min", bar.retry_s / 60));
    }
    let remedy_less = cause
        .map(|c| {
            c.whys
                .iter()
                .filter(|(at, text)| now - window_s < *at && *at <= now && !names_remedy(text))
                .count() as i64
        })
        .unwrap_or(0);
    if remedy_less > 0 {
        why.push(format!("{remedy_less} refusal(s) named no remedy"));
    }
    let hit_count = hits.len() as i64;
    if pain {
        return Judged {
            hits: hit_count,
            weighted: hit_count,
            lines,
            seats: seats.clone(),
            retried,
            top_check: None,
            crossing: seats.len() as i64 >= bar.pain_seats,
            priority: bar.pain_priority.clone(),
            why: format!("{} seats named it in check-ins", seats.len()),
        };
    }
    let once = seats.len() as i64 >= bar.seats && why.is_empty();
    let p0_repeats = match &top_check {
        Some((_, repeats, hits)) => *repeats >= bar.repeats_bar && *repeats * 2 >= *hits,
        None => retried >= bar.repeats_bar,
    };
    Judged {
        hits: hit_count,
        weighted: hit_count,
        lines,
        seats: seats.clone(),
        retried,
        top_check,
        crossing: !key.starts_with("checkin|") && (hit_count >= bar.hits || seats.len() as i64 >= bar.seats),
        priority: if p0_repeats || remedy_less > 0 { "P0".to_owned() } else { "P1".to_owned() },
        why: if once {
            format!("{} seats met it, none twice within {} min", seats.len(), bar.retry_s / 60)
        } else {
            why.join("; ")
        },
    }
}

fn hit_rate(cause: Option<&Cause>, lo: f64, hi: f64) -> f64 {
    let n = cause.map(|c| c.hits.iter().filter(|h| lo <= h.at && h.at < hi).count()).unwrap_or(0);
    ((n as f64) * 86_400.0 / (hi - lo).max(1.0) * 100.0).round() / 100.0
}

fn ladder_line(cause: &Cause) -> String {
    let reason = cause.reason.as_deref().unwrap_or("");
    let (letter, ask) = if cause.guard == "argv-guard" && reason.contains("bg-deadline") {
        (
            "a",
            format!(
                "the door does the right thing itself: argv-guard rewrites the call to `timeout <bgdeadline.max_wait_s> bash -c '...'` under bgdeadline.auto_deadline and admits it only after every rung judges the rewrite (the owner's precedent, {RUNG_PRECEDENT})"
            ),
        )
    } else if !cause.guard.is_empty() && !matches!(cause.guard.as_str(), "loop" | "pain" | "checkin") {
        ("b", format!("the refusal names the exact rewrite: {}'s refusal line must carry the command that works", cause.guard))
    } else {
        (
            "c",
            "an act-bound whisper on the command shape: `fleet reflex add <id> | <steer> --signal act --verb \"<fleet verb>\"`, said at the act and once per context. It arrives with the call's result, so it cannot preempt a refusal, and a shape that is not a fleet verb has no route to bind".to_owned(),
        )
    };
    format!(
        "LADDER RUNG ASKED ({letter}): {ask}. The owner's ladder (2026-10-29), in order: (a) the door does the right thing itself, like the bg-deadline owning-timeout rewrite {RUNG_PRECEDENT}; (b) else the refusal names the exact rewrite; (c) else an act-bound whisper (`fleet reflex add ... --signal act --verb \"<fleet verb>\"`) on the command shape."
    )
}

fn cause_title(cause: &Cause) -> String {
    if cause.key.starts_with("pain|") {
        format!("seat pain: {} (named by seats in mood check-ins)", cause.reason.as_deref().unwrap_or(""))
    } else if cause.key.starts_with("loop|") {
        format!("loop: {} keeps recurring", cause.reason.as_deref().unwrap_or(""))
    } else {
        format!("fleet friction: {} keeps refusing ({})", cause.guard, cause.reason.as_deref().unwrap_or("no reason recorded"))
    }
}

fn cause_note(cause: &Cause, j: &Judged, now: f64, bar: &Bar) -> String {
    if cause.key.starts_with("pain|") {
        let mut newest = cause.examples.clone();
        newest.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let said = newest
            .iter()
            .take(5)
            .map(|(_, seat, text)| format!("{seat}: \"{text}\""))
            .collect::<Vec<_>>()
            .join(" ");
        return format!(
            "Filed by fleet's friction autopilot (fleet friction autopilot): {} seat(s) named pain:{} in mood check-ins in the 24h before {} ({} check-ins). The seats named this cause themselves; nothing here was inferred from prose. What they said: {said} {} Fix the cause, then the autopilot reads whether seats stop naming it.",
            j.seats.len(),
            cause.reason.as_deref().unwrap_or(""),
            epoch_ts_f64(now),
            j.hits,
            ladder_line(cause)
        );
    }
    let why_part = if j.why.is_empty() { String::new() } else { format!(" {}: {}.", j.priority, j.why) };
    format!(
        "Filed by fleet's friction autopilot (fleet friction autopilot): cause {} crossed its bar at {} with {} signals (weighted {}, {} ledger rows) by {} seat(s) in the last 24h, {} of them a seat meeting it again within {} min.{}{why_part} The friction ledger records a refusal and cannot tell what the seat did next; all outcomes stay UNKNOWN until independent evidence names each refusal. A cause row's closure does not prove individual outcomes. Fix the cause. {} When this row closes the autopilot records the hit rate, and if the rate has not fallen {} h later the cause gets a new row citing this one. If this is a guard correctly stopping mistakes, close this row with a reason that starts '{GUARD_CORRECT}:' and the cause is retired. Refusals: `fleet friction --seat`.",
        cause.key,
        epoch_ts_f64(now),
        j.hits,
        j.weighted,
        j.lines,
        j.seats.len(),
        j.retried,
        bar.retry_s / 60,
        top_check_words(j),
        ladder_line(cause),
        bar.settle_s / 3600
    )
}

fn cause_body(cause: &Cause, j: &Judged, tid: &str) -> String {
    if cause.key.starts_with("pain|") {
        return format!(
            "seat pain: {} named by {} seat(s) in mood check-ins in 24h. Filed {} {tid}.",
            cause.reason.as_deref().unwrap_or(""),
            j.seats.len(),
            j.priority
        );
    }
    let why = if j.why.is_empty() { String::new() } else { format!(" ({})", j.why) };
    format!(
        "fleet friction: {} recurs ({}): {} signals (weighted {}, {} ledger rows) by {} seat(s) in 24h. Filed {} {tid}{why}.",
        cause.guard,
        cause.reason.as_deref().unwrap_or("no reason"),
        j.hits,
        j.weighted,
        j.lines,
        j.seats.len(),
        j.priority
    )
}

fn extract_row_id(out: &str) -> Option<String> {
    out.split(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | '.' | ';' | ')'))
        .find_map(|tok| {
            let tok = tok.trim_start_matches('(');
            let (prefix, num) = tok.split_once('/')?;
            let valid_prefix = !prefix.is_empty()
                && prefix.len() <= 32
                && prefix.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
                && prefix.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            let valid_num = !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit());
            (valid_prefix && valid_num).then(|| tok.to_owned())
        })
}

fn causes_since(state: &State, now: f64, bar: &Bar) -> f64 {
    let mut since_at = now - bar.window_s.max(bar.settle_s).max(bar.cure_window_s).max(bar.quiet_close_s) as f64;
    for e in state.causes.values() {
        let status = e.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "closed" {
            if let Some(at) = e.get("closed_at").and_then(Value::as_f64) {
                since_at = since_at.min(at);
            }
        } else if status == "open" {
            for k in ["bumped_at", "filed_at"] {
                if let Some(at) = e.get(k).and_then(Value::as_f64).filter(|&v| v > 0.0) {
                    since_at = since_at.min(at);
                }
            }
        }
    }
    since_at
}

struct Pass<'a> {
    causes: BTreeMap<String, Cause>,
    now: f64,
    apply: bool,
    bar: &'a Bar,
    global_dir: &'a Path,
    tasks: Option<&'a fleetd_tasks::Tasks>,
    task_op: Option<&'a NativeTaskOp>,
    writes: usize,
    events: Vec<Value>,
    tasks_snap: Option<BTreeMap<String, Value>>,
    rep: Map<String, Value>,
}

impl<'a> Pass<'a> {
    fn new(
        causes: BTreeMap<String, Cause>,
        now: f64,
        apply: bool,
        bar: &'a Bar,
        global_dir: &'a Path,
        tasks: Option<&'a fleetd_tasks::Tasks>,
        task_op: Option<&'a NativeTaskOp>,
    ) -> Self {
        let mut rep = Map::new();
        rep.insert("dry_run".into(), json!(!apply));
        rep.insert("unreadable".into(), Value::Null);
        rep.insert("owed".into(), json!(0));
        rep.insert("problems".into(), json!([]));
        rep.insert("causes".into(), json!([]));
        rep.insert("met".into(), json!(0));
        for k in [
            "filed", "adopted", "bumped", "raised", "raise_owed", "closed", "reopened", "cured", "quieted",
            "retired", "cure_commented", "cure_failed",
        ] {
            rep.insert(k.into(), json!([]));
        }
        Self { causes, now, apply, bar, global_dir, tasks, task_op, writes: 0, events: Vec::new(), tasks_snap: None, rep }
    }

    fn push_rep(&mut self, key: &str, item: Value) {
        if let Some(arr) = self.rep.get_mut(key).and_then(Value::as_array_mut) {
            arr.push(item);
        }
    }

    fn push_problem(&mut self, msg: String) {
        self.push_rep("problems", Value::String(msg));
    }

    fn rows(&mut self) -> Result<&BTreeMap<String, Value>, String> {
        if self.tasks_snap.is_none() {
            self.tasks_snap = Some(load_follow_tasks(self.global_dir, self.tasks)?);
        }
        Ok(self.tasks_snap.as_ref().expect("populated above"))
    }

    fn room(&mut self, n: usize) -> bool {
        if self.writes + n > self.bar.max_writes {
            let cur = self.rep.get("owed").and_then(Value::as_i64).unwrap_or(0);
            self.rep.insert("owed".into(), json!(cur + 1));
            return false;
        }
        self.writes += n;
        true
    }

    fn call_task(&self, verb: &str, args: Vec<String>) -> Result<String, String> {
        let Some(op) = self.task_op else {
            return Err(format!("task.{verb} is not in 0.1 yet: no native task port is bound"));
        };
        op(verb, args)
    }

    fn report_task(
        &self,
        key: &str,
        title: &str,
        note: &str,
        history: &[String],
        priority: &str,
        leg: &str,
    ) -> Result<(String, &'static str), String> {
        if !self.apply {
            return Ok(("(new)".to_owned(), "created"));
        }
        let cause_ref = format!("{REF_PREFIX}{key}");
        let mut refs: Vec<String> = history.to_vec();
        let mut kind = None;
        if let Some(slug) = key.strip_prefix("pain|") {
            refs.push(format!("{MOOD_REF}{slug}"));
            kind = Some("mood");
        }
        let owner = Some(steward(self.global_dir, self.bar, key, self.causes.get(key))).filter(|s| !s.is_empty());
        let payload = json!({
            "cause": cause_ref,
            "kind": kind,
            "leg": leg,
            "note": note,
            "owner": owner,
            "priority": priority,
            "project": self.bar.project,
            "refs": refs,
            "source": POSTER,
            "title": title,
        });
        let digest = sha256_hex(dumps_value(&payload, None, true).as_bytes());
        let event_id = format!("frictionpilot:{leg}:{key}:{digest}");
        let mut args = vec![
            "--producer".to_owned(),
            "--cause".to_owned(),
            cause_ref,
            "--event-id".to_owned(),
            event_id,
            "--note".to_owned(),
            note.to_owned(),
            "--priority".to_owned(),
            priority.to_owned(),
            "--project".to_owned(),
            self.bar.project.clone(),
            "--act".to_owned(),
            ACT.to_owned(),
            "--recheck".to_owned(),
            format!("{}s", self.bar.bump_every_s),
        ];
        for r in &refs {
            args.push("--ref".to_owned());
            args.push(r.clone());
        }
        if let Some(k) = kind {
            args.push("--kind".to_owned());
            args.push(k.to_owned());
        }
        if let Some(o) = owner {
            args.push("--owner".to_owned());
            args.push(o.to_owned());
        }
        args.push("--".to_owned());
        args.push(title.to_owned());
        let out = self.call_task("report", args)?;
        let id = extract_row_id(&out)
            .ok_or_else(|| format!("the report door named no row: {}", out.trim().chars().take(200).collect::<String>()))?;
        let outcome = if out.contains("filed ") {
            "created"
        } else if out.contains("counted on") {
            "counted"
        } else {
            "replayed"
        };
        Ok((id, outcome))
    }

    fn comment_task(&self, tid: &str, kind: &str, text: &str) -> Result<(), String> {
        if !self.apply {
            return Ok(());
        }
        self.call_task("comment", vec![tid.to_owned(), format!("{MARK} {kind}] {text}")]).map(|_| ())
    }

    fn push_event(&mut self, key: &str, kind: &str, ident: &str, body: String) {
        let steward = steward(self.global_dir, self.bar, key, self.causes.get(key));
        self.events.push(json!({
            "component": COMPONENT,
            "key": key,
            "kind": kind,
            "ident": ident,
            "body": body,
            "steward": steward,
            "more": Value::Null,
            "project": Value::Null,
            "push": false,
            "title": "fleet",
            "head": "",
            "unaddressed": false,
        }));
    }

    fn step(&mut self, state: &mut State) {
        let existing_keys: Vec<String> = state.causes.keys().cloned().collect();
        for key in existing_keys {
            let (status, row_id) = match state.causes.get(&key) {
                Some(e) => (
                    e.get("status").and_then(Value::as_str).unwrap_or("").to_owned(),
                    e.get("row").and_then(Value::as_str).map(str::to_owned),
                ),
                None => continue,
            };
            if matches!(status.as_str(), "open" | "closed") && row_id.is_some() {
                if let Err(why) = self.tend(&key, state) {
                    self.push_problem(why);
                    return;
                }
            }
        }
        let mut due: Vec<(bool, i64, String, Judged)> = Vec::new();
        for key in self.causes.keys() {
            if let Some(e) = state.causes.get(key) {
                if matches!(e.get("status").and_then(Value::as_str), Some("open" | "closed" | "retired")) {
                    continue;
                }
            }
            let j = judge_cause(self.causes.get(key), self.now, self.bar);
            if j.crossing {
                due.push((j.priority != "P0", -j.hits, key.clone(), j));
            }
        }
        if !due.is_empty() {
            due.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            let rows = match self.rows() {
                Ok(r) => r.clone(),
                Err(why) => {
                    self.push_problem(why);
                    return;
                }
            };
            let refs_open = open_refs(&rows, &self.bar.project);
            let refs_cured = recent_cures(&rows, &self.bar.project, self.now, self.bar.cure_window_s as f64);
            for (_, _, key, j) in due {
                let existing = state.causes.get(&key).cloned();
                if let Some(updated) = self.file(&key, existing, &j, &refs_open, &refs_cured) {
                    state.causes.insert(key, updated);
                }
            }
        }
        let mut met: Vec<(Judged, String)> = self
            .causes
            .keys()
            .map(|k| (judge_cause(self.causes.get(k), self.now, self.bar), k.clone()))
            .filter(|(j, _)| j.hits > 0)
            .collect();
        met.sort_by(|a, b| b.0.hits.cmp(&a.0.hits).then(a.1.cmp(&b.1)));
        self.rep.insert("met".into(), json!(met.len()));
        for (j, key) in met.into_iter().take(10) {
            let row = state.causes.get(&key).and_then(|e| e.get("row")).cloned().unwrap_or(Value::Null);
            self.push_rep(
                "causes",
                json!({
                    "key": key,
                    "hits": j.hits,
                    "seats": j.seats.len(),
                    "retried": j.retried,
                    "crossing": j.crossing,
                    "priority": j.priority,
                    "row": row,
                }),
            );
        }
    }

    fn tend(&mut self, key: &str, state: &mut State) -> Result<(), String> {
        let mut e = state.causes.get(key).cloned().unwrap_or_default();
        let tid = e.get("row").and_then(Value::as_str).unwrap_or("").to_owned();
        let row = self.rows()?.get(&tid).cloned();
        let Some(row) = row else {
            self.push_problem(format!("{key}: its row {tid} is not in the task ledger; the next crossing files a new one"));
            e.insert("row".into(), Value::Null);
            e.insert("status".into(), json!("cured"));
            state.causes.insert(key.to_owned(), e);
            return Ok(());
        };
        let status = e.get("status").and_then(Value::as_str).unwrap_or("").to_owned();
        if status == "open" && task_is_closed(&row) {
            let reason = closed_of(&row).1.trim().to_ascii_lowercase();
            if reason.starts_with(GUARD_CORRECT) {
                e.insert("status".into(), json!("retired"));
                e.insert("retired_at".into(), json!(self.now));
                self.push_rep("retired", json!({"key": key, "row": tid}));
            } else {
                let before = hit_rate(self.causes.get(key), self.now - self.bar.settle_s as f64, self.now);
                e.insert("status".into(), json!("closed"));
                e.insert("closed_at".into(), json!(self.now));
                e.insert("rate_before".into(), json!(before));
                self.push_rep("closed", json!({"key": key, "row": tid, "rate_before": before}));
            }
            state.causes.insert(key.to_owned(), e);
            return Ok(());
        }
        if status == "closed" {
            let closed_at = e.get("closed_at").and_then(Value::as_f64).unwrap_or(self.now);
            if self.now < closed_at + self.bar.settle_s as f64 {
                return Ok(());
            }
            let before = e.get("rate_before").and_then(Value::as_f64).unwrap_or(0.0);
            let after = hit_rate(self.causes.get(key), closed_at, closed_at + self.bar.settle_s as f64);
            if after > 0.0 && after >= before {
                if self.room(2) {
                    if let Some(cause) = self.causes.get(key) {
                        let mut history = history_of(&e);
                        history.push(tid.clone());
                        let prio = e.get("priority").and_then(Value::as_str).unwrap_or("P1").to_owned();
                        let mut j = judge_cause(Some(cause), self.now, self.bar);
                        j.priority = prio.clone();
                        let hours = self.bar.settle_s / 3600;
                        let rates = format!(
                            "{before:.1} signals a day in the {hours} h before {tid} closed, {after:.1} in the {hours} h after"
                        );
                        let title = cause_title(cause);
                        let note = format!("The fix did not lower the hit rate: {rates}. {}", cause_note(cause, &j, self.now, self.bar));
                        let guard_name = cause.guard.clone();
                        let reason_name = cause.reason.clone().unwrap_or_default();
                        match self.report_task(key, &title, &note, &history, &prio, "reopen") {
                            Ok((new_id, _)) => {
                                let _ = self.comment_task(
                                    &tid,
                                    "cure not measured",
                                    &format!("The hit rate did not fall after this row closed ({rates}), so the cause has a new row: {new_id}."),
                                );
                                e.insert("history".into(), json!(history));
                                e.insert("closed_at".into(), Value::Null);
                                e.insert("rate_before".into(), Value::Null);
                                stamp_open_entry(&mut e, &new_id, &j, self.now);
                                self.push_rep("reopened", json!({"key": key, "row": new_id, "was": tid, "rate_before": before, "rate_after": after}));
                                let msg = if key.starts_with("pain|") {
                                    format!("seat pain: {reason_name} is still named after {tid} closed ({rates}). New row {new_id}.")
                                } else {
                                    format!("fleet friction: {guard_name} keeps refusing after {tid} closed ({rates}). New row {new_id}.")
                                };
                                self.push_event(key, "reopened", &new_id, msg);
                            }
                            Err(err) => self.push_problem(format!("{key}: not refiled: {err}")),
                        }
                    }
                }
            } else {
                let mut history = history_of(&e);
                history.push(tid.clone());
                e.insert("status".into(), json!("cured"));
                e.insert("cured_at".into(), json!(self.now));
                e.insert("rate_after".into(), json!(after));
                e.insert("history".into(), json!(history));
                self.push_rep("cured", json!({"key": key, "row": tid, "rate_before": before, "rate_after": after}));
            }
            state.causes.insert(key.to_owned(), e);
            return Ok(());
        }
        let j = judge_cause(self.causes.get(key), self.now, self.bar);
        if let Some(last_at) = self
            .causes
            .get(key)
            .and_then(|c| c.hits.iter().filter(|h| h.at <= self.now).map(|h| h.at).reduce(f64::max))
        {
            let prev = e.get("last_hit_at").and_then(Value::as_f64).unwrap_or(0.0);
            e.insert("last_hit_at".into(), json!(last_at.max(prev)));
        }
        e.insert("hits".into(), json!(j.hits));
        e.insert("seats".into(), json!(j.seats.len()));
        e.insert("reads".into(), if j.hits > 0 { json!(j.priority) } else { Value::Null });
        if j.hits == 0 || j.priority != "P0" {
            e.insert("owed_raise".into(), Value::Null);
        }
        let since_quiet = e
            .get("last_hit_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(e.get("filed_at").and_then(Value::as_f64).unwrap_or(0.0));
        if since_quiet > 0.0 && self.now - since_quiet >= self.bar.quiet_close_s as f64 {
            let before = hit_rate(self.causes.get(key), self.now - self.bar.settle_s as f64, self.now);
            let mut history = history_of(&e);
            history.push(tid.clone());
            e.insert("status".into(), json!("cured"));
            e.insert("cured_at".into(), json!(self.now));
            e.insert("cured_by".into(), json!("quiet"));
            e.insert("rate_before".into(), json!(before));
            e.insert("rate_after".into(), json!(0.0));
            e.insert("owed_raise".into(), Value::Null);
            e.insert("reads".into(), Value::Null);
            e.insert("history".into(), json!(history));
            let quiet_h = ((self.bar.quiet_close_s as f64 / 3600.0) * 10.0).round() / 10.0;
            self.push_rep("quieted", json!({"key": key, "row": tid, "quiet_h": quiet_h, "rate_before": before}));
            state.causes.insert(key.to_owned(), e);
            return Ok(());
        }
        if j.priority == "P0"
            && row.get("priority").and_then(Value::as_str) != Some("P0")
            && e.get("priority").and_then(Value::as_str) != Some("P0")
            && j.hits > 0
            && e.get("owed_raise").and_then(Value::as_str) != Some("P0")
        {
            self.raise_p0(key, &mut e, &j, &row, &tid);
        }
        self.bump(key, &mut e, &j, &tid);
        state.causes.insert(key.to_owned(), e);
        Ok(())
    }

    fn raise_p0(&mut self, key: &str, e: &mut Map<String, Value>, j: &Judged, row: &Value, tid: &str) {
        let refused = if self.apply && self.room(2) {
            match self.call_task("update", vec![tid.to_owned(), "--priority".to_owned(), "P0".to_owned()]) {
                Ok(_) => {
                    let was = row.get("priority").and_then(Value::as_str).unwrap_or("unranked");
                    if let Err(cerr) = self.comment_task(
                        tid,
                        "raised",
                        &format!(
                            "Raised from {was} to P0 by {POSTER}: this cause now reads P0 ({}), {} signals by {} seat(s) in the last 24h.",
                            j.why,
                            j.hits,
                            j.seats.len()
                        ),
                    ) {
                        self.push_problem(format!("{key}: {cerr}"));
                    }
                    e.insert("priority".into(), json!("P0"));
                    e.insert("owed_raise".into(), Value::Null);
                    self.push_rep("raised", json!({"key": key, "row": tid, "why": j.why, "by": POSTER}));
                    self.push_event(key, "raised", &format!("{tid}:P0"), format!("fleet friction: {tid} raised to P0 by {POSTER}: {}.", j.why));
                    return;
                }
                Err(err) => err,
            }
        } else if !self.apply {
            "a dry run writes nothing".to_owned()
        } else {
            return;
        };
        if let Err(err) = self.comment_task(
            tid,
            "raise owed",
            &format!(
                "This cause now reads P0 ({}): {} signals by {} seat(s) in the last 24h. fleet's own raise is refused ({refused}), so a seat applies it: `fab task update {tid} --priority P0`.",
                j.why,
                j.hits,
                j.seats.len()
            ),
        ) {
            self.push_problem(format!("{key}: {err}"));
            return;
        }
        e.insert("owed_raise".into(), json!("P0"));
        self.push_rep("raise_owed", json!({"key": key, "row": tid, "why": j.why}));
        self.push_event(key, "raise-owed", &format!("{tid}:P0"), format!("fleet friction: {tid} now reads P0 ({}). Raise it: `fab task update {tid} --priority P0`.", j.why));
    }

    fn bump(&mut self, key: &str, e: &mut Map<String, Value>, j: &Judged, tid: &str) {
        let since = e
            .get("bumped_at")
            .and_then(Value::as_f64)
            .or_else(|| e.get("filed_at").and_then(Value::as_f64))
            .unwrap_or(0.0);
        let new = self
            .causes
            .get(key)
            .map(|c| c.hits.iter().filter(|h| since < h.at && h.at <= self.now).count())
            .unwrap_or(0);
        if new == 0 || self.now - since < self.bar.bump_every_s as f64 || !self.room(1) {
            return;
        }
        let Some(cause) = self.causes.get(key) else { return };
        let note = format!(
            "{new} more signals since {}: {} in the last 24h by {} seat(s), {} of them a seat meeting it again within {} min.{}",
            epoch_ts_f64(since),
            j.hits,
            j.seats.len(),
            j.retried,
            self.bar.retry_s / 60,
            top_check_words(j)
        );
        let prio = e.get("priority").and_then(Value::as_str).unwrap_or(&j.priority).to_owned();
        let history = history_of(e);
        match self.report_task(key, &format!("{MARK} count] {}", cause_title(cause)), &note, &history, &prio, "bump") {
            Ok((id, outcome)) => {
                let row_id = if self.apply { id } else { tid.to_owned() };
                e.insert("row".into(), json!(row_id));
                e.insert("bumped_at".into(), json!(self.now));
                self.push_rep("bumped", json!({"key": key, "row": row_id, "new": new, "outcome": outcome}));
            }
            Err(err) => self.push_problem(format!("{key}: {err}")),
        }
    }

    fn file(
        &mut self,
        key: &str,
        existing: Option<Map<String, Value>>,
        j: &Judged,
        refs_open: &BTreeMap<String, String>,
        refs_cured: &BTreeMap<String, (String, f64)>,
    ) -> Option<Map<String, Value>> {
        if let Some(tid) = refs_open.get(key) {
            self.push_rep("adopted", json!({"key": key, "row": tid}));
            let mut e = existing.unwrap_or_default();
            stamp_open_entry(&mut e, tid, j, self.now);
            return Some(e);
        }
        if let Some((tid, closed_at)) = refs_cured.get(key) {
            let last = existing.as_ref().and_then(|e| e.get("cured_commented_at")).and_then(Value::as_f64);
            if last.is_some_and(|l| self.now - l < self.bar.bump_every_s as f64) {
                return None;
            }
            let since = last.unwrap_or(*closed_at);
            let new = self
                .causes
                .get(key)
                .map(|c| c.hits.iter().filter(|h| since < h.at && h.at <= self.now).count())
                .unwrap_or(0);
            if new == 0 || !self.room(1) {
                return None;
            }
            let text = format!(
                "cause {key} crossed its bar again: {new} more signal(s) in the last 24h, {} seat(s). {tid} closed {} with a cure and this is that same cause, so no sibling row is filed.",
                j.seats.len(),
                epoch_ts_f64(*closed_at)
            );
            let mut e = existing.unwrap_or_default();
            e.insert("row".into(), json!(tid));
            e.insert("status".into(), json!("cure-commented"));
            e.insert("cured_commented_at".into(), json!(self.now));
            e.insert("closed_at".into(), json!(closed_at));
            e.insert("hits".into(), json!(j.hits));
            e.insert("seats".into(), json!(j.seats.len()));
            self.push_rep("cure_commented", json!({"key": key, "row": tid, "new": new}));
            if self.apply {
                if let Err(err) = self.comment_task(tid, "cured, not yet live", &text) {
                    self.push_problem(format!("{key}: not commented on {tid}: {err}"));
                    return None;
                }
                let mins = ((self.now - *closed_at) / 60.0).floor().max(0.0) as i64;
                self.push_event(
                    key,
                    "cure-commented",
                    tid,
                    format!("fleet friction: {key} crossed its bar again {mins} min after {tid} closed with a landed cure. Commented on {tid}, no sibling row."),
                );
            }
            return Some(e);
        }
        if !self.room(1) {
            return None;
        }
        let (title, note, body_for_id) = {
            let cause = self.causes.get(key)?;
            (cause_title(cause), cause_note(cause, j, self.now, self.bar), cause_body(cause, j, "{ID}"))
        };
        let history = existing.as_ref().map(history_of).unwrap_or_default();
        let (id, outcome) = match self.report_task(key, &title, &note, &history, &j.priority, "file") {
            Ok(res) => res,
            Err(err) => {
                self.push_problem(format!("{key}: not filed: {err}"));
                return None;
            }
        };
        if outcome == "created" {
            let why = if j.why.is_empty() { String::new() } else { format!("({})", j.why) };
            self.push_rep(
                "filed",
                json!({"key": key, "row": id, "priority": j.priority, "hits": j.hits, "seats": j.seats.len(), "why": why}),
            );
            self.push_event(key, "filed", &id, body_for_id.replace("{ID}", &id));
        } else {
            self.push_rep("adopted", json!({"key": key, "row": id, "outcome": outcome}));
        }
        let mut e = existing.unwrap_or_default();
        stamp_open_entry(&mut e, &id, j, self.now);
        Some(e)
    }
}

fn history_of(e: &Map<String, Value>) -> Vec<String> {
    e.get("history")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn stamp_open_entry(e: &mut Map<String, Value>, tid: &str, j: &Judged, now: f64) {
    e.insert("row".into(), json!(tid));
    e.insert("priority".into(), json!(j.priority));
    e.insert("status".into(), json!("open"));
    e.insert("filed_at".into(), json!(now));
    e.insert("bumped_at".into(), json!(now));
    e.insert("owed_raise".into(), Value::Null);
    e.insert("hits".into(), json!(j.hits));
    e.insert("seats".into(), json!(j.seats.len()));
}

fn open_refs(rows: &BTreeMap<String, Value>, project: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (id, r) in rows {
        if !task_is_open(r) || r.get("project").and_then(Value::as_str).map(str::trim) != Some(project) {
            continue;
        }
        for rf in r.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if let Some(k) = rf.strip_prefix(REF_PREFIX) {
                out.entry(k.to_owned()).or_insert_with(|| id.clone());
            }
        }
    }
    out
}

fn recent_cures(rows: &BTreeMap<String, Value>, project: &str, now: f64, window_s: f64) -> BTreeMap<String, (String, f64)> {
    let mut out = BTreeMap::new();
    for (id, r) in rows {
        if !task_is_closed(r) || r.get("project").and_then(Value::as_str).map(str::trim) != Some(project) {
            continue;
        }
        let (Some(at), _) = closed_of(r) else { continue };
        if !(now - window_s < at && at <= now) {
            continue;
        }
        for rf in r.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if let Some(k) = rf.strip_prefix(REF_PREFIX) {
                out.entry(k.to_owned()).or_insert_with(|| (id.clone(), at));
            }
        }
    }
    out
}

fn pass_lines(rep: &Map<String, Value>, bar: &Bar, verbose: bool) -> Vec<String> {
    if let Some(unreadable) = rep.get("unreadable").and_then(Value::as_str) {
        return vec![format!("friction autopilot: the friction ledger is UNREADABLE ({unreadable}); nothing was judged or written")];
    }
    let dry = rep.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let mut out = Vec::new();
    if verbose {
        let causes = rep.get("causes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let over = causes.iter().filter(|c| c["crossing"].as_bool() == Some(true)).count();
        let met = rep.get("met").and_then(Value::as_i64).unwrap_or(0);
        out.push(format!(
            "fleet friction autopilot — {met} cause(s) met in the last 24h, {over} over the bar ({} weighted signals or {} seats){}",
            bar.hits,
            bar.seats,
            if dry { "; DRY RUN, nothing written" } else { "" }
        ));
        for c in causes {
            let prio = if c["crossing"].as_bool() == Some(true) {
                c["priority"].as_str().unwrap_or("--")
            } else {
                "--"
            };
            let row = c["row"].as_str().map(|r| format!("  {r}")).unwrap_or_default();
            out.push(format!(
                "  {prio} {:>4} hits {:>2} seat(s) {:>3} retried  {}{row}",
                c["hits"].as_i64().unwrap_or(0),
                c["seats"].as_i64().unwrap_or(0),
                c["retried"].as_i64().unwrap_or(0),
                c["key"].as_str().unwrap_or(""),
            ));
        }
    }
    let emit = |out: &mut Vec<String>, key: &str, done: &str, would: &str, rate: bool, fmt: &dyn Fn(&Value) -> String| {
        for item in rep.get(key).and_then(Value::as_array).into_iter().flatten() {
            let mut text = fmt(item).trim().to_owned();
            if rate {
                text.push_str(&format!("; {NO_SEAT_HOURS}"));
            }
            out.push(format!("friction autopilot: {} {text}", if dry { would } else { done }));
        }
    };
    emit(&mut out, "filed", "FILED", "WOULD FILE", false, &|i| {
        format!(
            "{} {} for {}: {} signals, {} seat(s) {}",
            i["priority"].as_str().unwrap_or(""),
            i["row"].as_str().unwrap_or(""),
            i["key"].as_str().unwrap_or(""),
            i["hits"],
            i["seats"],
            i["why"].as_str().unwrap_or("")
        )
    });
    emit(&mut out, "adopted", "ADOPTED", "WOULD ADOPT", false, &|i| {
        format!("open row {} for {}", i["row"].as_str().unwrap_or(""), i["key"].as_str().unwrap_or(""))
    });
    emit(&mut out, "bumped", "REPORT", "WOULD REPORT", false, &|i| {
        format!("{} on {}: {} more signals", i["outcome"].as_str().unwrap_or(""), i["row"].as_str().unwrap_or(""), i["new"])
    });
    emit(&mut out, "raised", "RAISED", "WOULD RAISE", false, &|i| {
        format!("{} to P0 as {}: {}", i["row"].as_str().unwrap_or(""), i["by"].as_str().unwrap_or(""), i["why"].as_str().unwrap_or(""))
    });
    emit(&mut out, "raise_owed", "OWES A RAISE", "WOULD OWE A RAISE", false, &|i| {
        format!("{} to P0: {}", i["row"].as_str().unwrap_or(""), i["why"].as_str().unwrap_or(""))
    });
    emit(&mut out, "closed", "SAW CLOSED", "WOULD SEE CLOSED", true, &|i| {
        format!("{}: {} signals a day before", i["row"].as_str().unwrap_or(""), i["rate_before"])
    });
    emit(&mut out, "reopened", "REFILED", "WOULD REFILE", true, &|i| {
        format!(
            "{} as {}: {} closed and the rate went {} -> {} a day",
            i["key"].as_str().unwrap_or(""),
            i["row"].as_str().unwrap_or(""),
            i["was"].as_str().unwrap_or(""),
            i["rate_before"],
            i["rate_after"]
        )
    });
    emit(&mut out, "cured", "CURED", "WOULD CURE", true, &|i| {
        format!(
            "{}: {} -> {} signals a day after {} closed",
            i["key"].as_str().unwrap_or(""),
            i["rate_before"],
            i["rate_after"],
            i["row"].as_str().unwrap_or("")
        )
    });
    emit(&mut out, "retired", "RETIRED", "WOULD RETIRE", false, &|i| {
        format!("{}: {} closed guard-correct", i["key"].as_str().unwrap_or(""), i["row"].as_str().unwrap_or(""))
    });
    emit(&mut out, "quieted", "CURED QUIET", "WOULD CURE QUIET", false, &|i| {
        format!(
            "{}: no signal in the last {} h ({} signals a day before); {} is left as it is",
            i["key"].as_str().unwrap_or(""),
            i["quiet_h"],
            i["rate_before"],
            i["row"].as_str().unwrap_or("")
        )
    });
    emit(&mut out, "cure_commented", "COMMENTED ON A RECENT CURE", "WOULD COMMENT ON A RECENT CURE", false, &|i| {
        format!(
            "{} for {}: {} more signals after it closed with a landed cure, no sibling row",
            i["row"].as_str().unwrap_or(""),
            i["key"].as_str().unwrap_or(""),
            i["new"]
        )
    });
    emit(&mut out, "cure_failed", "REFILED AFTER A LIVE CURE", "WOULD REFILE AFTER A LIVE CURE", false, &|i| {
        format!(
            "{} as {}: {}'s cure is live and {} signal(s) came after it went live at {}",
            i["key"].as_str().unwrap_or(""),
            i["row"].as_str().unwrap_or(""),
            i["was"].as_str().unwrap_or(""),
            i["after"],
            i["since"].as_str().unwrap_or("")
        )
    });
    if let Some(owed) = rep.get("owed").and_then(Value::as_i64).filter(|&n| n > 0) {
        out.push(format!("friction autopilot: {owed} write(s) left for the next pass (at most {} a pass)", bar.max_writes));
    }
    for problem in rep.get("problems").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        out.push(format!("friction autopilot: PROBLEM {problem}"));
    }
    out
}

fn push_ask(asks: &mut Vec<String>, ask: &str) {
    let ask = ask.trim().trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '"' | '\'' | '`'));
    if ask.len() > 2 && !ask.contains("://") && !asks.iter().any(|a| a == ask) {
        asks.push(ask.to_owned());
    }
}

fn cause_text(cause: &Cause) -> String {
    let mut text = format!("{} {}", cause.guard, cause.reason.as_deref().unwrap_or(""));
    for (_, why) in cause.whys.iter().rev().take(6) {
        text.push(' ');
        text.push_str(why);
    }
    for (_, _, snippet) in cause.examples.iter().rev().take(5) {
        text.push(' ');
        text.push_str(snippet);
    }
    text
}

fn cause_asks(key: &str, cause: Option<&Cause>) -> Vec<String> {
    let mut asks = Vec::new();
    if let Some(slug) = key.strip_prefix("pain|") {
        push_ask(&mut asks, slug);
    }
    if let Some(cause) = cause {
        let text = cause_text(cause);
        for token in text.split_whitespace() {
            let token = token.trim_matches(|c: char| !(c.is_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')));
            if token.contains('/') {
                push_ask(&mut asks, token);
            }
        }
        for word in fleetd_seats::realms::words(&text) {
            push_ask(&mut asks, &word);
        }
    }
    push_ask(&mut asks, key.strip_prefix("pain|").unwrap_or("rust/crates/fleetd-hooks/src/hubcost.rs"));
    asks
}

fn steward(global_dir: &Path, bar: &Bar, key: &str, cause: Option<&Cause>) -> String {
    let asks = cause_asks(key, cause);
    let root = fleetd_seats::duty::project_repo_from_global(global_dir, &bar.project).ok().flatten();
    let ask_refs: Vec<&str> = asks.iter().map(String::as_str).collect();
    fleetd_seats::realms::keeper_of(global_dir, root.as_deref(), &ask_refs).unwrap_or_else(|| bar.steward_seat.clone())
}

fn announce_owed(global_dir: &Path, events: Vec<Value>, bar: &Bar, poster: Option<&RoomPoster>) -> Vec<Value> {
    let Some(poster) = poster else {
        return events;
    };
    let mut still_owed = Vec::new();
    for ev in events {
        let mut body = ev.get("body").and_then(Value::as_str).unwrap_or("").to_owned();
        // The seat the filing's own lookup named rides on the event; an event owed from before it did asks by key alone.
        let seat = ev.get("steward").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
            steward(global_dir, bar, ev.get("key").and_then(Value::as_str).unwrap_or_default(), None)
        });
        if !seat.is_empty() && !body.contains(&format!("@{seat}")) {
            body = format!("@{seat} {body}");
        }
        let key = format!(
            "frictionpilot:{}:{}",
            ev.get("kind").and_then(Value::as_str).unwrap_or("event"),
            ev.get("ident").and_then(Value::as_str).unwrap_or("")
        );
        if poster(&bar.room, &body, &key).is_err() {
            still_owed.push(ev);
        }
    }
    still_owed
}

/// Run one autopilot pass for `fleet friction autopilot [--dry-run] [--json] | --tick`.
pub(super) fn run_pass(
    global_dir: &Path,
    map: &BTreeMap<String, Value>,
    flags: &[String],
    now: f64,
    tasks: Option<&fleetd_tasks::Tasks>,
    seams: Option<&FrictionSeams>,
) -> CliAnswer {
    let has = |flag: &str| flags.iter().any(|a| a == flag);
    let apply = !has("--dry-run");
    let bar = Bar::of(map);
    let settings = Settings::of(map);
    let target = global_dir.join(".state/friction-autopilot.json");
    let task_op = seams.and_then(|s| s.task_op.as_ref());
    let room_post = seams.and_then(|s| s.room_post.as_ref());

    let run_with_state = |state: &mut State| -> (Map<String, Value>, Vec<Value>) {
        let since_at = causes_since(state, now, &bar);
        let span_days = ((now - since_at) / 86_400.0).ceil().max(1.0) as i64;
        let rows = match read_friction_refusals(global_dir, span_days, now, &settings) {
            Ok(r) => r,
            Err(why) => {
                let mut m = Map::new();
                m.insert("unreadable".into(), json!(why));
                m.insert("dry_run".into(), json!(!apply));
                return (m, Vec::new());
            }
        };
        let checkins = match read_checkins(global_dir) {
            Ok(c) => c,
            Err(why) => {
                let mut m = Map::new();
                m.insert("unreadable".into(), json!(why));
                m.insert("dry_run".into(), json!(!apply));
                return (m, Vec::new());
            }
        };
        let causes = collect_causes(&rows, &checkins, now, &bar);
        let mut pass = Pass::new(causes, now, apply, &bar, global_dir, tasks, task_op);
        pass.step(state);
        (pass.rep, pass.events)
    };

    let rep = if !apply {
        let mut state = State::load(&target);
        run_with_state(&mut state).0
    } else if let Some(parent) = target.parent() {
        match create_private_dirs(parent) {
            Err(e) => {
                let mut m = Map::new();
                m.insert("unreadable".into(), json!(format!("unreadable: {} ({e})", fleetd_infra::unit_census::io_class(&e))));
                m.insert("dry_run".into(), json!(false));
                m
            }
            Ok(()) => {
                let lock_path = PathBuf::from(format!("{}.lock", target.display()));
                match LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(10), Duration::from_millis(50)) {
                    Err(e) => {
                        let mut m = Map::new();
                        m.insert("unreadable".into(), json!(format!("lock unavailable: {e}")));
                        m.insert("dry_run".into(), json!(false));
                        m
                    }
                    Ok(_guard) => {
                        let mut state = State::load(&target);
                        let (rep, events) = run_with_state(&mut state);
                        if rep.get("unreadable").and_then(Value::as_str).is_none() {
                            state.last_pass = Some(now);
                            state.last_lines = Some(pass_lines(&rep, &bar, false).into_iter().take(LAST_LINES_MAX).collect());
                            state.owed_events.extend(events);
                            if !state.owed_events.is_empty() && room_post.is_some() {
                                let pending = std::mem::take(&mut state.owed_events);
                                state.owed_events = announce_owed(global_dir, pending, &bar, room_post);
                            }
                            let mut body = dumps_value(&state.to_value(), Some(2), false);
                            body.push('\n');
                            let _ = replace_atomic(&target, body.as_bytes(), ReplaceOptions { mode: 0o600 });
                        }
                        rep
                    }
                }
            }
        }
    } else {
        let mut state = State::load(&target);
        run_with_state(&mut state).0
    };

    if has("--json") {
        return json_answer(&Value::Object(rep));
    }
    let tick = has("--tick");
    let lines = pass_lines(&rep, &bar, !tick);
    let bad = lines
        .iter()
        .any(|line| line.contains("FAILED") || line.contains("UNREADABLE") || line.contains("PROBLEM"));
    CliAnswer::out(if bad && tick { 1 } else { 0 }, lines)
}
