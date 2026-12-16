//! Duty 4 red-cap gate and ask routing (gen3 land/lander.py and fleetd/landmeter.py).
//!
//! The target main's keeper ledger supplies the 24 h measurement; its current keeper record supplies the
//! open episodes. A dated, exactly repo-tagged Gen3 snapshot is only a fallback when the ledger is absent.
//!
//! Gen3 `land/lander.py:304` hardcoded a resting seat literal as `RED_CAP_LEAD`. Here, every red-cap
//! ask resolves its addressee from the land's project roster (role == "lead", skipping any RESTING
//! or archived seat), falling back to `land.red_cap.lead` and `land.red_cap.room` settings with
//! named defaults (`""` and `"fleet-rebuild"`). No literal seat is ever hardcoded, and a RESTING
//! seat is never addressed.

use super::super::ports::LandedStamp;
use super::cureproof;
use super::{checkout_root, common_gitdir, now, over, project_identity, realpath, refusal, repo_state_dir, round, short, train_root, Lander, Stop};
use crate::keeper::{escalation::seat_ok, mainstate, Conf as KeeperConf};
use crate::watch::views::spans;
use fleetd_infra::child::{capped, QUIET_GIT};
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::lines::Lines;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Fallback seat addressed by red-cap asks when no active project roster lead resolves; empty by default.
pub(crate) const LEAD_KEY: &str = "land.red_cap.lead";
/// Fallback room for red-cap asks when neither the project nor its lead roster entry names a room.
pub(crate) const ROOM_KEY: &str = "land.red_cap.room";
/// Named defaults for `land.red_cap.lead` and `land.red_cap.room` (never a hardcoded seat name).
pub(crate) const DEFAULT_LEAD: &str = "";
pub(crate) const DEFAULT_ROOM: &str = "";
/// Red-minutes cap setting named in ask wording (gen3 land/lander.py `RED_CAP_KEY`).
pub(crate) const RED_CAP_KEY: &str = "land.red_minutes_cap_per_day";
/// Compatibility verdict and ask-once latch under `<fleet_home>/_global/.state/`.
pub(crate) const RED_CAP_FILE: &str = "land-red-cap.json";
pub(crate) const RED_CAP_ASKED: &str = "land-red-cap.asked";
/// gen3 `land/pushtrain.py:hold` (82669d1a2325): the held slots live in their own dir under the project's land state dir,
/// and each carries `held: "red cap"` — the marker the resident driver reads once the meter reads the cap open.
const HELD_DIR: &str = "red-cap-held";
const HELD: &str = "held";
const RED_CAP_HELD: &str = "red cap";
/// gen3 `pushtrain.WHY_CHARS`: the cap's words are truncated on the slot, so a long refusal cannot fill the queue.
const WHY_CHARS: usize = 400;
const DAY: f64 = 86_400.0;
// Bound this preflight read like the keeper's own push-counter tail. Truncation is never evidence of under-cap main.
const VERDICT_TAIL_BYTES: u64 = 8 * 1024 * 1024;

/// gen3 land/reads.py red_cap_door: what the red cap does to a land that is not a --fix, the ONE predicate the land path
/// and the land meter's answer (fleetd-gates watch/cap.rs) share. `halts` None: the cap has no answer.
pub(crate) struct Door<'a> {
    pub halts: Option<bool>,
    pub word: &'static str,
    pub reason: Option<String>,
    pub owned: Vec<&'a Value>,
}

pub(crate) fn red_cap_door<'a>(breached: Option<bool>, episodes: &[&'a Value], unread: Option<&str>, enrolled: bool, project: Option<&str>) -> Door<'a> {
    let door = |halts, word, reason: Option<String>| Door { halts, word, reason, owned: Vec::new() };
    let owned: Vec<&Value> = episodes.iter().copied().filter(|e| e.get("seat").is_some_and(|s| !s.is_null() && s != "" && s != &json!(false))).collect();
    match breached {
        None => door(None, "UNKNOWN", Some("the red cap has no answer".into())),
        Some(false) => door(Some(false), "under", None),
        Some(true) if !enrolled => door(
            Some(false),
            "BREACHED, no keeper enrolled",
            Some(format!("no trunk keeper is enrolled{} ({})", project.map(|p| format!(" for {p}")).unwrap_or_default(), unread.unwrap_or("None"))),
        ),
        Some(true) if unread.is_some() => door(Some(false), "BREACHED, keeper UNKNOWN", Some(format!("the keeper's record does not read ({})", unread.unwrap_or("")))),
        Some(true) if episodes.is_empty() => door(Some(false), "BREACHED, no open episode", Some("the keeper's record holds no open red episode".into())),
        Some(true) if owned.is_empty() => door(Some(false), "BREACHED, unowned", Some("no open red episode names its owner".into())),
        Some(true) => Door { halts: Some(true), word: "BREACHED", reason: None, owned },
    }
}
const REST_DIR_KEY: &str = "seats.rest_dir";
const REST_DIR_DEFAULT: &str = ".state/seat-rest";
const ARCHIVE_DIR: &str = ".state/seat-archive";

