//! Stop-reply index, door store/sensor, registry, caller, skill, and angles readers.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use fleetd_bones::sensors;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use fleetd_infra::time::UtcTimestamp;
use fleetd_store::store_jit::FileSig;
use serde_json::{json, Map, Value};

use super::chat_stop::sanitize_segment;
use crate::door_store::ScopeRead;
use crate::facts::git::{cached_registry, file_sig};
use crate::facts::reply_cache::{
    cached_prompt_census, empty_census_value, project_census_for_entries,
};
use crate::facts::seat::resolved_seat;
use crate::facts::{is_py_space, read_json_opt, realpath, LiveFactContext};

const REPLY_INDEX_CACHE_CAP: usize = 16;

struct HeldReplyIndex {
    lens: (PathBuf, Option<String>),
    roots: Vec<fleetd_store::store_model::StoreRoot>,
    files: Vec<FileSig>,
    words: Option<FileSig>,
    until: f64,
    data: Arc<(Vec<Value>, Map<String, Value>)>,
}

pub(super) fn read_stop_reply_data(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let built = build_reply_index_v2(ctx);
    let (entries, df) = (built.0.clone(), built.1.clone());
    let census = if entries.is_empty() {
        empty_census_value()
    } else {
        let parsed = cached_prompt_census(&ctx.global_dir, ctx.now_epoch);
        project_census_for_entries(&parsed, &entries)
    };
    let digest = sha256_hex(ctx.payload.get("last_assistant_message").and_then(Value::as_str).unwrap_or("").as_bytes());
    let latch_path = ctx.session_id().map(|sid| ctx.state_root.join("stopreply").join(format!("{sid}.latch")).to_string_lossy().into_owned());
    let (latched, latched_trigger, latched_counted) = match latch_path.as_deref().and_then(|p| match read_regular(Path::new(p)) {
        Ok(b) => String::from_utf8(b).ok(),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => None,
    }) {
        Some(raw) => {
            let mut lines = raw.lines();
            let dig = lines.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            let trig = lines.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            let cnt = lines.next().is_some_and(|l| l.trim() == "counted");
            (dig, trig, cnt)
        }
        None => (None, None, false),
    };
    Ok(json!({
        "status": "ok", "entries": entries, "df": Value::Object(df), "census": census,
        "max_chars": fleetd_store::store_resolve::REPLY_MAX_CHARS,
        "rank_multi": fleetd_store::store_resolve::RANK_MULTI,
        "latched_digest": latched, "latched_trigger": latched_trigger, "latched_counted": latched_counted,
        "reply_digest": digest, "latch_path": latch_path,
    }))
}

