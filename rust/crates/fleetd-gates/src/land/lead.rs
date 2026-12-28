//! Who is told of a land: the seat that leads its project, and the room its task owes a last step in.

use super::ports::RoomPost;
use super::shared::{checkout_root, common_gitdir, now, over, project_identity, realpath};
use crate::escalation::seat_ok;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::fs::read_regular;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The seat told when no lead on the project's roster is at work; empty by default.
const LEAD_KEY: &str = "land.red_cap.lead";
/// The room for a project that names none.
const ROOM_KEY: &str = "land.red_cap.room";
const ARCHIVE_DIR: &str = ".state/seat-archive";
const REST_DIR_DEFAULT: &str = ".state/seat-rest";
const REST_DIR_KEY: &str = "seats.rest_dir";

const LEAD_SETTINGS_CAP: usize = 32;
const LEAD_SETTINGS_MAX_BYTES: usize = 4 << 20;
const LEAD_REGISTRY_CAP: usize = 16;
const LEAD_REGISTRY_MAX_BYTES: usize = 2 << 20;
const LEAD_AUTHORED_CAP: usize = 16;
const LEAD_AUTHORED_MAX_BYTES: usize = 2 << 20;
const LEAD_SEATS_CAP: usize = 512;
const LEAD_SEATS_MAX_BYTES: usize = 2 << 20;

fn json_value_heap_bytes(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => s.capacity(),
        Value::Array(items) => items
            .capacity()
            .saturating_mul(std::mem::size_of::<Value>())
            .saturating_add(items.iter().map(json_value_heap_bytes).fold(0usize, usize::saturating_add)),
        Value::Object(map) => json_map_heap_bytes(map),
    }
}

fn json_map_heap_bytes(map: &Map<String, Value>) -> usize {
    map.iter().fold(0usize, |acc, (k, v)| {
        acc.saturating_add(std::mem::size_of::<(String, Value)>() + 32)
            .saturating_add(k.capacity())
            .saturating_add(json_value_heap_bytes(v))
    })
}

struct SettledEntry<T> {
    path: PathBuf,
    stamp: FileStamp,
    value: T,
    bytes: usize,
}

struct SettledLru<T> {
    cap: usize,
    max_bytes: usize,
    entries: Vec<SettledEntry<T>>,
    total_bytes: usize,
}

impl<T: Clone> SettledLru<T> {
    fn new(cap: usize, max_bytes: usize) -> Self {
        Self { cap, max_bytes, entries: Vec::new(), total_bytes: 0 }
    }

    fn get(&mut self, path: &Path, stamp: FileStamp) -> Option<T> {
        let pos = self.entries.iter().position(|e| e.path == path && e.stamp == stamp)?;
        let value = self.entries[pos].value.clone();
        fleetd_infra::filecache::touch(&mut self.entries, pos);
        Some(value)
    }

    fn remove(&mut self, path: &Path) {
        if let Some(pos) = self.entries.iter().position(|e| e.path == path) {
            let old = self.entries.remove(pos);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
    }

    fn put(&mut self, path: PathBuf, stamp: FileStamp, value: T, payload_bytes: usize) {
        self.remove(&path);
        let bytes = std::mem::size_of::<SettledEntry<T>>()
            .saturating_add(path.as_os_str().len())
            .saturating_add(payload_bytes);
        if bytes > self.max_bytes {
            return;
        }
        while self.entries.len() >= self.cap || self.total_bytes.saturating_add(bytes) > self.max_bytes {
            let evicted = self.entries.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.push(SettledEntry { path, stamp, value, bytes });
    }
}

fn empty_settings_doc() -> Arc<Map<String, Value>> {
    static EMPTY: OnceLock<Arc<Map<String, Value>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Map::new())))
}

type Shared<T> = Arc<Mutex<SettledLru<T>>>;

fn settings_cache() -> &'static Shared<Arc<Map<String, Value>>> {
    static CACHE: OnceLock<Shared<Arc<Map<String, Value>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let inner = Arc::new(Mutex::new(SettledLru::new(LEAD_SETTINGS_CAP, LEAD_SETTINGS_MAX_BYTES)));
        let weak = Arc::downgrade(&inner);
        fleetd_infra::heap::register(move || {
            let cache = weak.upgrade()?;
            Some(vec![fleetd_infra::heap::Reading::new(
                "gates.land.lead_settings",
                "lead.rs:LEAD_SETTINGS_CACHE",
                "settled FileStamp LRU cache for _global/settings.json",
            )
            .bound(LEAD_SETTINGS_CAP)
            .bound_bytes(LEAD_SETTINGS_MAX_BYTES as u64)
            .read(&cache, |r, c| r.entries(c.entries.len()).bytes(c.total_bytes as u64))])
        });
        inner
    })
}