fn read_json_optional(path: &Path) -> Result<Option<Value>, String> {
    match read_regular(path) {
        Ok(raw) => fleetd_infra::json::decode(&raw).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn read_settings_doc(home: &Path) -> Map<String, Value> {
    // fail-open-allow: gen3 settings override files read as empty defaults when absent or unreadable.
    read_regular(&home.join("_global").join("settings.json"))
        .ok()
        .and_then(|raw| fleetd_infra::json::decode(&raw).ok())
        .unwrap_or_default()
}

fn rest_dir(fleet_home: &Path, fleet_settings: &Map<String, Value>, at: f64) -> PathBuf {
    let global = fleet_home.join("_global");
    let custom = over(fleet_settings, REST_DIR_KEY, at)
        .and_then(Value::as_str)
        .filter(|raw| !raw.is_empty() && Path::new(raw).components().all(|c| matches!(c, Component::Normal(_))));
    global.join(custom.unwrap_or(REST_DIR_DEFAULT))
}

fn is_inactive_state(word: &str) -> bool {
    matches!(word.trim().to_ascii_lowercase().as_str(), "resting" | "archived" | "retired" | "gone")
}

/// gen3 land/lander.py `_cap_stop`'s owner clause: `@seat` and, when the seat owns it through a held cure lane rather
/// than a routing, that lane (`lane/<key>`), so the line names who is curing it and where.
fn named_owner(e: &Value) -> String {
    let seat = e.get("seat").and_then(Value::as_str).unwrap_or("");
    match e.get("claim").and_then(Value::as_str).filter(|c| !c.is_empty()) {
        Some(claim) => format!("@{seat} (lane/{claim})"),
        None => format!("@{seat}"),
    }
}

fn record_marks_inactive(obj: &Map<String, Value>) -> bool {
    if obj.get("resting").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let fields = [
        obj.get("state").and_then(Value::as_str),
        obj.get("verdict").and_then(Value::as_str),
        obj.get("attendance").and_then(|a| a.get("state")).and_then(Value::as_str),
        obj.get("beacon").and_then(|b| b.get("verdict")).and_then(Value::as_str),
    ];
    fields.into_iter().flatten().any(is_inactive_state)
}

/// True when `seat` has an active or unreadable rest record, an active archive record, or an
/// inactive/RESTING state in the chat roster or seat register. Unreadable rest/archive files fail
/// closed so a RESTING seat is never addressed.
fn seat_resting(fleet_home: &Path, fleet_settings: &Map<String, Value>, roster_docs: &[Map<String, Value>], seat: &str, at: f64) -> bool {
    let lower = seat.to_ascii_lowercase();
    let rest_file = rest_dir(fleet_home, fleet_settings, at).join(format!("{lower}.json"));
    match read_json_optional(&rest_file) {
        Ok(None) => {}
        Err(_) => return true,
        Ok(Some(Value::Object(obj))) => {
            let ended = obj.get("ended").is_some_and(|v| !v.is_null());
            let expired = obj.get("until").and_then(Value::as_f64).is_some_and(|u| u.is_finite() && at >= u);
            if !ended && !expired {
                return true;
            }
        }
        Ok(Some(_)) => return true,
    }
    let archive_file = fleet_home.join("_global").join(ARCHIVE_DIR).join(format!("{lower}.json"));
    match read_json_optional(&archive_file) {
        Ok(None) => {}
        Err(_) => return true,
        Ok(Some(Value::Object(obj))) if obj.get("ended").is_none_or(Value::is_null) => return true,
        Ok(Some(Value::Object(_))) => {}
        Ok(Some(_)) => return true,
    }
    for doc in roster_docs {
        for (name, val) in doc {
            if name.eq_ignore_ascii_case(seat) {
                if let Some(obj) = val.as_object() {
                    if record_marks_inactive(obj) {
                        return true;
                    }
                }
            }
        }
    }
    let global = fleet_home.join("_global");
    for dir in [global.join("seats"), global.join("fleetd-front").join("seats")] {
        for candidate in [format!("{seat}.json"), format!("{lower}.json")] {
            if let Ok(Some(Value::Object(obj))) = read_json_optional(&dir.join(candidate)) {
                if record_marks_inactive(&obj) {
                    return true;
                }
            }
        }
    }
    false
}

fn load_roster_docs(fleet_home: &Path) -> Vec<Map<String, Value>> {
    let global = fleet_home.join("_global");
    let paths = [global.join("chat/.roster.json"), global.join("fleetd-front/chat/.roster.json"), global.join(".roster.json")];
    let mut out = Vec::new();
    for path in paths {
        // Stat-keyed (gate-2 read rate): the roster holds by stamp between land passes; a missing or
        // non-object file still simply contributes no doc, as `read_json_optional`'s `Ok` filter did.
        if let Ok(bytes) = fleetd_infra::filecache::read_bounded(&path, 16 << 20) {
            if let Ok(Value::Object(map)) = fleetd_infra::json::decode(&bytes) {
                out.push(map);
            }
        }
    }
    out
}

fn same_repo(root: &Path, root_common: Option<&Path>, root_id: &str, rec_path: &Path) -> bool {
    let rec_real = realpath(rec_path);
    if let (Some(rc), Some(pc)) = (root_common, checkout_root(&rec_real).and_then(|c| common_gitdir(&c))) {
        return rc == pc.as_path();
    }
    rec_real == realpath(root) || project_identity(&rec_real) == root_id
}

/// Resolve `(project_name, rec_path, optional_project_room)` for `root` from `<fleet_home>/_global/registry.json`.
fn project_of(fleet_home: &Path, root: &Path) -> Option<(String, String, Option<String>)> {
    let Ok(Some(Value::Object(reg))) = read_json_optional(&fleet_home.join("_global/registry.json")) else {
        return None;
    };
    let projects = reg.get("projects").and_then(Value::as_object)?;
    let root_common = checkout_root(root).and_then(|c| common_gitdir(&c));
    let root_id = project_identity(root);
    let mut names: Vec<&String> = projects.keys().collect();
    names.sort();
    for name in names {
        let Some(rec) = projects.get(name).and_then(Value::as_object) else { continue };
        let Some(path) = rec.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        if same_repo(root, root_common.as_deref(), &root_id, Path::new(path)) {
            let room = rec.get("room").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            return Some((name.clone(), path.to_owned(), room));
        }
    }
    None
}

fn push_candidate(out: &mut Vec<(String, Option<String>)>, seen: &mut HashSet<String>, seat: &str, room: Option<String>) {
    let clean = seat.trim();
    if seat_ok(clean) && seen.insert(clean.to_ascii_lowercase()) {
        out.push((clean.to_owned(), room));
    }
}

fn role_is_lead(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|r| r.trim().eq_ignore_ascii_case("lead"))
}

/// Candidate `(seat, optional_room)` leads for `project` from authored team, chat roster, and seat register.
fn roster_leads(
    fleet_home: &Path,
    fab_home: &Path,
    project: &str,
    rec_path: &str,
    roster_docs: &[Map<String, Value>],
) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for auth_path in [fleet_home.join("_global/registry-authored.json"), fab_home.join("_global/registry-authored.json")] {
        let Ok(Some(Value::Object(doc))) = read_json_optional(&auth_path) else { continue };
        let Some(projects) = doc.get("projects").and_then(Value::as_object) else { continue };
        let stamped = format!("{project}/{}", &fleetd_infra::crypto::sha1_hex(rec_path.as_bytes())[..8]);
        for key in [project, stamped.as_str()] {
            let Some(members) = projects.get(key).and_then(|p| p.get("team")).and_then(|t| t.get("members")).and_then(Value::as_array) else {
                continue;
            };
            for m in members {
                if role_is_lead(m.get("role")) {
                    if let Some(seat) = m.get("seat").and_then(Value::as_str) {
                        push_candidate(&mut out, &mut seen, seat, None);
                    }
                }
            }
        }
    }
    for doc in roster_docs {
        let mut names: Vec<&String> = doc.keys().collect();
        names.sort();
        for seat in names {
            let Some(obj) = doc.get(seat).and_then(Value::as_object) else { continue };
            if obj.get("project").and_then(Value::as_str) == Some(project) && role_is_lead(obj.get("role")) {
                let room = obj.get("room").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
                push_candidate(&mut out, &mut seen, seat, room);
            }
        }
    }
    let global = fleet_home.join("_global");
    for dir in [global.join("seats"), global.join("fleetd-front/seats")] {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
        files.sort();
        for file in files {
            let Ok(Some(Value::Object(obj))) = read_json_optional(&file) else { continue };
            if obj.get("project").and_then(Value::as_str) == Some(project) && role_is_lead(obj.get("role")) {
                let seat = obj
                    .get("seat")
                    .and_then(Value::as_str)
                    .or_else(|| file.file_stem().and_then(|s| s.to_str()))
                    .unwrap_or("");
                let room = obj.get("room").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
                push_candidate(&mut out, &mut seen, seat, room);
            }
        }
    }
    out
}