pub(crate) fn build_reply_index_v2(ctx: &LiveFactContext) -> Arc<(Vec<Value>, Map<String, Value>)> {
    use fleetd_store::{store_model as sm, store_resolve as sr};
    static CACHE: OnceLock<Mutex<Vec<HeldReplyIndex>>> = OnceLock::new();
    let project = ctx.scalars.cwd.as_deref().and_then(|c| project_for_cwd(ctx, c));
    let roots = sm::scoped_roots(&ctx.global_dir, &ctx.environ, project.as_deref());
    let files = sm::scoped_files(&roots);
    let sigs: Vec<FileSig> = files.iter().map(|f| f.sig.clone()).collect();
    let words = file_sig(ctx.global_dir.join("local-names.json"));
    let lens = (ctx.global_dir.clone(), project.clone());
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|h| {
            h.lens == lens && ctx.now_epoch < h.until && h.roots == roots && h.files == sigs && h.words == words
        }) {
            let data = Arc::clone(&held[pos].data);
            fleetd_infra::filecache::touch(&mut held, pos);
            return data;
        }
    }
    let racy = fleetd_store::store_jit::RACY_S;
    // Reuse the store's per-file stat-keyed Arc<StoreEntry> cache (already gate-linked) so a
    // project switch or single-file edit never re-reads the full multi-MB premise/heuristic store.
    let read = sm::rows_of_read_shared(&ctx.global_dir, &roots, &files, racy, ctx.now_epoch);
    let until = read
        .rows
        .iter()
        .filter_map(|e| {
            let v = e.valid_until.trim();
            (!v.is_empty()).then_some(v)
        })
        .filter_map(fleetd_store::time::iso_epoch)
        .filter(|t| *t > ctx.now_epoch)
        .fold(f64::INFINITY, f64::min);
    let mut opted: Vec<_> = read.rows.into_iter().filter(|e| {
        let rs = sm::routes(&e.keywords);
        sr::jit_candidate(e) && !sm::expired(e, ctx.now_epoch) && e.injects_into(project.as_deref(), true)
            && rs.contains("arrival.reply") && !rs.iter().any(|r| r.starts_with("sensor."))
    }).collect();
    fn stamp_of(e: &fleetd_store::store_model::StoreEntry) -> &str { if e.last_updated.is_empty() { &e.stated_ts } else { &e.last_updated } }
    opted.sort_by(|a, b| b.confidence.total_cmp(&a.confidence).then_with(|| sm::recency(stamp_of(b)).total_cmp(&sm::recency(stamp_of(a)))).then_with(|| a.id.cmp(&b.id)));
    let generic = sm::Generic::new(&sm::host_generic_words(&ctx.global_dir));
    let mut df_counts: BTreeMap<String, u64> = BTreeMap::new();
    let entries = opted.iter().map(|e| {
        let probes = sr::Probes::of(e, &generic);
        for p in probes.own.iter().map(|(p, _)| p).collect::<BTreeSet<_>>() { *df_counts.entry(p.to_owned()).or_insert(0) += 1; }
        let raw = if !e.gloss.trim().is_empty() { e.gloss.as_str() } else { e.statement.as_str() };
        let line = raw.split(is_py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
        json!({
            "id": e.id, "type": e.entry_type, "line": line, "confidence": e.confidence,
            "recency": sm::recency(stamp_of(e)), "probes": probes.all().map(|(p, g)| json!([p, g])).collect::<Vec<_>>(),
            "answers": sm::answers(&e.keywords),
        })
    }).collect();
    let data = Arc::new((entries, df_counts.into_iter().map(|(k, v)| (k, json!(v))).collect()));
    let wall = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(ctx.now_epoch);
    if !read.unverified && sigs.iter().chain(words.iter()).all(|sig| wall - sig.changed_s() >= racy) {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|h| h.lens != lens);
        fleetd_infra::filecache::hold_newest(&mut held, REPLY_INDEX_CACHE_CAP, HeldReplyIndex { lens, roots, files: sigs, words, until, data: Arc::clone(&data) }, |_, _| false);
    }
    data
}

/// Whether `steer` was already spent: for this session and agent (the `mark_scope_note` record), and for a door note's own
/// steer (`door.store.*`, `door.reflex.*`) also by any other context of the seat ([`seat_heard`]).
pub(super) fn read_door_said(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let steer = args.get("steer").and_then(Value::as_str).or_else(|| args.as_str()).unwrap_or("");
    if steer.is_empty() { return Ok(Value::Bool(false)); }
    let spent = scope_marked(ctx, steer);
    let reflex = steer.starts_with(crate::door_index::REFLEX_STEER);
    if !reflex && (spent || !steer.starts_with(crate::door_index::STORE_STEER)) { return Ok(Value::Bool(spent)); }
    Ok(Value::Bool(seat_heard(ctx, steer, reflex) || spent))
}

fn scope_marked(ctx: &LiveFactContext, steer: &str) -> bool {
    let Some(session) = ctx.session_id() else { return false };
    scope_spent(&ctx.state_root, session, ctx.payload.get("agent_id").and_then(Value::as_str).filter(|s| !s.is_empty()), steer)
}

/// Whether `session` (its helper `agent`, else the session itself) was given the note `steer`.
pub(crate) fn scope_spent(state_root: &std::path::Path, session: &str, agent: Option<&str>, steer: &str) -> bool {
    scope_marks(state_root, session, agent, |s| s == steer) > 0
}

/// How many notes opening with `prefix` that context was given.
pub(crate) fn scope_count(state_root: &std::path::Path, session: &str, agent: Option<&str>, prefix: &str) -> usize {
    scope_marks(state_root, session, agent, |s| s.starts_with(prefix))
}