/// Settled `FileStamp`-cached read of `<home>/_global/settings.json`; empty map when absent or unreadable.
pub(super) fn cached_settings_doc(home: &Path) -> Arc<Map<String, Value>> {
    let path = home.join("_global").join("settings.json");
    let pre = FileStamp::of_file(&path);
    if let Some(stamp) = pre.filter(FileStamp::settled) {
        if let Some(doc) = settings_cache().lock().unwrap_or_else(|e| e.into_inner()).get(&path, stamp) {
            return doc;
        }
    }
    let Ok(raw) = read_regular(&path) else {
        settings_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
        return empty_settings_doc();
    };
    let Ok(map) = fleetd_infra::json::decode::<Map<String, Value>>(&raw) else {
        settings_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
        return empty_settings_doc();
    };
    let doc = Arc::new(map);
    if let (Some(pre_stamp), Some(post_stamp)) = (pre, FileStamp::of_file(&path)) {
        if pre_stamp == post_stamp && post_stamp.settled() {
            let payload = std::mem::size_of::<Map<String, Value>>().saturating_add(json_map_heap_bytes(&doc));
            settings_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(path, post_stamp, Arc::clone(&doc), payload);
        }
    }
    doc
}

#[derive(Clone)]
struct RegistryProject {
    name: String,
    path: String,
    room: Option<String>,
}

fn registry_cache() -> &'static Shared<Arc<[RegistryProject]>> {
    static CACHE: OnceLock<Shared<Arc<[RegistryProject]>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let inner = Arc::new(Mutex::new(SettledLru::new(LEAD_REGISTRY_CAP, LEAD_REGISTRY_MAX_BYTES)));
        let weak = Arc::downgrade(&inner);
        fleetd_infra::heap::register(move || {
            let cache = weak.upgrade()?;
            Some(vec![fleetd_infra::heap::Reading::new(
                "gates.land.lead_registry",
                "lead.rs:LEAD_REGISTRY_CACHE",
                "settled FileStamp LRU cache for _global/registry.json project paths",
            )
            .bound(LEAD_REGISTRY_CAP)
            .bound_bytes(LEAD_REGISTRY_MAX_BYTES as u64)
            .read(&cache, |r, c| r.entries(c.entries.len()).bytes(c.total_bytes as u64))])
        });
        inner
    })
}

fn cached_registry_projects(fleet_home: &Path) -> Option<Arc<[RegistryProject]>> {
    let path = fleet_home.join("_global/registry.json");
    let pre = FileStamp::of_file(&path);
    if let Some(stamp) = pre.filter(FileStamp::settled) {
        if let Some(rows) = registry_cache().lock().unwrap_or_else(|e| e.into_inner()).get(&path, stamp) {
            return Some(rows);
        }
    }
    let Ok(Some(Value::Object(reg))) = read_json_optional(&path) else {
        registry_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
        return None;
    };
    let projects = reg.get("projects").and_then(Value::as_object)?;
    let mut names: Vec<&String> = projects.keys().collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let Some(rec) = projects.get(name).and_then(Value::as_object) else { continue };
        let Some(rec_path) = rec.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let room = rec.get("room").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        out.push(RegistryProject { name: name.clone(), path: rec_path.to_owned(), room });
    }
    let payload: usize = out
        .iter()
        .map(|p| {
            std::mem::size_of::<RegistryProject>()
                + p.name.capacity()
                + p.path.capacity()
                + p.room.as_ref().map_or(0, String::capacity)
        })
        .fold(0usize, usize::saturating_add);
    let rows: Arc<[RegistryProject]> = out.into();
    if let (Some(pre_stamp), Some(post_stamp)) = (pre, FileStamp::of_file(&path)) {
        if pre_stamp == post_stamp && post_stamp.settled() {
            registry_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(path, post_stamp, Arc::clone(&rows), payload);
        }
    }
    Some(rows)
}

type AuthoredLeads = BTreeMap<String, Vec<String>>;