/// Resolve `(lead, room)` for a red-cap ask: active non-RESTING project roster lead first,
/// falling back to `land.red_cap.lead` and `land.red_cap.room` settings with named defaults.
pub(super) fn resolve_addressee(fleet_home: &Path, fab_home: &Path, root: &Path, at: f64) -> Option<(String, String)> {
    let fleet_doc = read_settings_doc(fleet_home);
    let fab_doc = read_settings_doc(fab_home);
    let pick = |key: &str| over(&fleet_doc, key, at).or_else(|| over(&fab_doc, key, at));
    let configured_room = match pick(ROOM_KEY) {
        Some(Value::String(s)) => s.trim().to_owned(),
        _ => DEFAULT_ROOM.to_owned(),
    };
    let roster_docs = load_roster_docs(fleet_home);
    if let Some((project, rec_path, project_room)) = project_of(fleet_home, root) {
        for (seat, entry_room) in roster_leads(fleet_home, fab_home, &project, &rec_path, &roster_docs) {
            if !seat_resting(fleet_home, &fleet_doc, &roster_docs, &seat, at) {
                let room = project_room.clone().or(entry_room).unwrap_or_else(|| configured_room.clone());
                return (!room.is_empty()).then_some((seat, room));
            }
        }
    }
    let fallback_lead = pick(LEAD_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or(DEFAULT_LEAD)
        .to_owned();
    if fallback_lead.is_empty() || !seat_ok(&fallback_lead) || seat_resting(fleet_home, &fleet_doc, &roster_docs, &fallback_lead, at) {
        return None;
    }
    (!configured_room.is_empty()).then_some((fallback_lead, configured_room))
}

fn clock_day_hm(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (_, month, day) = fleetd_infra::time::civil_from_days(days);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    format!("{month:02}-{day:02} {hour:02}:{min:02}Z")
}

fn cap_stop(why: &str, owned: &[Value], proof_why: Option<&str>) -> Stop {
    let named = owned
        .iter()
        .map(|e| {
            let tests: Vec<&str> = e
                .get("tests")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let tests_str = if tests.is_empty() { "?".to_owned() } else { tests.join(" ") };
            let from = e
                .get("subject")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    e.get("culprit")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|c| short(c).to_owned())
                })
                .or_else(|| {
                    e.get("claim")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|c| format!("lane/{c}"))
                })
                .unwrap_or_else(|| "no culprit yet".to_owned());
            let owner = named_owner(e);
            let deadline = e
                .get("deadline")
                .and_then(Value::as_f64)
                .filter(|d| d.is_finite())
                .map(|d| format!(" (fix by {})", clock_day_hm(d)))
                .unwrap_or_default();
            format!("{tests_str} from {from}, {owner}{deadline}")
        })
        .collect::<Vec<_>>()
        .join("; ");
    let suffix = proof_why.filter(|s| !s.is_empty()).map(|pw| format!("; {pw}")).unwrap_or_default();
    let msg = format!(
        "main has been red past {RED_CAP_KEY} ({why}): lands pause except fixes. Red: {named}. Fix the red on main and land with --fix, or wait until the red minutes are back under the cap (`fleet land meter`){suffix}"
    );
    let mut locus: BTreeSet<String> = owned
        .iter()
        .flat_map(|e| e.get("tests").and_then(Value::as_array).into_iter().flatten())
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if locus.is_empty() {
        for e in owned {
            if let Some(c) = e.get("culprit").and_then(Value::as_str) {
                locus.insert(c.to_owned());
            }
        }
    }
    let locus_vec: Vec<String> = locus.into_iter().collect();
    let witness = refusal(
        "red-cap",
        &msg,
        &locus_vec,
        Some(json!({"fleet land meter": format!("under {RED_CAP_KEY}")})),
        Some("fleet land --fix --apply".to_owned()),
        &[],
    );
    Stop::with("red-cap", msg, witness)
}

/// The keeper record's OPEN red episodes plus the one a published RED owes while no attribution pass has journalled it
/// yet (gen3 land/reads.py red_episodes); red_cap_halt and red_cap_check both read them, then claim_owners.
fn open_red_episodes(state: &Map<String, Value>) -> Vec<Value> {
    let book: Vec<Value> = state.get("converge").and_then(|c| c.get("episodes")).and_then(Value::as_array).cloned().unwrap_or_default();
    let mut open: Vec<Value> = book.iter().filter(|e| e.get("state").and_then(Value::as_str) == Some("OPEN")).cloned().collect();
    open.extend(super::redread::owed_episode(state.get("judged").and_then(Value::as_object), &book));
    open
}

