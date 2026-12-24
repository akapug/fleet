//! Who is told of a land: the seat that leads its project, and the room its task owes a last step in.

use super::super::ports::LandedStamp;
use super::{checkout_root, common_gitdir, now, over, project_identity, realpath, short, Lander};
use crate::escalation::seat_ok;
use crate::land::lanetask::{lane_task, LaneTask};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// The seat told when no lead on the project's roster is at work; empty by default.
const LEAD_KEY: &str = "land.red_cap.lead";
/// The room for a project that names none.
const ROOM_KEY: &str = "land.red_cap.room";
const ARCHIVE_DIR: &str = ".state/seat-archive";
const REST_DIR_DEFAULT: &str = ".state/seat-rest";
const REST_DIR_KEY: &str = "seats.rest_dir";

fn read_json_optional(path: &Path) -> Result<Option<Value>, String> {
    match read_regular(path) {
        Ok(raw) => fleetd_infra::json::decode(&raw).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn read_settings_doc(home: &Path) -> Map<String, Value> {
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
    let records = fleet_home.join("_global/fleetd-front/seats");
    for candidate in [format!("{seat}.json"), format!("{lower}.json")] {
        if let Ok(Some(Value::Object(obj))) = read_json_optional(&records.join(candidate)) {
            if record_marks_inactive(&obj) {
                return true;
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
    let records = fleet_home.join("_global/fleetd-front/seats");
    let names: BTreeSet<std::ffi::OsString> = std::fs::read_dir(&records)
        .ok()
        .into_iter()
        .flat_map(|rd| rd.flatten().map(|e| e.file_name()))
        .collect();
    for name in names.iter().filter_map(|n| n.to_str()) {
        let Some(stem) = name.strip_suffix(".json") else { continue };
        let Ok(Some(Value::Object(obj))) = read_json_optional(&records.join(name)) else { continue };
        if obj.get("project").and_then(Value::as_str) == Some(project) && role_is_lead(obj.get("role")) {
            let seat = obj.get("seat").and_then(Value::as_str).unwrap_or(stem);
            let room = obj.get("room").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            push_candidate(&mut out, &mut seen, seat, room);
        }
    }
    out
}

/// The seat that leads the land project of `root`, with the room its registry or roster entry names: the first active
/// non-RESTING lead on the project's roster, else `land.red_cap.lead`, which ships empty. The one answer to "who leads
/// this land", for the red-cap ask and for the release follower's pages.
pub fn land_lead(fleet_home: &Path, fab_home: &Path, root: &Path, at: f64) -> Option<(String, Option<String>)> {
    let fleet_doc = read_settings_doc(fleet_home);
    let fab_doc = read_settings_doc(fab_home);
    let roster_docs = load_roster_docs(fleet_home);
    if let Some((project, rec_path, project_room)) = project_of(fleet_home, root) {
        for (seat, entry_room) in roster_leads(fleet_home, fab_home, &project, &rec_path, &roster_docs) {
            if !seat_resting(fleet_home, &fleet_doc, &roster_docs, &seat, at) {
                return Some((seat, project_room.or(entry_room)));
            }
        }
    }
    let fallback_lead = over(&fleet_doc, LEAD_KEY, at).or_else(|| over(&fab_doc, LEAD_KEY, at))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let answers = !fallback_lead.is_empty() && seat_ok(fallback_lead) && !seat_resting(fleet_home, &fleet_doc, &roster_docs, fallback_lead, at);
    answers.then(|| (fallback_lead.to_owned(), None))
}

/// The room of the project at `root`.
pub(in crate::land) fn room_of(fleet_home: &Path, fab_home: &Path, root: &Path) -> Result<String, String> {
    let at = super::now();
    let named = || over(&read_settings_doc(fleet_home), ROOM_KEY, at).and_then(|v| Some(v.as_str()?.trim().to_owned())).filter(|r| !r.is_empty());
    land_lead(fleet_home, fab_home, root, at).and_then(|(_, room)| room).or_else(named)
        .ok_or_else(|| "no room is named for this project. Next: fleet settings get land.red_cap.room".into())
}

impl Lander {
    /// Says in the project's room what a seat that read a commit said at the door. The door has proved its name.
    pub(in crate::land) fn tell_read(&self, root: &Path, text: &str) -> Result<String, String> {
        let digest = fleetd_infra::crypto::sha256_hex(format!("{}\0{text}", self.room(root)?).as_bytes());
        self.tell_room(root, text, &format!("land-read/{}", &digest[..16]))
    }

    /// The project's room.
    pub(in crate::land) fn room(&self, root: &Path) -> Result<String, String> {
        room_of(&self.fleet_home, &self.fab_home, root)
    }

    /// One row in it. A key it has already is no second row.
    pub(in crate::land) fn tell_room(&self, root: &Path, text: &str, key: &str) -> Result<String, String> {
        let door = self.room_post.as_ref().ok_or("this front has no way into a room")?;
        let room = self.room(root)?;
        door.post(&room, text, key)?;
        Ok(room)
    }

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
        let serves = lane_task(where_, lane);
        let (tid, task_why) = serves.resolve(lane);
        let Some(tid) = tid else {
            let why = task_why.unwrap_or_else(|| "lane names no task".to_owned());
            // A lane that names no task owes none. One whose record and name disagree is owed a look, and is told.
            if serves != LaneTask::default() {
                say.push(format!("landed: no task: {why}"));
            }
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

#[cfg(test)]
mod live_register_tests {
    use super::*;

    #[test]
    fn a_lead_comes_from_the_live_register_and_no_frozen_record() {
        let home = std::env::temp_dir().join(format!("frozen-records-lead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (global, root) = (home.join("_global"), home.join("shop"));
        for dir in [&global.join("fleetd-front/seats"), &global.join("seats"), &root] { std::fs::create_dir_all(dir).unwrap(); }
        std::fs::write(global.join("registry.json"), serde_json::json!({"projects": {"shop": {"path": root}}}).to_string()).unwrap();
        std::fs::write(global.join("seats/frozenalone.json"), r#"{"seat":"frozenalone","project":"shop","role":"lead","session":"other"}"#).unwrap();
        assert_eq!(land_lead(&home, &home, &root, 1.0), None);
        std::fs::write(global.join("fleetd-front/seats/livealone.json"), r#"{"seat":"livealone","project":"shop","role":"lead"}"#).unwrap();
        assert_eq!(land_lead(&home, &home, &root, 1.0), Some(("livealone".to_owned(), None)));
        let _ = std::fs::remove_dir_all(&home);
    }
}