fn scope_marks(state_root: &std::path::Path, session: &str, agent: Option<&str>, is: impl Fn(&str) -> bool) -> usize {
    let seg = sanitize_segment(session);
    let trimmed = seg.trim_matches('.');
    let safe = if trimmed.is_empty() { "default" } else { trimmed };
    let path = state_root.join(".state/scope-notes").join(format!("{safe}.json"));
    let Ok(Some(doc)) = crate::facts::seat::read_json_cached(&path) else { return 0 };
    doc.get("entries").and_then(Value::as_array).map_or(0, |entries| {
        entries.iter().filter(|e| {
            e.get("steer").and_then(Value::as_str).is_some_and(&is) && e.get("agent").and_then(Value::as_str) == agent
        }).count()
    })
}

fn door_scope_dir(ctx: &LiveFactContext, cwd: &str) -> std::path::PathBuf {
    crate::door_index::scope_dir(&ctx.global_dir, &ctx.settings, project_for_cwd(ctx, cwd).as_deref())
}

const DOOR_MARKS_MAX: usize = 4096;
/// How long a delivered door note stays quiet for a seat across all its sessions and helpers (24 h).
const DOOR_QUIET_S: f64 = 86_400.0;
static DOOR_MARKS: LazyLock<Mutex<std::collections::HashMap<String, f64>>> = LazyLock::new(Mutex::default);

/// Whether `key` is already marked inside `window` seconds. Pure when unheard or expired (never creates a fresh mark before
/// delivery settles); when already active and `renew_if_active` is true, extends the quiet window while the act goes on.
pub(super) fn is_heard(key: &str, window: f64, now: f64, renew_if_active: bool) -> bool {
    if window <= 0.0 { return false; }
    let mut marks = DOOR_MARKS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(at) = marks.get_mut(key) else { return false };
    if now - *at < window {
        if renew_if_active { *at = now; }
        true
    } else {
        false
    }
}

fn record_mark(key: String, now: f64) {
    let mut marks = DOOR_MARKS.lock().unwrap_or_else(|e| e.into_inner());
    if marks.len() >= DOOR_MARKS_MAX && !marks.contains_key(&key) {
        if let Some(oldest) = marks.iter().min_by(|a, b| a.1.total_cmp(b.1)).map(|(k, _)| k.clone()) { marks.remove(&oldest); }
    }
    marks.insert(key, now);
}

/// Record that `seat` received a delivered door note `steer` at `now` (called on settled delivery, never before refusal or
/// deferral can drop the note).
pub(crate) fn mark_seat_heard(global_dir: &Path, seat: &str, steer: &str, now: f64) {
    if crate::door_index::is_door_steer(steer) {
        record_mark(format!("{}\0{seat}\0{steer}", global_dir.display()), now);
    }
}

/// Whether another context of this seat heard `steer` inside `DOOR_QUIET_S` (24 h): a note is one line per seat,
/// not one per helper. `renew`: each act inside an active quiet window starts the quiet again, so a reflex waits
/// for the act to stop without poisoning an expired window. A call that names no seat has its context's own mark
/// only.
fn seat_heard(ctx: &LiveFactContext, steer: &str, renew: bool) -> bool {
    let Some(seat) = resolved_seat(ctx) else { return false };
    let quiet = ctx.door_quiet_s.unwrap_or(DOOR_QUIET_S);
    is_heard(&format!("{}\0{seat}\0{steer}", ctx.global_dir.display()), quiet, ctx.now_epoch, renew)
}

pub(super) fn read_door_store_routes(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let dir = door_scope_dir(ctx, args.get("cwd").and_then(Value::as_str).unwrap_or(""));
    let Some(ref ds) = ctx.door_store else { return Ok(json!({ "status": "ok", "routes": [], "edit_routes": [] })); };
    if !dir.is_dir() { return Ok(json!({ "status": "ok", "routes": [], "edit_routes": [] })); }
    Ok(match ds.read_scope(&dir, true) {
        ScopeRead::Ok(s) => json!({ "status": "ok", "routes": s.routes, "edit_routes": s.edit_routes }),
        ScopeRead::Cold => json!({ "status": "cold", "routes": [], "edit_routes": [] }),
    })
}