struct CapEvidence {
    mine: String,
    keeper_path: PathBuf,
    keeper: Result<Option<Map<String, Value>>, String>,
    breached: Option<bool>,
    why: String,
}

/// The keeper ledger keeps raw counts beside `mainstate::view`'s colour and reason, not the test lists.
/// Charge them as Gen3 `land/mainstate.py:ledger_charge` does, including partial reads and load-confounded reds.
pub(crate) fn ledger_charge(row: &Value, colour: &str) -> Option<(u64, u64)> {
    let (red, unread) = (row["red"].as_u64()?, row["unread"].as_u64()?);
    let why = row["why"].as_str().unwrap_or("");
    Some(match colour {
        "RED" if red > 0 => (red, 0),
        "GREEN" | "PROVISIONAL" => (0, 0),
        "UNKNOWN" if why.contains(" module(s) unread") || why.contains(" red(s) confirmed only under load") => {
            let pressed = why.split("; ").find_map(|s| s.strip_suffix(" red(s) confirmed only under load")?.parse::<u64>().ok()).unwrap_or(0).min(red);
            (red - pressed, unread.saturating_add(pressed).max(u64::from(red == pressed)))
        }
        "UNKNOWN" if red > 0 && why != "incomplete keeper publication" => (red, 0),
        "UNKNOWN" => (0, 1),
        _ => return None,
    })
}

/// `None` means the authoritative ledger is absent, the only case that permits a legacy cap answer.
fn keeper_cap(path: &Path, mine: &str, judged: Option<&Value>, at: f64, fab_home: &Path) -> Result<Option<(bool, String)>, String> {
    let file = match open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular verdict ledger".into());
    }
    let mut lines = Lines::tail(file, meta.len(), VERDICT_TAIL_BYTES).map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    let mut prior = None;
    let mut last = None;
    while let Some(line) = lines.next_line().map_err(|e| e.to_string())? {
        if !line.terminated || line.over_long {
            return Err("torn or oversized verdict row".into());
        }
        if line.bytes().iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let row: Value = fleetd_infra::json::decode(line.bytes()).map_err(|e| e.to_string())?;
        if row.get("repo").is_some_and(|r| r.as_str() != Some(mine)) {
            return Err("verdict names another repository".into());
        }
        match row["current"].as_bool() {
            Some(false) => continue, // superseded passes are not transitions of main
            Some(true) => (),
            None => return Err("verdict does not say whether it was current".into()),
        }
        let stamp = row["published_at"].as_f64().filter(|&ts| ts > 0.0 && ts <= at).ok_or("invalid publication time")?;
        let sha = row["sha"].as_str().filter(|s| super::is_oid(s)).ok_or("invalid judged commit")?;
        let colour = row["verdict"].as_str().unwrap_or("");
        let charge = ledger_charge(&row, colour).ok_or("unreadable keeper verdict counts or colour")?;
        if last.as_ref().is_none_or(|(ts, _, _)| stamp >= *ts) {
            last = Some((stamp, sha.to_owned(), colour.to_owned()));
        }
        if stamp <= at - DAY {
            if prior.is_none_or(|(ts, _)| stamp >= ts) {
                prior = Some((stamp, charge));
            }
        } else {
            rows.push((stamp, charge));
        }
    }
    let (stamp, tip, colour) = last.ok_or("no current keeper verdict")?;
    let matches_head = judged.is_some_and(|j| j["sha"].as_str() == Some(tip.as_str()) && j["published_at"].as_f64() == Some(stamp));
    if !matches_head {
        return Err("stale verdict ledger: its latest publication does not match the keeper's current record".into());
    }
    // The last transition before the window still charges time inside it, as in Gen3 spans.
    // An owned red that has never been cleared must not stop counting after 24 hours.
    if meta.len() > VERDICT_TAIL_BYTES && prior.is_none() {
        return Err("bounded verdict tail does not reach the start of the 24 h window".into());
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (red_s, unknown_s, covered_s, _) = spans(prior.into_iter().chain(rows), at - DAY, at);
    if covered_s <= 0.0 {
        return Err("no keeper coverage in the last 24 h".into());
    }
    if covered_s - unknown_s <= 0.0 {
        return Err("no measured keeper verdict in the last 24 h (only UNKNOWN coverage)".into());
    }
    // One trailing day never prorates partial coverage up to a full day (Gen3 Meter._judge_cap_reading).
    let mins = round(red_s / 60.0, 1);
    let limit = super::meter::MeterSettings::read(fab_home, at).red_min_per_day;
    let over_cap = mins > limit as f64;
    let mut current = colour.as_str();
    if over_cap && current == "GREEN" {
        let bounds = KeeperConf::read(fab_home).freshness_bounds();
        if !judged.is_some_and(|j| mainstate::freshness(j, at, Some(&bounds), &mainstate::Lands::Ungraded).state == "fresh") {
            current = "UNKNOWN";
        }
    }
    let breached = over_cap && current != "GREEN";
    let why = format!(
        "main red {mins:.0} min in the last 24 h ({:.1} h covered) on {mine}, cap {RED_CAP_KEY} {limit}; current keeper: {current}",
        covered_s / 3600.0
    );
    Ok(Some((breached, why)))
}

impl Lander {
    pub(super) fn red_cap_active(&self) -> bool {
        // The keeper's repo-scoped authority does not depend on having a room writer or a global snapshot.
        true
    }

