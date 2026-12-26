//! At a turn's FIRST tool call (the session's counters read `turn-open` with `turn-calls` still 0), a seat whose live,
//! CAPPED inbox watch is older than `beacons.rearm_in_turn_s` is told once per watcher to renew the watch beside its
//! next tool call, with the exact call of its own `beacons.arm_recipes` arm ([`fleetd_seats::wake::waiters::renew_in_turn`]).
//! The renewal rides a turn that runs anyway, so the watch's own expiry costs no idle turn; the arm's `--replace` swaps
//! the old wait for the new, so no second waiter stacks.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use fleetd_infra::pyjson::PyJson;
use fleetd_infra::json::truthy_opt;
use serde_json::Value;

/// Watchers this resident already told, `"<global>\0<seat>\0<pid>:<starttime>"` in said order; past the cap the oldest goes.
const SAID_MAX: usize = 4096;
static SAID: LazyLock<Mutex<(HashSet<String>, VecDeque<String>)>> =
    LazyLock::new(|| Mutex::new((HashSet::new(), VecDeque::new())));

pub(crate) fn census() -> fleetd_infra::heap::Reading {
    fleetd_infra::heap::Reading::new("hooks.watchrenew.said", "watchrenew.rs:SAID", "SAID_MAX (4096)")
        .bound(SAID_MAX)
        .read(&SAID, |r, (set, q)| {
            r.entries(set.len())
                .bytes(fleetd_infra::heap::bytes_of(set).saturating_add(fleetd_infra::heap::bytes_of(q)))
        })
}

/// `beacons.rearm_in_turn_s`'s shipped default (shipped_fleet.json): the catalog's own, used when no layer names it.
const REARM_DEFAULT_S: f64 = 900.0;

/// The watcher ids (`pid:starttime`, the beacon latch's epoch shape) of `seat`'s live, capped registry rows older than
/// `rearm_s` seconds at `now`. A row counts when its wait is still waiting (not ended, not `arming`/`deferring`), its
/// process runs in the incarnation the row names ([`fleetd_chat::beacons::alive`]), the wait declared an end
/// ([`fleetd_chat::beacons::cap_deadline`]: `waiter.timeout`, else `waiter.follow` at `beacons.lease_s`), and its `armed`
/// stamp is more than `rearm_s` old. An unreadable registry answers no watchers, never a guess.
fn old_watchers(global_dir: &Path, seat: &str, rearm_s: f64, now: f64, proc: &Path) -> Vec<String> {
    let dir = fleetd_chat::beacons::registry_dir(global_dir);
    let key = fleetd_chat::beacons::registry_key(seat);
    let chat = fleetd_chat::settings::Settings::new(global_dir);
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else { return out };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((stem, pid)) = fleetd_chat::beacons::row_name(&name) else { continue };
        if stem.to_lowercase() != key {
            continue;
        }
        let row = fleetd_chat::beacons::RegistryRow { name, stem, pid, mtime: 0.0 };
        let Some(body) = fleetd_chat::beacons::row_body(&dir, &row) else { continue };
        if body.get("ended").is_some_and(|v| !v.is_null())
            || body.get("phase").and_then(Value::as_str).is_some_and(|p| fleetd_chat::beacons::NOT_WAITING.contains(&p))
            || truthy_opt(body.get("unreadable"))
            || !fleetd_chat::beacons::alive(&body, proc)
            || fleetd_chat::beacons::cap_deadline(&body, &chat).is_none()
        {
            continue;
        }
        let Some(armed) = fleetd_infra::json::py_float(body.get("armed")) else { continue };
        if now - armed <= rearm_s {
            continue;
        }
        let Some(pid) = body.get("pid").and_then(Value::as_u64) else { continue };
        let start = body.get("starttime").and_then(Value::as_u64).map_or_else(String::new, |s| s.to_string());
        out.push(format!("{pid}:{start}"));
    }
    out
}