fn authored_cache() -> &'static Arc<Mutex<SettledLru<Arc<AuthoredLeads>>>> {
    static CACHE: OnceLock<Arc<Mutex<SettledLru<Arc<AuthoredLeads>>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let inner = Arc::new(Mutex::new(SettledLru::new(LEAD_AUTHORED_CAP, LEAD_AUTHORED_MAX_BYTES)));
        let weak = Arc::downgrade(&inner);
        fleetd_infra::heap::register(move || {
            let cache = weak.upgrade()?;
            Some(vec![fleetd_infra::heap::Reading::new(
                "gates.land.lead_authored",
                "lead.rs:LEAD_AUTHORED_CACHE",
                "settled FileStamp LRU cache for _global/registry-authored.json team leads",
            )
            .bound(LEAD_AUTHORED_CAP)
            .bound_bytes(LEAD_AUTHORED_MAX_BYTES as u64)
            .read(&cache, |r, c| r.entries(c.entries.len()).bytes(c.total_bytes as u64))])
        });
        inner
    })
}

fn cached_authored_leads(auth_path: &Path) -> Option<Arc<AuthoredLeads>> {
    let pre = FileStamp::of_file(auth_path);
    if let Some(stamp) = pre.filter(FileStamp::settled) {
        if let Some(map) = authored_cache().lock().unwrap_or_else(|e| e.into_inner()).get(auth_path, stamp) {
            return Some(map);
        }
    }
    let Ok(Some(Value::Object(doc))) = read_json_optional(auth_path) else {
        authored_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(auth_path);
        return None;
    };
    let projects = doc.get("projects").and_then(Value::as_object)?;
    let mut leads_by_key: AuthoredLeads = BTreeMap::new();
    for (key, proj) in projects {
        let Some(members) = proj.get("team").and_then(|t| t.get("members")).and_then(Value::as_array) else {
            continue;
        };
        let seats: Vec<String> = members
            .iter()
            .filter(|m| role_is_lead(m.get("role")))
            .filter_map(|m| m.get("seat").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if !seats.is_empty() {
            leads_by_key.insert(key.clone(), seats);
        }
    }
    let payload: usize = leads_by_key.iter().fold(std::mem::size_of::<AuthoredLeads>(), |acc, (k, v)| {
        let vec_b = v.capacity().saturating_mul(std::mem::size_of::<String>())
            + v.iter().map(String::capacity).fold(0usize, usize::saturating_add);
        acc.saturating_add(std::mem::size_of::<(String, Vec<String>)>() + 32)
            .saturating_add(k.capacity())
            .saturating_add(vec_b)
    });
    let map = Arc::new(leads_by_key);
    if let (Some(pre_stamp), Some(post_stamp)) = (pre, FileStamp::of_file(auth_path)) {
        if pre_stamp == post_stamp && post_stamp.settled() {
            authored_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(auth_path.to_path_buf(), post_stamp, Arc::clone(&map), payload);
        }
    }
    Some(map)
}

#[derive(Clone)]
struct SeatLeadInfo {
    seat: Option<String>,
    project: Option<String>,
    is_lead: bool,
    room: Option<String>,
    inactive: bool,
}

fn seat_lead_info_bytes(info: &SeatLeadInfo) -> usize {
    std::mem::size_of::<SeatLeadInfo>()
        .saturating_add(info.seat.as_ref().map_or(0, String::capacity))
        .saturating_add(info.project.as_ref().map_or(0, String::capacity))
        .saturating_add(info.room.as_ref().map_or(0, String::capacity))
}

fn seats_cache() -> &'static Arc<Mutex<SettledLru<SeatLeadInfo>>> {
    static CACHE: OnceLock<Arc<Mutex<SettledLru<SeatLeadInfo>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let inner = Arc::new(Mutex::new(SettledLru::new(LEAD_SEATS_CAP, LEAD_SEATS_MAX_BYTES)));
        let weak = Arc::downgrade(&inner);
        fleetd_infra::heap::register(move || {
            let cache = weak.upgrade()?;
            Some(vec![fleetd_infra::heap::Reading::new(
                "gates.land.lead_seats",
                "lead.rs:LEAD_SEATS_CACHE",
                "settled FileStamp LRU cache for fleetd-front/seats/*.json lead metadata",
            )
            .bound(LEAD_SEATS_CAP)
            .bound_bytes(LEAD_SEATS_MAX_BYTES as u64)
            .read(&cache, |r, c| r.entries(c.entries.len()).bytes(c.total_bytes as u64))])
        });
        inner
    })
}