    fn red_cap_evidence(&self, root: &Path) -> CapEvidence {
        let at = now();
        let mine = project_identity(root);
        let train = train_root(root, &self.fleet_home);
        let dir = repo_state_dir(&self.fab_home, &train);
        let keeper_path = dir.join(".state/trunk-keeper.json");
        // repo_state_dir also serves transitional callers that allow an untagged basename directory.
        // A cap must never borrow another checkout's history or episodes from that alias.
        if dir.is_symlink() || dir.join(".state").is_symlink() || (dir == self.fab_home.join(train.file_name().unwrap_or_default())
            && !read_regular(&dir.join(".repo-id")).ok().is_some_and(|tag| std::str::from_utf8(&tag).is_ok_and(|s| s.trim() == mine))) {
            let why = format!("{} is not bound to {mine}", dir.display());
            return CapEvidence { mine, keeper_path, keeper: Err(why.clone()), breached: None, why };
        }
        let keeper = read_json_optional(&keeper_path).and_then(|doc| match doc {
            None => Ok(None),
            Some(Value::Object(state)) if state.get("repo").is_none_or(|r| r.as_str() == Some(mine.as_str())) => Ok(Some(state)),
            Some(_) => Err(format!("{} is not a keeper record for {mine}", keeper_path.display())),
        });
        let verdict = (|| {
            let judged = keeper.as_ref().map_err(Clone::clone)?.as_ref().and_then(|s| s.get("judged"));
            let ledger = dir.join(".state/trunk-keeper.verdicts.jsonl");
            if let Some((breached, why)) = keeper_cap(&ledger, &mine, judged, at, &self.fab_home).map_err(|e| format!("{}: {e}", ledger.display()))? {
                return Ok((Some(breached), why));
            }
            self.compatible_cap(&mine, judged, at)
        })();
        let (breached, why) = verdict.unwrap_or_else(|why| (None, why));
        CapEvidence { mine, keeper_path, keeper, breached, why }
    }

    fn compatible_cap(&self, mine: &str, judged: Option<&Value>, now: f64) -> Result<(Option<bool>, String), String> {
        let path = self.fleet_home.join("_global/.state").join(RED_CAP_FILE);
        let Some(got) = read_json_optional(&path)? else {
            // Preserve the unbound lander's quiet path when there has never been any cap evidence.
            if self.room_post.is_none() && judged.is_none() {
                return Ok((None, String::new()));
            }
            return Err(format!("no keeper verdict history or compatible red-cap answer for {mine}"));
        };
        if got["repo"].as_str() != Some(mine) {
            return Err(format!("legacy red-cap answer does not name this main ({mine})"));
        }
        let breached = match got.get("breached") {
            Some(Value::Null) => None,
            Some(Value::Bool(v)) => Some(*v),
            _ => return Err("legacy red-cap answer is not the land meter's shape".into()),
        };
        if breached.is_some() {
            let at = got.get("measured_at").unwrap_or(&got["at"]).as_f64().ok_or("undated legacy red-cap answer")?;
            let newer = judged.and_then(|j| j["published_at"].as_f64()).is_some_and(|ts| ts > at);
            if !(now - DAY < at && at <= now) || newer {
                return Err(format!("stale legacy red-cap answer for {mine}"));
            }
        }
        Ok((breached, got["why"].as_str().filter(|s| !s.is_empty()).unwrap_or("legacy meter gave no reason").to_owned()))
    }

    /// Post `question` once to the resolved active lead in its room; never addresses a RESTING seat.
    pub(super) fn ask_red_cap_lead(&self, root: &Path, question: &str) {
        let asked_path = self.fleet_home.join("_global").join(".state").join(RED_CAP_ASKED);
        if let Ok(bytes) = read_regular(&asked_path) {
            if bytes == question.as_bytes() {
                return;
            }
        }
        let Some((lead, room)) = resolve_addressee(&self.fleet_home, &self.fab_home, root, now()) else {
            return;
        };
        let Some(door) = &self.room_post else { return };
        let text = format!("[ACT] @{lead} fleet land: {question}");
        let digest = fleetd_infra::crypto::sha256_hex(format!("{room}\0{lead}\0{question}").as_bytes());
        let key = format!("red-cap-ask/{}", &digest[..16]);
        if door.post(&room, &text, &key).is_ok() {
            if let Some(dir) = asked_path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = replace_atomic(&asked_path, question.as_bytes(), ReplaceOptions { mode: 0o600 });
        }
    }

    /// Fast pre-fetch red-cap gate (gen3 `land/lander.py:red_cap_halt`): returns the refusal reason when an ordinary
    /// land (no `--fix`) is certain to halt before any git/fetch work, or `None` when under cap, UNKNOWN, another
    /// main, unowned, or every owned episode carries a native cure witness in `lands.jsonl` (deferring to `on_main`).
    pub fn red_cap_halt(&self, root: &Path, row: Option<&mut Map<String, Value>>) -> Option<String> {
        crate::land::git::with_env(&self.git_env, || self.red_cap_halt_inner(root, row))
    }

    fn red_cap_halt_inner(&self, root: &Path, row: Option<&mut Map<String, Value>>) -> Option<String> {
        let CapEvidence { breached, why, keeper, .. } = self.red_cap_evidence(root);
        if breached != Some(true) {
            return None;
        }
        let Ok(Some(state)) = keeper else {
            return None;
        };
        // The same owners red_cap_check reads (gen3 land/reads.py red_episodes + claim_owners): the OPEN episodes plus the
        // one a published RED owes, a seatless one owned by the holder of a live cure-lane lease. A seat-only read here
        // disagreed with the check: a red owned through its cure lane halted nothing on this fast path.
        let owned = super::redread::claim_owners(&open_red_episodes(&state), self, Some(root));
        if owned.is_empty() || cureproof::witnessed(&self.state_dir(root), &owned) {
            return None;
        }
        if let Some(r) = row {
            r.insert("red_cap".into(), json!("BREACHED"));
            r.insert(
                "red_episodes".into(),
                Value::Array(
                    owned
                        .iter()
                        .map(|e| json!({"culprit": e.get("culprit").cloned().unwrap_or(Value::Null), "seat": e.get("seat").cloned().unwrap_or(Value::Null)}))
                        .collect(),
                ),
            );
        }
        Some(cap_stop(&why, &owned, None).why)
    }