pub(super) fn read_door_store_entries(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let dir = door_scope_dir(ctx, args.get("cwd").and_then(Value::as_str).unwrap_or(""));
    let Some(ref ds) = ctx.door_store else { return Ok(json!({ "status": "ok", "entries": {} })); };
    if !dir.is_dir() { return Ok(json!({ "status": "ok", "entries": {} })); }
    let inc = args.get("include_unpinned").and_then(Value::as_bool).unwrap_or(false);
    let routes: Vec<String> = args.get("routes").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    Ok(match ds.read_scope(&dir, true) {
        ScopeRead::Ok(s) => {
            let mut map = Map::new();
            for r in routes {
                let items: Vec<Value> = s.buckets.get(&r).and_then(Value::as_array)
                    .map(|l| l.iter().filter(|e| inc || e.get("pinned").and_then(Value::as_bool).unwrap_or(false))
                        .cloned().collect())
                    .unwrap_or_default();
                map.insert(r, Value::Array(items));
            }
            json!({ "status": "ok", "entries": Value::Object(map) })
        }
        ScopeRead::Cold => json!({ "status": "cold", "entries": {} }),
    })
}

fn door_sensor_ok(reading: Option<&str>) -> Value { json!({ "status": "ok", "reading": reading, "row": Value::Null }) }
fn door_sensor_not_moved(reason: &str) -> Value { json!({ "status": "not_moved", "reason": reason }) }
fn door_sensor_not_moved_detail(reason: &str, detail: &str) -> Value { json!({ "status": "not_moved", "reason": reason, "detail": detail }) }

fn stale_board_mark(ctx: &LiveFactContext) -> String {
    let session = ctx.session_id().filter(|s| !s.is_empty());
    let agent = ctx.payload.get("agent_id").and_then(Value::as_str).filter(|s| !s.is_empty());
    let who = match (session, agent) {
        (Some(s), Some(a)) => format!("session {s}\0agent {a}"),
        (Some(s), None) => format!("session {s}"),
        (None, Some(a)) => format!("agent {a}"),
        (None, None) => resolved_seat(ctx).unwrap_or_default(),
    };
    format!("{}\0{who}\0sensor_board_stale", ctx.global_dir.display())
}

fn format_stale_age(secs: f64) -> String {
    let total = secs.round().max(0.0) as u64;
    if total >= 60 && total.is_multiple_of(60) {
        format!("{} min", total / 60)
    } else if total >= 60 {
        format!("{}m {}s", total / 60, total % 60)
    } else {
        format!("{total}s")
    }
}

/// The mark of the sensor-bound entry `args.id` for this seat (a call that names no seat: its session).
fn sensor_mark(ctx: &LiveFactContext, args: &Value) -> Option<String> {
    let id = args.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let who = resolved_seat(ctx).unwrap_or_else(|| format!("session {}", ctx.session_id().unwrap_or("")));
    Some(format!("{}\0{who}\0sensor {id}", ctx.global_dir.display()))
}

/// The reading, unless the seat heard this entry since the sensor last read otherwise and inside `DOOR_QUIET_S` (24 h): one line a seat and red.
fn sensor_line(ctx: &LiveFactContext, args: &Value, entry: &Value) -> Value {
    let quiet = ctx.door_quiet_s.unwrap_or(DOOR_QUIET_S);
    let said = sensor_mark(ctx, args).is_some_and(|key| {
        if is_heard(&key, quiet, ctx.now_epoch, false) {
            true
        } else {
            if quiet > 0.0 { record_mark(key, ctx.now_epoch); }
            false
        }
    });
    door_sensor_ok(entry.get("reading").and_then(Value::as_str).filter(|_| !said))
}