/// Whether this call is its session's first tool call of the open turn: counters.json reads `turn-open` with
/// `turn-calls` still 0 (turn_open resets it at the prompt; each recorded PostToolUse adds one). No counters, no open
/// turn, or calls already counted: not the first — never a guess.
fn first_tool_call(global_dir: &Path, session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    let path = crate::settle::session_dir(global_dir, session).join("counters.json");
    let Some(doc) = crate::settle::read_counters(&path) else { return false };
    fleetd_infra::pyjson::truthy_opt(doc.get("turn-open")) && py_int(doc.get("turn-calls")) == 0
}

/// `record.py_int`'s read of a counters member.
fn py_int(v: Option<&PyJson>) -> i64 {
    match v {
        Some(PyJson::Bool(b)) => i64::from(*b),
        Some(PyJson::Int(d)) => d.trim().parse().unwrap_or(0),
        Some(PyJson::Float(f)) => *f as i64,
        Some(PyJson::Str(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Mark `watchers` said for `seat` under `global_dir`; the keys this call newly said, oldest evicted past [`SAID_MAX`].
fn mark_said(global_dir: &Path, seat: &str, watchers: &[String]) -> Vec<String> {
    let mut held = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let mut fresh = Vec::new();
    for watcher in watchers {
        let key = format!("{}\0{}\0{watcher}", global_dir.display(), seat.to_lowercase());
        if held.0.insert(key.clone()) {
            held.1.push_back(key);
            while held.1.len() > SAID_MAX {
                if let Some(old) = held.1.pop_front() {
                    held.0.remove(&old);
                }
            }
            fresh.push(watcher.clone());
        }
    }
    fresh
}

/// The one line a PreToolUse answer adds at a turn's first tool call while the seat's live watch is older than
/// `beacons.rearm_in_turn_s`, or None. `seat` resolves lazily — it is read only once the cheap gates pass (the setting
/// on, the first tool call, an old watcher standing). Every qualifying watcher is marked said and the line is said once
/// for them all: it names no watcher, and the arm's `--replace` swaps whichever wait is live.
pub fn note(
    global_dir: &Path,
    front_root: &Path,
    session: &str,
    settings: &BTreeMap<String, Value>,
    now: f64,
    seat: &dyn Fn() -> Option<String>,
) -> Option<String> {
    let rearm_s = settings.get("beacons.rearm_in_turn_s").and_then(Value::as_f64).unwrap_or(REARM_DEFAULT_S);
    if rearm_s <= 0.0 || !first_tool_call(global_dir, session) {
        return None;
    }
    let seat = seat()?.trim().to_string();
    if seat.is_empty() {
        return None;
    }
    let watchers = old_watchers(global_dir, &seat, rearm_s, now, Path::new("/proc"));
    if watchers.is_empty() || mark_said(global_dir, &seat, &watchers).is_empty() {
        return None;
    }
    // The seat's own arm (wake.rs beacon_arm over its register record): the recipe its harness was taught, so the line
    // names the exact call the seat would arm anyway — Monitor for a recipe that follows, the background task else.
    let register = fleetd_seats::record::Register::new(front_root.join("seats"), global_dir.join("seats"))
        .with_global_dir(global_dir.to_path_buf());
    let record = register.peek_map(&seat).ok().flatten();
    let names = record.as_ref().map(fleetd_seats::recipe::arm_names).unwrap_or_default();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let arm = fleetd_seats::wake::waiters::beacon_arm(&names, &seat, &|key| match key {
        "beacons.arm_recipes" => settings.get(key).cloned().or_else(|| Some(serde_json::json!(fleetd_seats::wake::waiters::shipped_arm_recipes()))),
        _ => settings.get(key).cloned(),
    });
    Some(fleetd_seats::wake::waiters::renew_in_turn(&arm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn proc_starttime(pid: u32) -> u64 {
        let raw = std::fs::read(format!("/proc/{pid}/stat")).expect("own stat");
        let text = String::from_utf8_lossy(&raw);
        let rest = text.rsplit_once(')').expect("stat fields").1;
        rest.split_whitespace().nth(19).and_then(|s| s.parse().ok()).expect("starttime")
    }

    /// A registry row for `seat` naming this test process as the waiter: alive by `beacons::alive`'s own read.
    fn write_row(global: &Path, seat: &str, armed_age_s: f64, follow: bool, now: f64) {
        let dir = fleetd_chat::beacons::registry_dir(global);
        std::fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let row = json!({
            "seat": seat, "pid": pid, "starttime": proc_starttime(pid), "session": "s1",
            "armed": now - armed_age_s, "phase": "waiting",
            "waiter": {"follow": follow, "room": "main"},
        });
        std::fs::write(dir.join(format!("{}.{pid}.json", fleetd_chat::beacons::registry_key(seat))), serde_json::to_vec(&row).unwrap()).unwrap();
    }

    fn counters(global: &Path, session: &str, calls: i64) {
        let dir = crate::settle::session_dir(global, session);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("counters.json"), serde_json::to_vec(&json!({"turn-open": 1, "turn-calls": calls})).unwrap()).unwrap();
    }

    fn record(front: &Path, seat: &str) {
        let dir = front.join("seats");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{seat}.json")), serde_json::to_vec(&json!({"harness": "claude-native"})).unwrap()).unwrap();
    }

    #[test]
    fn an_old_capped_watch_earns_one_line_once() {
        let root = std::env::temp_dir().join(format!("g5-watchrenew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, front) = (root.join("global"), root.join("front"));
        std::fs::create_dir_all(&global).unwrap();
        let seat = format!("seat-{}", std::process::id());
        let now = 1_800_000_000.0;
        write_row(&global, &seat, 2000.0, true, now);
        counters(&global, "s1", 0);
        record(&front, &seat);
        let settings = BTreeMap::new();
        let seat_of = || Some(seat.clone());
        let line = note(&global, &front, "s1", &settings, now, &seat_of).expect("an old capped watch earns the line");
        assert!(line.starts_with("renew your inbox watch beside your next tool call: "), "{line}");
        assert!(line.contains("Monitor(command:"), "the seat's own warm arm: {line}");
        assert!(line.contains("--replace"), "the arm replaces the old wait: {line}");
        assert_eq!(note(&global, &front, "s1", &settings, now, &seat_of), None, "once per watcher, not again");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn young_helper_and_uncapped_earn_none() {
        let root = std::env::temp_dir().join(format!("g5-watchrenew-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, front) = (root.join("global"), root.join("front"));
        std::fs::create_dir_all(&global).unwrap();
        let now = 1_800_000_000.0;
        let settings = BTreeMap::new();
        let seat_of = || Some("seat-x".to_string());
        // A young capped watch: under the threshold.
        let young = format!("young-{}", std::process::id());
        write_row(&global, &young, 60.0, true, now);
        counters(&global, "s1", 0);
        assert_eq!(note(&global, &front, "s1", &settings, now, &|| Some(young.clone())), None, "a young watch earns nothing");
        // An old watch with no declared end (the background one-shot): no cap_deadline, no line.
        let plain = format!("plain-{}", std::process::id());
        write_row(&global, &plain, 2000.0, false, now);
        assert_eq!(note(&global, &front, "s1", &settings, now, &|| Some(plain.clone())), None, "a wait with no end earns nothing");
        // The setting off.
        write_row(&global, &plain, 2000.0, true, now);
        let mut off = BTreeMap::new();
        off.insert("beacons.rearm_in_turn_s".to_string(), json!(0));
        assert_eq!(note(&global, &front, "s1", &off, now, &seat_of), None, "0 turns the line off");
        // Not the turn's first tool call.
        counters(&global, "s2", 3);
        let busy = format!("busy-{}", std::process::id());
        write_row(&global, &busy, 2000.0, true, now);
        assert_eq!(note(&global, &front, "s2", &settings, now, &|| Some(busy.clone())), None, "a later tool call earns nothing");
        // No seat resolved.
        counters(&global, "s3", 0);
        assert_eq!(note(&global, &front, "s3", &settings, now, &|| None), None, "no caller, no line");
        let _ = std::fs::remove_dir_all(&root);
    }
}