    /// gen3 `land/pushtrain.py:hold` (RED CAP FIRST, 82669d1a2325): the land this halt refuses queues its tip HELD instead
    /// of ending, so the seat does not run `fleet land --apply` again by hand once the cap opens. The slot is a file in the
    /// project's land state dir: no process (`pid` null — the land that wrote it ends now), no receipt (it was never
    /// proved, and it is not proved while held), and the cap's own words. A tip already held keeps its one slot and its
    /// place. The resident driver reads it once the meter reads the cap open and boards it, running the gates this land
    /// skipped, so its seat runs nothing again.
    ///
    /// -> the slot's id. `None` when the slot could not be written: a held queue is a convenience, and a land the cap
    /// refuses is still refused when its ticket could not be queued, so the write's failure is a note, never a second refusal.
    pub(crate) fn hold_at_red_cap(&self, root: &Path, tip: &str, lane: &str, why: &str) -> Option<String> {
        let dir = self.state_dir(root);
        let held_dir = dir.join(HELD_DIR);
        std::fs::create_dir_all(&held_dir).ok()?;
        // The tip's own slot: a tip already held keeps its one slot and its place, and a second refused land of the same
        // tip rewrites it rather than queueing a second ticket.
        let id = format!("{}-{}", short(tip), &fleetd_infra::crypto::sha256_hex(tip.as_bytes())[..12]);
        let doc = json!({
            "id": id,
            "tip": tip,
            "lane": lane,
            "pid": Value::Null,
            "ts": now(),
            "receipt": Value::Null,
            "fix": false,
            HELD: RED_CAP_HELD,
            "held_why": why.chars().take(WHY_CHARS).collect::<String>(),
        });
        let path = held_dir.join(format!("{id}.json"));
        replace_atomic(
            &path,
            fleetd_infra::pyjson::dumps_value(&doc, None, true).as_bytes(),
            ReplaceOptions { mode: 0o600 },
        )
        .ok()?;
        Some(id)
    }

    /// The project's land state dir for a held slot, the same dir the land record writes (`state_dir`).
    pub fn held_dir(&self, root: &Path) -> PathBuf {
        self.state_dir(root).join(HELD_DIR)
    }