fn cached_seat_lead_info(path: &Path) -> Option<SeatLeadInfo> {
    let pre = FileStamp::of_file(path);
    if let Some(stamp) = pre.filter(FileStamp::settled) {
        if let Some(info) = seats_cache().lock().unwrap_or_else(|e| e.into_inner()).get(path, stamp) {
            return Some(info);
        }
    }
    let Ok(Some(Value::Object(obj))) = read_json_optional(path) else {
        seats_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        return None;
    };
    let info = SeatLeadInfo {
        seat: obj.get("seat").and_then(Value::as_str).map(str::to_owned),
        project: obj.get("project").and_then(Value::as_str).map(str::to_owned),
        is_lead: role_is_lead(obj.get("role")),
        room: obj.get("room").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
        // Seat records carry no `attendance` (only roster rows do — the beacon pass writes it there), so the
        // live listener has nothing to answer here and the record's own words decide, cached by its stamp.
        inactive: record_static_inactive(&obj),
    };
    if let (Some(pre_stamp), Some(post_stamp)) = (pre, FileStamp::of_file(path)) {
        if pre_stamp == post_stamp && post_stamp.settled() {
            let payload = seat_lead_info_bytes(&info);
            seats_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .put(path.to_path_buf(), post_stamp, info.clone(), payload);
        }
    }
    Some(info)
}