/// `door.sensor_admit`: reads the board duty 5's sensor look publishes (`fleetd_bones::sensors::board_path`,
/// `<global>/.state/sensor-board.json`). When `sensors.enabled` is false, returns empty ok; when enabled and the
/// board is missing, unreadable, undated or past `at + max_age_s`, defers (`not_moved`) instead of silently passing.
/// Only trusted readings whose state matches a `sensor.<sid>.<state>` cell (or trusted `<sid>`) fire.
pub(super) fn read_door_sensor_admit(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    if ctx.settings.get("sensors.enabled").and_then(Value::as_bool) == Some(false) {
        return Ok(door_sensor_ok(None));
    }
    let Ok(Some(Value::Object(doc))) = read_json_opt(&sensors::board_path(&ctx.global_dir)) else {
        return Ok(door_sensor_not_moved("door.sensor_board_missing"));
    };
    let num = |key: &str| doc.get(key).and_then(Value::as_f64);
    let fresh = num("at").zip(num("max_age_s")).is_some_and(|(at, max_age)| (-max_age..=max_age).contains(&(ctx.now_epoch - at)));
    if !fresh {
        let age_note = match (num("at"), num("max_age_s")) {
            (Some(at), Some(max_age)) => {
                let age = ctx.now_epoch - at;
                if age >= 0.0 {
                    format!("the alarm board is {} old, older than {}", format_stale_age(age), format_stale_age(max_age))
                } else {
                    format!("the alarm board timestamp is {} ahead of the clock, limit {}", format_stale_age(-age), format_stale_age(max_age))
                }
            }
            _ => "the alarm board has no valid timestamp".to_string(),
        };
        let quiet = ctx.door_quiet_s.unwrap_or(DOOR_QUIET_S);
        let key = stale_board_mark(ctx);
        let already_noted = is_heard(&key, quiet, ctx.now_epoch, false);
        if !already_noted && quiet > 0.0 {
            record_mark(key, ctx.now_epoch);
        }
        return Ok(door_sensor_not_moved_detail(
            "door.sensor_board_stale",
            if already_noted { "quiet" } else { &age_note },
        ));
    }
    DOOR_MARKS.lock().unwrap_or_else(|e| e.into_inner()).remove(&stale_board_mark(ctx));
    if let Some(readings) = doc.get("readings").and_then(Value::as_object) {
        if let Some(cells) = args.get("cells").and_then(Value::as_array) {
            for cell in cells.iter().filter_map(Value::as_str) {
                if let Some((sid, want_state)) = cell.strip_prefix("sensor.").and_then(|s| s.rsplit_once('.')) {
                    if let Some(entry) = readings.get(sid) {
                        if entry.get("state").and_then(Value::as_str) == Some(want_state)
                            && entry.get("trust").and_then(Value::as_str) == Some(sensors::TRUSTED)
                        {
                            return Ok(sensor_line(ctx, args, entry));
                        }
                    }
                } else if let Some(entry) = readings.get(cell) {
                    if entry.get("trust").and_then(Value::as_str) == Some(sensors::TRUSTED) {
                        return Ok(sensor_line(ctx, args, entry));
                    }
                }
            }
        }
    }
    // The sensor reads otherwise now: its next red is a new one.
    if let Some(key) = sensor_mark(ctx, args) { DOOR_MARKS.lock().unwrap_or_else(|e| e.into_inner()).remove(&key); }
    Ok(door_sensor_ok(None))
}

pub(super) fn read_store_gloss(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Ok(Some(Value::Object(map))) = read_json_opt(&ctx.global_dir.join(".state/rulehost/gloss.json")) else { return Ok(Value::Null); };
    let hit = args.as_array().into_iter().flatten().filter_map(Value::as_str)
        .find_map(|r| map.get(r).and_then(Value::as_str).filter(|s| !s.is_empty()));
    Ok(hit.map_or(Value::Null, |g| Value::String(g.to_string())))
}

pub(crate) fn project_for_cwd(ctx: &LiveFactContext, cwd: &str) -> Option<String> {
    if !cwd.starts_with('/') { return None; }
    let real = realpath(cwd).unwrap_or_else(|_| cwd.to_string());
    let reg = cached_registry(ctx);
    reg.roots.iter().filter_map(|(root, k)| {
        let ok = real == *root || (real.starts_with(root.as_str()) && (root == "/" || real.as_bytes().get(root.len()) == Some(&b'/')));
        ok.then_some((root.len(), k.as_str()))
    }).max_by_key(|(len, _)| *len).map(|(_, k)| k.to_string())
}