    /// The tips waiting in the held dir, oldest first: `(id, tip)`. A slot that will not parse is skipped, not fatal —
    /// the reader of a convenience queue never fails the land that reads it.
    fn held_slots(&self, root: &Path) -> Vec<(String, String)> {
        let dir = self.held_dir(root);
        let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
        let mut slots: Vec<(f64, String, String)> = Vec::new();
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") || name.starts_with('.') {
                continue;
            }
            // The slot's bytes through the same reader the land record uses: a regular file read without following a link,
            // so a FIFO swapped into the held dir cannot hang the land that announces it.
            let Ok(bytes) = fleetd_infra::fs::read_regular(&ent.path()) else { continue };
            let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else { continue };
            let id = doc.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
            let tip = doc.get("tip").and_then(Value::as_str).unwrap_or_default().to_owned();
            if id.is_empty() || tip.is_empty() {
                continue;
            }
            let ts = doc.get("ts").and_then(Value::as_f64).unwrap_or_default();
            slots.push((ts, id, tip));
        }
        slots.sort_by(|a, b| a.0.total_cmp(&b.0));
        slots.into_iter().map(|(_, id, tip)| (id, tip)).collect()
    }

    /// What the held queue is holding, said to the land that found the cap open: gen3 82669d1a2325 holds a refused land
    /// for the driver, and a driver that never says so leaves the seat wondering whether its tip was lost. -> the lines
    /// for the land's notes, empty when nothing is held.
    pub fn announce_held(&self, root: &Path, out: &mut super::Answer) {
        let slots = self.held_slots(root);
        if slots.is_empty() {
            return;
        }
        let ids: Vec<&str> = slots.iter().map(|(id, _)| id.as_str()).collect();
        out.notes.push(format!(
            "fleet land: {} tip(s) held at the red cap are waiting for the cap to open: {}",
            slots.len(),
            ids.join(", ")
        ));
    }

    /// Check the red-cap meter verdict, ask the resolved lead once on UNKNOWN/blind/unowned states, and halt
    /// ordinary lands on an owned breached episode unless every episode has a witnessed cure on fetched main
    /// disjoint from this candidate's files (gen3 `land/lander.py:_red_cap`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn red_cap_check(
        &self,
        where_: &Path,
        root: &Path,
        base: &str,
        trunk_ref: &str,
        changed: &[String],
        fix: bool,
        row: &mut Map<String, Value>,
        say: &mut Vec<String>,
    ) -> Result<(), Stop> {
        let CapEvidence { mine, keeper_path, keeper, breached, why } = self.red_cap_evidence(root);
        match breached {
            None if why.is_empty() => Ok(()),
            None => {
                row.insert("red_cap".into(), json!("UNKNOWN"));
                say.push(format!("red cap: UNKNOWN ({why}); it halts nothing"));
                self.ask_red_cap_lead(root, &format!("the red cap is UNKNOWN ({why}), so no land halts on it; the keeper or the land meter is blind"));
                Ok(())
            }
            Some(false) => {
                row.insert("red_cap".into(), json!("under"));
                Ok(())
            }
            Some(true) => {
                if fix {
                    row.insert("red_cap".into(), json!("BREACHED"));
                    row.insert("fix".into(), json!(true));
                    say.push(format!("red cap: BREACHED ({why}); landing as a fix (--fix)"));
                    return Ok(());
                }
                let keeper = match keeper {
                    Ok(None) => {
                        row.insert("red_cap".into(), json!("BREACHED, no keeper enrolled"));
                        say.push(format!(
                            "red cap: BREACHED ({why}), but no trunk keeper is enrolled for {mine} ({} does not exist); it halts nothing",
                            keeper_path.display()
                        ));
                        return Ok(());
                    }
                    Ok(Some(state)) => Ok(state),
                    Err(unread) => Err(unread),
                };
                match keeper {
                    Err(unread) => {
                        row.insert("red_cap".into(), json!("BREACHED, keeper UNKNOWN"));
                        say.push(format!("red cap: BREACHED ({why}), but the keeper's record does not read ({unread}); it halts nothing"));
                        self.ask_red_cap_lead(
                            root,
                            &format!("main is past {RED_CAP_KEY} ({why}) and the keeper's record does not read ({unread}), so no land halts on a red episode; the keeper is blind"),
                        );
                        Ok(())
                    }
                    Ok(state) => {
                        // gen3 land/reads.py red_episodes + claim_owners (lane/gen5-cure-owns-red-1206-r1): the OPEN episodes plus the one a
                        // published RED owes while no attribution pass has journalled it yet; a seatless episode is owned by the holder of a
                        // LIVE fab work lease on its cure claim (lander/redread.rs).
                        let open = open_red_episodes(&state);
                        let owned = super::redread::claim_owners(&open, self, Some(root));
                        if open.is_empty() {
                            row.insert("red_cap".into(), json!("BREACHED, no open episode"));
                            say.push(format!("red cap: BREACHED ({why}), but the keeper's record holds no open red episode; it halts nothing"));
                            return Ok(());
                        }
                        if owned.is_empty() {
                            row.insert("red_cap".into(), json!("BREACHED, unowned"));
                            say.push(format!("red cap: BREACHED ({why}), but no open red episode names its owner; it halts nothing"));
                            self.ask_red_cap_lead(
                                root,
                                &format!("main is past {RED_CAP_KEY} ({why}) and no open red episode has an owner, so lands are not paused; route the red on main"),
                            );
                            return Ok(());
                        }
                        let (proved, proof_why, proof_bytes) =
                            cureproof::on_main(where_, &self.state_dir(root), &owned, base, changed, trunk_ref);
                        row.insert("cure_ledger_bytes".into(), json!(proof_bytes));
                        if !proved.is_empty() {
                            row.insert("cures_on_main".into(), Value::Object(proved.clone()));
                        }
                        let cured = !proved.is_empty()
                            && owned
                                .iter()
                                .all(|e| e.get("culprit").and_then(Value::as_str).is_some_and(|c| proved.contains_key(c)));
                        if cured && proof_why.is_none() {
                            row.insert("red_cap".into(), json!("BREACHED, cure on main, verdict pending"));
                            say.push(format!(
                                "red cap: BREACHED ({why}); cure on main, verdict pending; unrelated land proceeds, red files stay held"
                            ));
                            return Ok(());
                        }
                        if let Some(pw) = &proof_why {
                            row.insert("cure_evidence_why".into(), json!(pw));
                        }
                        row.insert(
                            "red_episodes".into(),
                            Value::Array(
                                owned
                                    .iter()
                                    .map(|e| json!({"culprit": e.get("culprit").cloned().unwrap_or(Value::Null), "seat": e.get("seat").cloned().unwrap_or(Value::Null)}))
                                    .collect(),
                            ),
                        );
                        if cured {
                            row.insert("red_cap".into(), json!("BREACHED, cure on main, held"));
                            let protected_all: BTreeSet<&str> = proved
                                .values()
                                .flat_map(|p| p.get("protected").and_then(Value::as_array).into_iter().flatten())
                                .filter_map(Value::as_str)
                                .collect();
                            let mut held: Vec<String> = changed
                                .iter()
                                .filter(|p| protected_all.contains(p.as_str()))
                                .cloned()
                                .collect();
                            held.sort();
                            held.dedup();
                            if held.is_empty() {
                                held = proved.keys().cloned().collect();
                            }
                            let shas: BTreeSet<String> = proved
                                .values()
                                .filter_map(|p| p.get("sha").and_then(Value::as_str))
                                .map(|s| short(s).to_owned())
                                .collect();
                            let shas_str = shas.into_iter().collect::<Vec<_>>().join(" ");
                            let touches = proof_why.as_deref().unwrap_or("").replacen("candidate touches", "touches", 1);
                            let msg = format!(
                                "the red on main is already cured by {shas_str} on main, its keeper verdict pending ({why}); this land is held only because it {touches}. Land it once the keeper judges past the cure (`fleet land meter`), or with --fix if it fixes that red"
                            );
                            let witness = refusal(
                                "red-cap",
                                &msg,
                                &held,
                                Some(json!({"fleet land meter": format!("under {RED_CAP_KEY}")})),
                                Some("fleet land --fix --apply".to_owned()),
                                &[],
                            );
                            return Err(Stop::with("red-cap", msg, witness));
                        }
                        row.insert("red_cap".into(), json!("BREACHED"));
                        Err(cap_stop(&why, &owned, proof_why.as_deref()))
                    }
                }
            }
        }
    }

    /// After-land task attach (`landed:`): resolves the task from `branch.<lane>.fabTask` or the lane name,
    /// stamps `landed` via duty 8's `TaskDoor` when `go_live` is declared, and posts ONE keyed `[ACT]` notice
    /// latched in `go-live-noticed` (gen3 `land/landed.py:after_land`). Report-only: never fails a landed push.
    pub(super) fn after_land_task_attach(
        &self,
        where_: &Path,
        root: &Path,
        seat: Option<&str>,
        row: &Map<String, Value>,
        say: &mut Vec<String>,
    ) -> Option<Value> {
        let door = self.tasks.as_ref()?;
        let lane = row.get("lane").and_then(Value::as_str).unwrap_or("");
        let (tid, task_why) = task_of_lane(where_, lane);
        let Some(tid) = tid else {
            let why = task_why.unwrap_or_else(|| "lane names no task".to_owned());
            say.push(format!("landed: no task: {why}"));
            return Some(json!({"task": Value::Null, "wrote": false, "noticed": false, "why": why}));
        };
        let head = row.get("head").and_then(Value::as_str).unwrap_or("");
        let tip = row.get("tip").and_then(Value::as_str);
        let rec = json!({
            "land": Value::Null,
            "sha": head,
            "lane": lane,
            "tip": tip,
            "ts": now(),
            "owner": seat,
            "role": "author",
        });
        let by = seat.filter(|s| !s.trim().is_empty()).unwrap_or("land");
        match door.stamp_landed(&tid, rec, by) {
            Ok(None) => None,
            Ok(Some(LandedStamp::NoGoLive { why })) => {
                say.push(format!(
                    "landed: {why} (a land owes a seen-working check only where the row says it must be seen live)"
                ));
                Some(json!({"task": tid, "wrote": false, "noticed": false, "why": why}))
            }
            Ok(Some(LandedStamp::Stamped { wrote, go_live, room, owner })) => {
                let mut noticed = false;
                let mut notice_why: Option<String> = None;
                let addressed = owner.as_deref().or(seat).map(str::trim).filter(|s| !s.is_empty());
                if addressed.is_none() {
                    notice_why = Some("land names no seat to address".to_owned());
                } else if let (Some(room), Some(to)) = (room.as_deref(), addressed) {
                    let latch = self.state_dir(root).join("go-live-noticed");
                    let key = format!("{tid} {head}");
                    let existing = match read_regular(&latch) {
                        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
                        Err(e) if e.kind() == ErrorKind::NotFound => Some(String::new()),
                        Err(e) => {
                            let why = format!("go-live-noticed latch does not read: {e}");
                            say.push(format!("landed: the notice in {room} was not posted: {why}"));
                            notice_why = Some(why);
                            None
                        }
                    };
                    if let Some(existing) = existing {
                        if existing.lines().any(|l| l.trim() == key) {
                            say.push(format!("landed: {tid}'s notice for {} was already posted", short(head)));
                        } else if let Some(post_door) = &self.room_post {
                            let text = format!(
                                "[ACT] @{to} {tid} LANDED-NOT-LIVE — {go_live}; landed by hand {} in lane {lane}",
                                short(head)
                            );
                            let digest = fleetd_infra::crypto::sha256_hex(format!("{room}\0{key}").as_bytes());
                            let post_key = format!("go-live-noticed/{}", &digest[..16]);
                            match post_door.post(room, &text, &post_key) {
                                Ok(()) => {
                                    noticed = true;
                                    if let Some(dir) = latch.parent() {
                                        let _ = std::fs::create_dir_all(dir);
                                    }
                                    let mut updated = existing;
                                    if !updated.is_empty() && !updated.ends_with('\n') {
                                        updated.push('\n');
                                    }
                                    updated.push_str(&key);
                                    updated.push('\n');
                                    let _ = replace_atomic(&latch, updated.as_bytes(), ReplaceOptions { mode: 0o600 });
                                    say.push(format!("landed: {tid} owes its go-live step; told @{to} in {room}"));
                                }
                                Err(e) => {
                                    say.push(format!("landed: the notice in {room} was not posted: {e}"));
                                    notice_why = Some(e);
                                }
                            }
                        } else {
                            notice_why = Some("no room post door is bound".to_owned());
                        }
                    }
                } else {
                    notice_why = Some(format!("{tid} is not a task id a room can be named for"));
                }
                Some(json!({"task": tid, "wrote": wrote, "noticed": noticed, "why": notice_why}))
            }
            Err(why) => {
                say.push(format!("landed: {tid} is UNKNOWN: {why}"));
                Some(json!({"task": tid, "wrote": false, "noticed": false, "why": why}))
            }
        }
    }
}