fn read_json_optional(path: &Path) -> Result<Option<Value>, String> {
    match read_regular(path) {
        Ok(raw) => fleetd_infra::json::decode(&raw).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn read_settings_doc(home: &Path) -> Arc<Map<String, Value>> {
    cached_settings_doc(home)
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

fn record_static_inactive(obj: &Map<String, Value>) -> bool {
    if obj.get("resting").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let fields = [
        obj.get("state").and_then(Value::as_str),
        obj.get("verdict").and_then(Value::as_str),
        obj.get("beacon").and_then(|b| b.get("verdict")).and_then(Value::as_str),
    ];
    fields.into_iter().flatten().any(is_inactive_state)
}

fn record_marks_inactive(store: &fleetd_chat::store::ChatStore, seat: &str, obj: &Map<String, Value>, now: f64) -> bool {
    if record_static_inactive(obj) {
        return true;
    }
    fleetd_chat::beacons::listens(store, seat, obj.get("attendance"), now)
        .is_some_and(|l| is_inactive_state(&l.word))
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
    // The listener reads the beacon registry under the fleet global and its settings; the chat dir is unused by it.
    let chat_store = fleetd_chat::store::ChatStore::new(fleet_home.join("_global").join("chat"), fleet_home.join("_global"));
    for doc in roster_docs {
        for (name, val) in doc {
            if name.eq_ignore_ascii_case(seat) {
                if let Some(obj) = val.as_object() {
                    if record_marks_inactive(&chat_store, seat, obj, at) {
                        return true;
                    }
                }
            }
        }
    }
    let records = fleet_home.join("_global/fleetd-front/seats");
    for candidate in [format!("{seat}.json"), format!("{lower}.json")] {
        if let Some(info) = cached_seat_lead_info(&records.join(candidate)) {
            if info.inactive {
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
    let projects = cached_registry_projects(fleet_home)?;
    let root_common = checkout_root(root).and_then(|c| common_gitdir(&c));
    let root_id = project_identity(root);
    for proj in projects.iter() {
        if same_repo(root, root_common.as_deref(), &root_id, Path::new(&proj.path)) {
            return Some((proj.name.clone(), proj.path.clone(), proj.room.clone()));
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
        let Some(projects) = cached_authored_leads(&auth_path) else { continue };
        let stamped = format!("{project}/{}", &fleetd_infra::crypto::sha1_hex(rec_path.as_bytes())[..8]);
        for key in [project, stamped.as_str()] {
            let Some(seats) = projects.get(key) else { continue };
            for seat in seats {
                push_candidate(&mut out, &mut seen, seat, None);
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
        let Some(info) = cached_seat_lead_info(&records.join(name)) else { continue };
        if info.project.as_deref() == Some(project) && info.is_lead {
            let seat = info.seat.as_deref().unwrap_or(stem);
            push_candidate(&mut out, &mut seen, seat, info.room);
        }
    }
    out
}

/// [seat_resting] for who asks of one seat: the settings and the rosters read here.
pub(super) fn resting(fleet_home: &Path, seat: &str, at: f64) -> bool {
    seat_resting(fleet_home, &read_settings_doc(fleet_home), &load_roster_docs(fleet_home), seat, at)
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

/// Who is told what the landing of `root` needs a person for: the keeper of the landing where `root` holds its code, else
/// the lead of the project.
pub(in crate::land) fn land_told(fleet_home: &Path, fab_home: &Path, root: &Path) -> Option<String> {
    fleetd_tasks::keeper_of(&fleet_home.join("_global"), Some(root), &[concat!("rust/", file!())])
        .or_else(|| land_lead(fleet_home, fab_home, root, now()).map(|(seat, _)| seat))
}

/// Whether `seat` leads the land project of `root`: any lead of its roster, at work or not, or the one told of its lands.
pub(in crate::land) fn leads(fleet_home: &Path, fab_home: &Path, root: &Path, seat: &str) -> bool {
    let named = |(lead, _): (String, Option<String>)| lead.eq_ignore_ascii_case(seat);
    let roster = || project_of(fleet_home, root).map(|(project, path, _)| roster_leads(fleet_home, fab_home, &project, &path, &load_roster_docs(fleet_home))).unwrap_or_default();
    land_lead(fleet_home, fab_home, root, now()).is_some_and(named) || roster().into_iter().any(named)
}

/// The room of the project at `root`.
pub fn room_of(fleet_home: &Path, fab_home: &Path, root: &Path) -> Result<String, String> {
    let at = now();
    let named = || over(&read_settings_doc(fleet_home), ROOM_KEY, at).and_then(|v| Some(v.as_str()?.trim().to_owned())).filter(|r| !r.is_empty());
    // With no room named anywhere the project's own name is its room, so that the author hears what went out.
    let own = || project_of(fleet_home, root).map(|(name, _, _)| name);
    land_lead(fleet_home, fab_home, root, at).and_then(|(_, room)| room).or_else(named).or_else(own)
        .ok_or_else(|| "no room is named for this project. Next: fleet settings get land.red_cap.room".into())
}

/// Says in the project's room what a seat that read a commit said at the door. The door has proved its name.
pub(in crate::land) fn tell_read(
    fleet_home: &Path,
    fab_home: &Path,
    room_post: Option<&Arc<dyn RoomPost>>,
    root: &Path,
    text: &str,
) -> Result<String, String> {
    let digest = fleetd_infra::crypto::sha256_hex(format!("{}\0{text}", room_of(fleet_home, fab_home, root)?).as_bytes());
    tell_room(fleet_home, fab_home, room_post, root, text, &format!("land-read/{}", &digest[..16]))
}

/// One row in the project's room. A key it has already is no second row.
pub(in crate::land) fn tell_room(
    fleet_home: &Path,
    fab_home: &Path,
    room_post: Option<&Arc<dyn RoomPost>>,
    root: &Path,
    text: &str,
    key: &str,
) -> Result<String, String> {
    let door = room_post.ok_or("this front has no way into a room")?;
    let room = room_of(fleet_home, fab_home, root)?;
    door.post(&room, text, key)?;
    Ok(room)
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

    /// danger: reached-people: a RESTING the pass still holds over a watch armed since would skip the seat that woke, so the land's lead and its pages reach nobody who should hear them.
    #[test]
    fn a_resting_word_the_pass_still_holds_yields_to_a_watch_armed_since() {
        let home = std::env::temp_dir().join(format!(
            "listens-lead-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let (global, root) = (home.join("_global"), home.join("shop"));
        for dir in [&global.join("fleetd-front/seats"), &global.join("chat"), &root] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(global.join("registry.json"), serde_json::json!({"projects": {"shop": {"path": root}}}).to_string()).unwrap();
        // The chat roster names the seat the project's lead; the beacon pass's attendance still says RESTING.
        std::fs::write(
            global.join("chat/.roster.json"),
            serde_json::json!({"woken-lead": {"project": "shop", "role": "lead", "attendance": {"state": "RESTING", "at": 900.0, "since": 800.0}}}).to_string(),
        )
        .unwrap();
        // No watch armed after the judgment: the pass's RESTING stands and the seat is skipped.
        assert_eq!(land_lead(&home, &home, &root, 1_000.0), None);
        // A watch armed after the pass's judgment, alive now (this test's own pid): the seat listens and leads.
        let beacons = global.join(".state/beacons");
        std::fs::create_dir_all(&beacons).unwrap();
        let pid = std::process::id();
        std::fs::write(
            beacons.join(format!("woken-lead.{pid}.json")),
            serde_json::json!({"seat": "woken-lead", "pid": pid, "phase": "waiting", "armed": 950.0, "waiter": {"follow": true}}).to_string(),
        )
        .unwrap();
        assert_eq!(land_lead(&home, &home, &root, 1_000.0), Some(("woken-lead".to_owned(), None)));
        let _ = std::fs::remove_dir_all(&home);
    }

    // danger: stuck: land-told calls room_of and land_lead on every landing; uncached reads of settings, registry, authored and all seat files burn MB/s on the front.
    #[cfg(target_os = "linux")]
    #[test]
    fn land_lead_and_room_of_read_zero_warm_bytes_across_landings() {
        let home = std::env::temp_dir().join(format!(
            "g5-land-lead-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&home);
        let (global, root) = (home.join("_global"), home.join("shop"));
        let seats_dir = global.join("fleetd-front/seats");
        for dir in [&seats_dir, &root] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // Pad settings.json (~120 KiB), registry.json (~80 KiB), registry-authored.json (~90 KiB), and 120 seat records (~240 KiB).
        let mut settings = serde_json::Map::new();
        settings.insert("shared_ff.follow_detached".into(), serde_json::json!(true));
        for i in 0..400u32 {
            settings.insert(format!("pad.key.{i:03}"), serde_json::json!("s".repeat(250)));
        }
        std::fs::write(global.join("settings.json"), Value::Object(settings).to_string()).unwrap();

        let mut projects = serde_json::Map::new();
        projects.insert("shop".into(), serde_json::json!({"path": root, "room": "shop-room"}));
        for i in 0..250u32 {
            projects.insert(format!("other-{i:03}"), serde_json::json!({"path": format!("/tmp/other-{i:03}"), "note": "r".repeat(250)}));
        }
        std::fs::write(global.join("registry.json"), serde_json::json!({"projects": projects}).to_string()).unwrap();

        let mut authored = serde_json::Map::new();
        for i in 0..250u32 {
            authored.insert(format!("other-{i:03}"), serde_json::json!({"team": {"members": [{"seat": format!("lead-{i:03}"), "role": "worker", "note": "a".repeat(250)}]}}));
        }
        std::fs::write(global.join("registry-authored.json"), serde_json::json!({"projects": authored}).to_string()).unwrap();

        let pad = "p".repeat(1800);
        for i in 0..120u32 {
            std::fs::write(
                seats_dir.join(format!("worker-{i:03}.json")),
                serde_json::json!({"seat": format!("worker-{i:03}"), "project": "other", "role": "worker", "pad": pad}).to_string(),
            )
            .unwrap();
        }
        std::fs::write(
            seats_dir.join("shop-lead.json"),
            serde_json::json!({"seat": "shop-lead", "project": "shop", "role": "lead", "pad": pad}).to_string(),
        )
        .unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        assert_eq!(room_of(&home, &home, &root).unwrap(), "shop-room");
        assert!(crate::land::shared_ff::follow_detached(&home));

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            assert_eq!(room_of(&home, &home, &root).unwrap(), "shop-room");
            assert_eq!(land_lead(&home, &home, &root, 1_000.0), Some(("shop-lead".to_owned(), Some("shop-room".to_owned()))));
            assert!(crate::land::shared_ff::follow_detached(&home));
        }
        let warm_rchar = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(
            warm_rchar < 16 * 1024,
            "10 warm room_of/land_lead/follow_detached iterations over ~530 KiB config+seats read {warm_rchar} B (must be < 16 KiB)"
        );

        // Mutating a seat record or registry invalidates immediately.
        std::fs::write(
            seats_dir.join("shop-lead.json"),
            serde_json::json!({"seat": "shop-lead", "project": "shop", "role": "lead", "state": "resting"}).to_string(),
        )
        .unwrap();
        assert_eq!(land_lead(&home, &home, &root, 1_000.0), None);
        std::fs::write(global.join("settings.json"), serde_json::json!({"shared_ff.follow_detached": false}).to_string()).unwrap();
        assert!(!crate::land::shared_ff::follow_detached(&home));

        let _ = std::fs::remove_dir_all(&home);
    }
}