pub(super) fn read_registry_project(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    Ok(args.as_str().and_then(|c| project_for_cwd(ctx, c)).map_or(Value::Null, Value::String))
}

/// The checkout fleet measures as its own (`landmeter.measured_repo`): `land.meter.repo`, else `keeper_lag.repo`, else the
/// `home_repo` of the release at `release_root`; None when none names one. One owner for the SubagentStart fence
/// (chains.rs) and `saguide.own_projects`.
pub(crate) fn measured_repo(settings: &BTreeMap<String, Value>, release_root: Option<&Path>) -> Option<String> {
    fleetd_seats::oldcopy::measured_repo(&|key| settings.get(key).cloned(), release_root)
}

/// `saguide.own_projects`: the floor (`inject::DEFAULT_OWN_PROJECTS`) plus the registry project of [`measured_repo`] for
/// the release this process runs from, never the caller's project: a seat working in another repo does not make it
/// fleet's own, and fleet's checkout stays its own from any cwd. Nothing measured: the floor alone.
pub(super) fn read_saguide_own_projects(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    let mut own: BTreeSet<String> = crate::inject::DEFAULT_OWN_PROJECTS.iter().map(|p| (*p).to_string()).collect();
    let release = crate::facts::state_claim::running_release_root();
    if let Some(p) = measured_repo(&ctx.settings, release.as_deref()).and_then(|r| project_for_cwd(ctx, &r)) { own.insert(p); }
    Ok(Value::Array(own.into_iter().map(Value::String).collect()))
}

pub(super) fn read_caller_cwd(ctx: &LiveFactContext, _: &Value) -> Result<Value, String> {
    if let Some(ref c) = ctx.scalars.cwd { return Ok(Value::String(c.clone())); }
    if let Some(p) = ctx.environ.get("PWD").filter(|p| p.starts_with('/')) { return Ok(Value::String(p.clone())); }
    Ok(json!({ "not_moved": "skill-cue.caller_cwd" }))
}

pub const LINEAGE_MAX: usize = 8;

pub fn caller_lineage(pid: Option<i32>) -> Value {
    let mut out = Vec::new();
    let mut pid = pid.unwrap_or(0);
    while pid > 0 && out.len() < LINEAGE_MAX {
        let Ok(pid_u32) = u32::try_from(pid) else { break };
        let Some((comm, parent)) = fleetd_infra::proc::process_comm_and_ppid(pid_u32) else { break };
        out.push(Value::String(format!("{pid} {comm}")));
        match i32::try_from(parent) {
            Ok(parent) if parent > 0 => pid = parent,
            _ => break,
        }
    }
    Value::Array(out)
}

/// `env.grep` (host.d.ts): which variables of the caller's process a grep of `env` prints, by name. Read from the process
/// itself: the hook request carries only the variables the front asks for, so its map cannot say that nothing else matches.
pub(super) fn read_env_grep(caller: Option<i32>, args: &Value) -> Result<Value, String> {
    use fleetd_seats::census::ProcFs;
    #[derive(serde::Deserialize)]
    struct Word {
        text: String,
        anchored: bool,
    }
    #[derive(serde::Deserialize)]
    struct Ask {
        words: Vec<Word>,
        ignore_case: bool,
    }
    let ask: Ask = serde_json::from_value(args.clone()).map_err(|e| format!("env.grep wants {{words, ignore_case}}: {e}"))?;
    let raw = match caller.map(|pid| fleetd_seats::census::RealProc::default().file(pid, "environ")) {
        Some(Ok(raw)) if !raw.is_empty() => raw,
        _ => return Ok(Value::Null),
    };
    Ok(env_grep(&raw, &ask.words.iter().map(|w| (w.text.as_str(), w.anchored)).collect::<Vec<_>>(), ask.ignore_case))
}