fn literal_task_from_lane(lane: &str) -> Option<String> {
    if let Some(pos) = lane.find("task/") {
        let rest = &lane[pos + 5..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return Some(format!("task/{digits}"));
        }
    }
    let tail = lane.strip_prefix("lane/").unwrap_or(lane);
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    if (5..=6).contains(&digits.len())
        && tail[digits.len()..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric())
    {
        return Some(format!("task/{digits}"));
    }
    None
}

fn task_of_lane(where_: &Path, lane: &str) -> (Option<String>, Option<String>) {
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT)
        .arg("-C")
        .arg(where_)
        .args(["config", "--get", &format!("branch.{lane}.fabTask")]);
    let stored = match capped(&mut cmd, None, Duration::from_secs(10), 4096) {
        Ok(out) if out.ok() => out.out_text().trim().to_owned(),
        _ => String::new(),
    };
    let literal = literal_task_from_lane(lane);
    if !stored.is_empty() {
        if let Some(ref lit) = literal {
            if lit != &stored {
                return (
                    None,
                    Some(format!(
                        "lane {lane} records {stored} and its name cites {lit}, so which task it serves is contradictory"
                    )),
                );
            }
        }
        return (Some(stored), None);
    }
    if let Some(lit) = literal {
        return (Some(lit), None);
    }
    (
        None,
        Some(format!(
            "lane {lane} records no task and its name cites none (a name cites one as a literal `task/N`, or by leading with its 5-6 digit number: `lane/12023-preview-retire`); a land attaches to its row when the lane records one (fab work claim LANE --task task/N, or git config branch.LANE.fabTask task/N) or its name cites one"
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_day_hm_matches_gen3_utc_format() {
        // 2025-11-24 16:00:00 UTC -> "11-24 16:00Z"
        assert_eq!(clock_day_hm(1764000000.0), "11-24 16:00Z");
    }

    #[test]
    fn fix_flag_bypasses_breached_red_cap_and_prints_line() {
        let tmp = std::env::temp_dir().join(format!("redcap-fix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let fleet = tmp.join("fleet");
        let fab = tmp.join("fab");
        let work = tmp.join("work");
        std::fs::create_dir_all(fleet.join("_global/.state")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let ident = project_identity(&work);
        std::fs::write(
            fleet.join("_global/.state/land-red-cap.json"),
            serde_json::to_vec(&json!({"breached": true, "why": "main red 50 min > 30 min", "repo": ident, "at": now()})).unwrap(),
        )
        .unwrap();
        let lander = Lander::new(&fleet, &fab);
        let mut row = Map::new();
        let mut say = Vec::new();
        let res = lander.red_cap_check(&work, &work, "0".repeat(40).as_str(), "refs/heads/main", &[], true, &mut row, &mut say);
        assert!(res.is_ok(), "fix=true must bypass breached red cap");
        assert_eq!(row.get("fix"), Some(&json!(true)));
        assert_eq!(row.get("red_cap"), Some(&json!("BREACHED")));
        assert_eq!(say, vec!["red cap: BREACHED (main red 50 min > 30 min); landing as a fix (--fix)"]);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn cap_stop_handles_non_ascii_culprit_crossing_byte_12() {
        let owned = vec![json!({
            "tests": ["t1"],
            "culprit": "aaaaaaaaaaaé",
            "seat": "alice",
        })];
        let stop = cap_stop("red 50 min", &owned, None);
        assert!(stop.why.contains("aaaaaaaaaaaé"), "got {}", stop.why);
    }
}