/// Grep prints lines, so a value's own later lines count too, under the variable they belong to.
/// `multiline` reports whether any variable in the caller's environment holds a line break (`\n` or `\r`), so
/// `env | cut -d= -f1` and `env | grep -c ^PREFIX` stay refused whenever a multi-line value could spill past `=`.
fn env_grep(raw: &[u8], words: &[(&str, bool)], ignore_case: bool) -> Value {
    let fold = |t: &str| if ignore_case { t.to_lowercase() } else { t.to_owned() };
    let words: Vec<(String, bool)> = words.iter().map(|(t, a)| (fold(t), *a)).collect();
    let (mut names, mut opaque, mut multiline) = (BTreeSet::new(), false, false);
    for pair in raw.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        multiline |= pair.contains(&b'\n') || pair.contains(&b'\r');
        let pair = String::from_utf8_lossy(pair);
        let name = pair.split('=').next().unwrap_or_default();
        let pem = pair.contains("-----BEGIN ");
        for line in pair.lines() {
            let said = fold(line);
            if words.iter().any(|(t, anchored)| if *anchored { said.starts_with(t) } else { said.contains(t) }) {
                names.insert(name.to_owned());
                opaque |= pem || credential_shaped(line);
            }
        }
    }
    json!({ "names": names, "opaque": opaque, "multiline": multiline })
}

/// A value with a credential's shape: a URL carrying credentials (authority `@` or secret query parameter), a PEM
/// header, a bearer/basic header, a provider key prefix matching `judge.secret_value_patterns`, a base64-like secret,
/// or an unbroken run of 24+ letters/digits/hyphens mixing letters and digits. A doubtful line keeps the refusal.
fn credential_shaped(line: &str) -> bool {
    let value = line.split_once('=').map_or(line, |(_, v)| v);
    let login = value.split_once("://").is_some_and(|(_, rest)| rest.split('/').next().is_some_and(|host| host.contains('@')));
    if login {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    if lower.contains("://") {
        if let Some((_, query)) = lower.split_once('?') {
            if query.split('&').any(|kv| {
                let k = kv.split('=').next().unwrap_or("");
                matches!(
                    k,
                    "token" | "access_token" | "api_key" | "apikey" | "key" | "secret" | "password" | "passwd" | "pwd" | "pw" | "auth" | "sig" | "signature"
                )
            }) {
                return true;
            }
        }
    }
    if value.contains("-----BEGIN ") || lower.starts_with("bearer ") || lower.starts_with("basic ") {
        return true;
    }
    let has_known_prefix = value
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ':' | '='))
        .any(|tok| {
            let b = tok.as_bytes();
            ((tok.starts_with("AKIA") || tok.starts_with("ASIA"))
                && tok.len() >= 20
                && b[4..20].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
                || (tok.starts_with("sk-") && tok.len() >= 23)
                || (["ghp_", "gho_", "ghu_", "ghs_", "ghr_"].iter().any(|p| tok.starts_with(p)) && tok.len() >= 24)
                || (tok.starts_with("github_pat_") && tok.len() >= 30)
                || (tok.len() >= 15
                    && tok.starts_with("xox")
                    && matches!(b.get(3), Some(b'a' | b'b' | b'p' | b'r' | b's'))
                    && b.get(4) == Some(&b'-'))
                || (tok.starts_with("AIza") && tok.len() >= 35)
                || (tok.starts_with("glpat-") && tok.len() >= 24)
                || (tok.starts_with("eyJ") && tok.matches('.').count() >= 2 && tok.len() >= 30)
        });
    if has_known_prefix {
        return true;
    }
    let alnum_or_dash = value.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).any(|run| {
        run.len() >= 24 && run.bytes().any(|b| b.is_ascii_digit()) && run.bytes().any(|b| b.is_ascii_alphabetic())
    });
    if alnum_or_dash {
        return true;
    }
    value
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '/' | '=' | '-')))
        .any(|run| {
            run.len() >= 24
                && (run.contains('+') || run.ends_with('='))
                && run.bytes().any(|b| b.is_ascii_digit())
                && run.bytes().any(|b| b.is_ascii_alphabetic())
        })
}

pub(super) fn read_skill_automatic(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(skill) = args.as_str().filter(|s| !s.is_empty()) else { return Ok(Value::Bool(false)); };
    let mut homes = Vec::new();
    if let Some(c) = ctx.environ.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) { homes.push(Path::new(c).join("skills")); }
    if let Some(h) = ctx.environ.get("HOME").filter(|s| !s.is_empty()) {
        homes.push(Path::new(h).join(".claude/skills"));
        homes.push(Path::new(h).join(".agents/skills"));
    }
    for base in homes {
        let path = base.join(skill).join("SKILL.md");
        match read_regular(&path) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|e| format!("skill.automatic: {} invalid utf-8: {e}", path.display()))?;
                let off = text.lines().take(30).any(|l| matches!(l.trim(), "disable-model-invocation: true" | "automatic: false"));
                return Ok(Value::Bool(!off));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("skill.automatic: {} unread: {e}", path.display())),
        }
    }
    Ok(Value::Bool(false))
}

pub(super) fn read_transcript_inside(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let Some(a) = args.as_array() else { return Ok(Value::Bool(false)); };
    let (text, cwd) = (a.first().and_then(Value::as_str).unwrap_or(""), a.get(1).and_then(Value::as_str));
    if text.is_empty() { return Ok(Value::Bool(false)); }
    let home = ctx.environ.get("HOME").map(String::as_str).unwrap_or("");
    let exp = if let Some(r) = text.strip_prefix("~/") { format!("{home}/{r}") }
        else if text.starts_with('/') { text.to_string() }
        else if let Some(c) = cwd { format!("{c}/{text}") } else { return Ok(Value::Bool(false)); };
    let res = realpath(&exp).unwrap_or(exp);
    let mut roots = Vec::new();
    if !home.is_empty() {
        roots.extend([format!("{home}/.claude/projects"), format!("{home}/.codex/sessions"), format!("{home}/.gemini/antigravity-cli/brain")]);
    }
    if let Some(c) = ctx.environ.get("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) { roots.push(format!("{c}/projects")); }
    Ok(Value::Bool(roots.iter().any(|r| {
        let rr = realpath(r).unwrap_or_else(|_| r.clone());
        res == rr || (res.starts_with(&rr) && res.as_bytes().get(rr.len()) == Some(&b'/'))
    })))
}

pub(super) fn read_angles_named(_: &LiveFactContext, args: &Value) -> Result<Value, String> {
    const ANGLES: [&str; 6] = ["read", "history", "upstream", "other-family", "cheap-probe", "pa"];
    let lowered = args.as_str().ok_or("angles.named wants one string")?.to_lowercase();
    let (mut cleaned, bytes, mut i) = (String::with_capacity(lowered.len()), lowered.as_bytes(), 0);
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            while j < bytes.len() && !matches!(bytes[j], b'<' | b'>' | b'\n') { j += 1; }
            if j < bytes.len() && bytes[j] == b'>' { cleaned.push(' '); i = j + 1; continue; }
        }
        let ch = lowered[i..].chars().next().unwrap();
        cleaned.push(ch); i += ch.len_utf8();
    }
    let mut found = [false; 6];
    for chunk in cleaned.split(['|', ',', ';', '/', '\n']) {
        let rep = chunk.replace('_', "-");
        let words: Vec<&str> = rep.split(is_py_space).filter(|w| !w.is_empty()).collect();
        for n in [3usize, 2, 1] {
            if words.len() >= n {
                let joined = words[..n].join("-");
                let idx = match joined.strip_suffix(':').unwrap_or(&joined) {
                    "read" | "code" | "read-the-code" => Some(0),
                    "history" | "git-log" | "cv" | "cv-search" | "lineage" => Some(1),
                    "upstream" | "web" | "web-search" => Some(2),
                    "other-family" | "another-family" | "cross-family" | "xfam" | "x" => Some(3),
                    "cheap-probe" | "probe" | "cheapest-probe" => Some(4),
                    "pa" => Some(5),
                    pa if pa.starts_with("pa-") => Some(5),
                    _ => None,
                };
                if let Some(k) = idx { found[k] = true; break; }
            }
        }
    }
    Ok(Value::Array(ANGLES.into_iter().enumerate().filter(|&(k, _)| found[k]).map(|(_, n)| Value::String(n.to_string())).collect()))
}
