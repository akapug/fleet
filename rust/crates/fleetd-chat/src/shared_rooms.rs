//! Bridges `fleetd-room`'s pure project-level decision loop (`decide`/`fold`) onto physically
//! isolated JSONL files under `<chat_dir>/shared/<project_slug>/`:
//! - `ops.jsonl` for room-less project rows (`Begin`, `Setup`, `Rule`, `Member`, `Moved`)
//! - `<room_slug>.jsonl` for room-scoped rows (`Message`, `Card`, `Answer`, `Work`)
//! - `state.json` for the durable project snapshot (`replace_atomic`)
//!
//! Words that were deleted, and the older ones of an edited message, stand in none of them: `blank_words_locked` rewrites the
//! room's file without them, right after the row that ended them, or at the next look when a kill came between.
//!
//! One process-wide `Arc<SharedRooms>` serves each chat folder so the HTTP door, `postop`, and
//! `readop` share one in-memory byte-span index and one `change` counter. `chat.shared_rooms` is
//! read live on every call; when empty, ordinary rooms pay zero extra locks and zero syscalls.
//! Lock hierarchy: `post_key_lock < project_lock(pid) < room_lock(room) < cursor::lock_room(room)`.

mod keeper_move;
pub use keeper_move::{valid_move_route, Destination, MoveAction, MoveAuthorization, MoveInventory, MoveLook, MoveOutcome, MoveSite, SignedTakeIn};

use crate::error::{ChatError, Result};
use crate::render::Row;
use crate::fleets::{self, SharedHome, LOCAL_FLEET_ID, OWNER};
use crate::settings::Settings;
use crate::store::{commit_stamp, format_unix_ts, slug, ChatStore, DM_PREFIX};
use crate::types::ChatRow;
use fleetd_infra::crypto;
use fleetd_infra::people_list::{self, Listed};
use fleetd_infra::fs::{
    open_no_follow, open_regular, regular_files, replace_atomic, sync_dir, ReplaceOptions,
};
use fleetd_room::{
    fold, fold_message, take_gone_words, Actor, Adds, Agent, Answer, Audience, By, Caller, CallContext, Calls, Commit,
    DecidedBy, Decision, Entry, Kept, Key, Kind, Look, NewSetup, Op, Origin, OwnAgents, Part, Post, Project,
    Range, Refusal, Reply, Request, Room, Said, Scope, Setup, Snapshot, Sort, Speaker, TeamChange, Via, Why, word_key,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const SHARED_ROOMS_KEY: &str = "chat.shared_rooms";
pub(crate) const SHARED_DIR: &str = "shared";
const OPS_FILE: &str = "ops.jsonl";
const STATE_FILE: &str = "state.json";
const MAX_LOAD_ROUNDS: usize = 8;
const MAX_OWNER_TELLS: usize = 256;
const MAX_OWNER_TOLD: usize = 512;

/// One committed shared-room row whose `Commit.tell` named this Fleet's owner (`OWNER`).
/// Carries names, room and `why`, never the message body (`entry.said.body`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerTell {
    pub project_id: String,
    pub project_name: String,
    pub room_id: String,
    pub room_name: String,
    pub n: u64,
    pub entry_id: String,
    pub actor_name: String,
    pub why: Why,
    pub at: u64,
}

impl OwnerTell {
    /// The console path a press opens: `/chat/<room>#<entry_id>`, bounded to match `console_sw.js`'s `PAGE`.
    pub fn page(&self) -> String {
        let room = pct_encode(&self.room_id);
        let id = pct_encode(&self.entry_id);
        let full = format!("/chat/{room}#{id}");
        if full.len() <= 200 {
            return full;
        }
        let room_only = format!("/chat/{room}");
        if room_only.len() <= 200 { room_only } else { "/chat".to_owned() }
    }

    /// Push title and body: names, room, and why — never any words of the room.
    pub fn push_title_and_body(&self) -> (String, String) {
        let room_label = if self.room_name == self.project_name {
            self.room_name.clone()
        } else {
            format!("{} \u{b7} {}", self.project_name, self.room_name)
        };
        let body = match self.why {
            Why::Called => format!("{} mentioned you in {}", self.actor_name, room_label),
            Why::Answered => format!("{} answered you in {}", self.actor_name, room_label),
            Why::Private => format!("{} wrote to you in {} (private)", self.actor_name, room_label),
            Why::Card => format!("{} asks in {}", self.actor_name, room_label),
        };
        (room_label, body)
    }
}

fn pct_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The sentence of a room that `by` (a Fleet's version word, empty or odd for one that left none) kept under rules this
/// program does not have.
fn newer_sentence(by: &str) -> String {
    let word = !by.is_empty() && by.len() <= 40 && by.chars().all(|c| c.is_ascii_alphanumeric() || ".+-".contains(c));
    let by = if word { format!("Fleet {by}") } else { "a newer Fleet".into() };
    format!("This room was last kept by {by} with newer rules. This is {}: start the newer version again.", env!("CARGO_PKG_VERSION"))
}

/// Why this program may not write what `bytes` keep; none when it may. It reads the writer's word and the rules number
/// alone, which stands at `core_at` (`/core` in a line's file, `/project/core` in a room's `state.json`), so a file whose
/// other shapes are new says it too.
pub fn newer_files(bytes: &[u8], core_at: &str) -> Option<String> {
    let kept: Value = serde_json::from_slice(bytes).ok()?;
    let core = kept.pointer(core_at)?.as_u64()?;
    (core > fleetd_room::CORE).then(|| newer_sentence(kept.get("fleet").and_then(Value::as_str).unwrap_or_default()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StateDoc {
    project: Option<Project>,
    head: u64,
    #[serde(default)]
    floor: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    looks: BTreeMap<u64, Look>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    read_up_to: BTreeMap<String, BTreeMap<String, u64>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owner_tells: Vec<OwnerTell>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owner_told: Vec<String>,
    /// The words that edits and deletes up to this row ended are out of the files.
    #[serde(default)]
    blanked: u64,
    /// The version of the Fleet that wrote this last.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    fleet: String,
    /// What a newer program wrote beside these, kept as it is.
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// Home decision metadata stamped inside `ksig.rc` on signed rows (or top-level `rc` on unsigned
/// project/door rows, and on every row whose words were taken out: `blanked` names the row that ended them). Strips `said.body` so message text lives ONLY once in `ChatRow::text`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RcMeta {
    n: u64,
    project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    room_id: Option<String>,
    actor: Actor,
    origin: Origin,
    at: u64,
    decided_by: DecidedBy,
    said: Said,
    #[serde(default, skip_serializing_if = "is_default_adds")]
    adds: Adds,
    kept: Kept,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    rest: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry_id: Option<String>,
}

fn is_default_adds(a: &Adds) -> bool { *a == Adds::default() }

#[derive(Clone, Copy)]
struct EntryLoc { file_idx: u32, offset: u64, len: u64 }

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp { dev: u64, ino: u64, len: u64, mtime: i64, mtime_nsec: i64 }

impl FileStamp {
    fn of(m: &fs::Metadata) -> Self {
        Self { dev: m.dev(), ino: m.ino(), len: m.len(), mtime: m.mtime(), mtime_nsec: m.mtime_nsec() }
    }
}

#[derive(Clone, Copy)]
struct ScannedFile { dev: u64, ino: u64, len: u64 }

#[derive(Default)]
struct ProjectIndex {
    project: Option<Project>,
    head: u64,
    floor: u64,
    looks: BTreeMap<u64, Look>,
    read_up_to: BTreeMap<String, BTreeMap<String, u64>>,
    owner_tells: Vec<OwnerTell>,
    owner_told: Vec<String>,
    blanked: u64,
    rest: Map<String, Value>,
    state_stamp: Option<FileStamp>,
    synced_open_rooms: Option<Vec<String>>,
    files: Vec<PathBuf>,
    file_ids: HashMap<PathBuf, u32>,
    scanned: HashMap<PathBuf, ScannedFile>,
    by_n: BTreeMap<u64, EntryLoc>,
    by_key: HashMap<String, u64>,
    by_room: HashMap<String, Vec<u64>>,
    by_feed: HashMap<String, Vec<u64>>,
    by_thread: HashMap<(String, u64), Vec<u64>>,
    no_room_ns: Vec<u64>,
    rules_ns: Vec<u64>,
    /// A message to the rows that gave it other words or took it away, and the newest of all those rows.
    changes: BTreeMap<u64, Vec<u64>>,
    last_change: u64,
    /// The id of every agent that ever stood here, in one spelling, to the Fleets whose it was.
    stood: HashMap<String, HashSet<String>>,
}

impl ProjectIndex {
    fn reset_rows(&mut self) {
        self.files.clear();
        self.file_ids.clear();
        self.scanned.clear();
        self.by_n.clear();
        self.by_key.clear();
        self.by_room.clear();
        self.by_feed.clear();
        self.by_thread.clear();
        self.no_room_ns.clear();
        self.rules_ns.clear();
        self.changes.clear();
        self.last_change = 0;
        self.stood.clear();
    }

    /// Whether an agent of another Fleet than `fleet` has this id here, or once had it.
    fn anothers(&self, id: &str, fleet: &str) -> bool {
        self.stood.get(&word_key(id)).is_some_and(|fleets| fleets.iter().any(|held| held != fleet))
    }

    /// How `entry` looks now, and the message it is about: an old edit of a deleted message shows no words either.
    fn looks_for(&self, entry: &Entry, into: &mut BTreeMap<u64, Look>) {
        for n in entry.touches() {
            if let Some(look) = self.looks.get(&n) { into.insert(n, look.clone()); }
        }
    }

    fn rev(&self) -> u64 { self.project.as_ref().map_or(0, |p| p.rev) }

    fn intern_file(&mut self, path: &Path) -> u32 {
        if let Some(&idx) = self.file_ids.get(path) { return idx; }
        let idx = self.files.len() as u32;
        self.files.push(path.to_path_buf());
        self.file_ids.insert(path.to_path_buf(), idx);
        idx
    }

    fn insert_entry(&mut self, entry: &Entry, file_idx: u32, offset: u64, len: u64) -> Result<()> {
        if entry.n == 0 {
            return Err(ChatError::UnknownStorage("shared room row has n=0; refusing to decide".into()));
        }
        if self.by_n.contains_key(&entry.n) {
            return Err(ChatError::UnknownStorage(format!(
                "shared room project {} has duplicate row number {}; refusing to decide",
                entry.project_id, entry.n
            )));
        }
        self.by_n.insert(entry.n, EntryLoc { file_idx, offset, len });
        let change = &entry.kept.change;
        for agent in change.begin.iter().map(|setup| &setup.agents).chain(&change.agents).flat_map(|part| &part.list) {
            self.stood.entry(word_key(&agent.id)).or_default().insert(agent.fleet_id.clone());
        }
        for word in &entry.kept.words {
            self.by_key.entry(word.clone()).or_insert(entry.n);
        }
        match &entry.room_id {
            Some(room) => {
                insert_sorted(self.by_room.entry(room.clone()).or_default(), entry.n);
                match entry.root() {
                    Some(root) => insert_sorted(self.by_thread.entry((room.clone(), root)).or_default(), entry.n),
                    None => insert_sorted(self.by_feed.entry(room.clone()).or_default(), entry.n),
                }
            }
            None => insert_sorted(&mut self.no_room_ns, entry.n),
        }
        if entry.said.kind == Kind::Rule {
            insert_sorted(&mut self.rules_ns, entry.n);
        }
        if let (Kind::Edit | Kind::Delete, Some(message)) = (&entry.said.kind, entry.target()) {
            insert_sorted(self.changes.entry(message).or_default(), entry.n);
            self.last_change = self.last_change.max(entry.n);
        }
        Ok(())
    }

    fn locate_key(&self, key: &Key) -> Option<EntryLoc> {
        let n = match key {
            Key::Number(n) => *n,
            Key::Word(w) => *self.by_key.get(w)?,
        };
        self.by_n.get(&n).copied()
    }

    fn locate_range(&self, range: &Range) -> Vec<EntryLoc> {
        let (lo, hi) = (range.after.saturating_add(1), range.before);
        let limit = usize::try_from(range.limit).unwrap_or(usize::MAX);
        if lo >= hi || limit == 0 { return Vec::new(); }
        match &range.scope {
            Scope::Rules => slice_locs(&self.rules_ns, &self.by_n, lo, hi, limit, range.back),
            Scope::Room(r) => self.by_room.get(r).map_or_else(Vec::new, |ns| slice_locs(ns, &self.by_n, lo, hi, limit, range.back)),
            Scope::Feed(r) => self.by_feed.get(r).map_or_else(Vec::new, |ns| slice_locs(ns, &self.by_n, lo, hi, limit, range.back)),
            Scope::Thread { room, root } => self.by_thread.get(&(room.clone(), *root)).map_or_else(Vec::new, |ns| slice_locs(ns, &self.by_n, lo, hi, limit, range.back)),
            Scope::Rooms(rooms) => {
                let mut merged = Vec::new();
                for list in std::iter::once(&self.no_room_ns).chain(rooms.iter().filter_map(|r| self.by_room.get(r))) {
                    let (s, e) = (list.partition_point(|&n| n < lo), list.partition_point(|&n| n < hi));
                    merged.extend_from_slice(&list[s..e]);
                }
                merged.sort_unstable();
                merged.dedup();
                if range.back { merged.iter().rev().take(limit).filter_map(|n| self.by_n.get(n).copied()).collect() }
                else { merged.iter().take(limit).filter_map(|n| self.by_n.get(n).copied()).collect() }
            }
        }
    }
}

fn insert_sorted(ns: &mut Vec<u64>, n: u64) {
    if ns.last().is_some_and(|&last| last > n) {
        let pos = ns.partition_point(|&x| x < n);
        ns.insert(pos, n);
    } else {
        ns.push(n);
    }
}

fn slice_locs(ns: &[u64], by_n: &BTreeMap<u64, EntryLoc>, lo: u64, hi: u64, limit: usize, back: bool) -> Vec<EntryLoc> {
    let slice = &ns[ns.partition_point(|&n| n < lo)..ns.partition_point(|&n| n < hi)];
    if back { slice.iter().rev().take(limit).filter_map(|n| by_n.get(n).copied()).collect() }
    else { slice.iter().take(limit).filter_map(|n| by_n.get(n).copied()).collect() }
}

/// How `chat.shared_rooms` classifies a room name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RoomStatus {
    Ordinary,
    Shared(String),
    Bad(String),
}

/// Configured `ROOM=PROJECT` mapping parsed live from `chat.shared_rooms`.
#[derive(Clone, Debug, Default)]
struct SharedConfig {
    room_to_project: BTreeMap<String, String>,
    project_to_rooms: BTreeMap<String, Vec<String>>,
    /// Rooms named in malformed or disallowed `chat.shared_rooms` words -> explicit 1-line refusal.
    bad_rooms: BTreeMap<String, String>,
}

fn log_bad_word_once(raw: &str, msg: &str) {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    if seen.lock().unwrap_or_else(|e| e.into_inner()).insert(raw.to_owned()) {
        eprintln!("{msg}");
    }
}

impl SharedConfig {
    fn from_settings(settings: &Settings) -> Self {
        let words = settings.words(SHARED_ROOMS_KEY);
        if words.is_empty() { return Self::default(); }
        let mut cfg = Self::default();
        for raw in words {
            let trimmed = raw.trim();
            if trimmed.is_empty() { continue; }
            let Some((r, p)) = trimmed.split_once('=') else {
                let r_clean = trimmed.trim_start_matches('#');
                let msg = format!("fleet chat: '{trimmed}' in {SHARED_ROOMS_KEY} is malformed (expected ROOM=PROJECT); refusing to write it as an ordinary room.");
                log_bad_word_once(trimmed, &msg);
                if !r_clean.is_empty() { cfg.bad_rooms.insert(slug(r_clean), msg); }
                continue;
            };
            let (r_trim, p_trim) = (r.trim().trim_start_matches('#'), p.trim());
            if r_trim.is_empty() {
                log_bad_word_once(trimmed, &format!("fleet chat: ignoring malformed '{trimmed}' in {SHARED_ROOMS_KEY} (empty room name)"));
                continue;
            }
            let room = slug(r_trim);
            if r_trim.starts_with(DM_PREFIX) || room.starts_with(DM_PREFIX) {
                let msg = format!("fleet chat: DM lane '{r_trim}' cannot be listed in {SHARED_ROOMS_KEY}; shared rooms are public rooms only.");
                log_bad_word_once(trimmed, &msg);
                cfg.bad_rooms.insert(room, msg);
                continue;
            }
            if p_trim.is_empty() {
                let msg = format!("fleet chat: #{room} in {SHARED_ROOMS_KEY} is missing '=PROJECT'; refusing to write it as an ordinary room.");
                log_bad_word_once(trimmed, &msg);
                cfg.bad_rooms.insert(room, msg);
                continue;
            }
            let project = slug(p_trim);
            cfg.bad_rooms.remove(&room);
            if let Some(prev) = cfg.room_to_project.insert(room.clone(), project.clone()) {
                if let Some(list) = cfg.project_to_rooms.get_mut(&prev) { list.retain(|x| x != &room); }
            }
            let list = cfg.project_to_rooms.entry(project).or_default();
            if !list.contains(&room) { list.push(room); }
        }
        cfg.project_to_rooms.retain(|_, rooms| !rooms.is_empty());
        cfg
    }
}

/// Classify `room` against live `chat.shared_rooms` (0 syscalls when empty).
pub(crate) fn room_status(settings: &Settings, room: &str) -> RoomStatus {
    let clean = room.trim().trim_start_matches('#');
    if clean.is_empty() { return RoomStatus::Ordinary; }
    if settings.words(SHARED_ROOMS_KEY).is_empty() { return RoomStatus::Ordinary; }
    let key = slug(clean);
    let cfg = SharedConfig::from_settings(settings);
    if let Some(why) = cfg.bad_rooms.get(&key) { return RoomStatus::Bad(why.clone()); }
    match cfg.room_to_project.get(&key) {
        Some(project) => RoomStatus::Shared(project.clone()),
        None => RoomStatus::Ordinary,
    }
}

/// Under which name the home keeps the project with this key in the registry: the slug of its own name, and none where the
/// registry does not know it or another project's name comes to the same.
pub fn kept_as(projects: &Map<String, Value>, project: &str) -> Option<String> {
    let name = |key: &str, entry: &Value| slug(entry.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key));
    let own = name(project, projects.get(project)?);
    (projects.iter().filter(|(key, entry)| name(key, entry) == own).count() == 1).then_some(own)
}

/// The word of the owner's list (`people_list::word`) by which the person `id` may ask for work the agents of the project that the
/// home keeps as `project`, while it stands there.
pub fn lets_work(store: &ChatStore, id: &str, project: &str) -> Option<String> {
    let one = Listed::standing(store.settings().lookup(people_list::KEY).as_ref()).into_iter().find(|one| one.id == id)?;
    let (projects, kept) = (crate::owner_cards::registered_projects(store.settings_root())?, slug(project));
    one.grants.iter().find(|grant| grant.work && kept_as(&projects, &grant.project).as_deref() == Some(kept.as_str())).map(|grant| people_list::word(id, &grant.project))
}

/// Project slug for `room` when validly listed in `chat.shared_rooms`, else `None`.
pub fn project_for(settings: &Settings, room: &str) -> Option<String> {
    match room_status(settings, room) {
        RoomStatus::Shared(p) => Some(p),
        RoomStatus::Ordinary | RoomStatus::Bad(_) => None,
    }
}

/// Canonical JSONL path for `room`: `<chat_dir>/shared/<project>/<room>.jsonl` if shared, else
/// `store.room_path(room)`. Pays zero extra syscalls when `chat.shared_rooms` is empty.
pub(crate) fn effective_room_path(store: &ChatStore, settings: &Settings, room: &str) -> PathBuf {
    match project_for(settings, room) {
        Some(project) => shared_room_path(store, &project, room),
        None => store.room_path(room),
    }
}

fn strip_mutated_ksig(row: &mut Row) {
    // Original ksig signed the pre-edit/pre-delete text; preserve rc without triggering a false BAD-SIG.
    if let Some(ksig) = row.remove("ksig") {
        if let Some(rc) = ksig.get("rc").cloned() {
            row.entry("rc").or_insert(rc);
        }
    }
}

fn shared_project_dir(store: &ChatStore, project: &str) -> PathBuf {
    store.chat_dir.join(SHARED_DIR).join(slug(project))
}

fn shared_room_path(store: &ChatStore, project: &str, room: &str) -> PathBuf {
    shared_project_dir(store, project).join(format!("{}.jsonl", slug(room)))
}

fn canonical_key(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Process-wide singleton registry of [`SharedRooms`] keyed by `(chat_dir, global_dir, settings_root)`.
fn registry() -> &'static Mutex<HashMap<(PathBuf, PathBuf, PathBuf), Arc<SharedRooms>>> {
    static HOMES: OnceLock<Mutex<HashMap<(PathBuf, PathBuf, PathBuf), Arc<SharedRooms>>>> = OnceLock::new();
    HOMES.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Default)]
struct ChangeTracker {
    // A change of a Fleet's own entry voids its poll alone.
    polls: HashMap<(String, String), MovePoll>,
    seq: u64,
    stamps: Option<Vec<(PathBuf, Option<FileStamp>)>>,
}

struct MovePoll {
    can_return: bool,
    peer: fleets::Fleet,
    /// None: it asked without saying that it can follow.
    machine: Option<String>,
    at: std::time::Instant,
    /// Unix seconds of `at`, for the words.
    secs: i64,
    /// The computer its entry named when a look first compared them.
    seen: Option<Option<String>>,
    /// Its entry was seen to differ since it asked.
    void: bool,
}

type OwnerTellSink = Arc<dyn Fn(OwnerTell) + Send + Sync>;

/// The shared-room home in `fleetd-chat`. One `Arc<SharedRooms>` per chat folder is shared by the
/// HTTP door, `postop`, and `readop`, reading `chat.shared_rooms` live on every call.
pub struct SharedRooms {
    store: ChatStore,
    change: AtomicU64,
    change_tracker: Mutex<ChangeTracker>,
    indexes: Mutex<HashMap<String, ProjectIndex>>,
    on_owner_tell: Mutex<Option<OwnerTellSink>>,
}

impl SharedHome for SharedRooms {
    fn move_word(&self, fleet: fleets::AdmittedFollower<'_>) -> std::result::Result<Option<Value>, String> {
        let peer = fleet.fleet().clone();
        let word = self.signed_move(&peer, &fleet).map_err(|e| e.to_string())?;
        if fleet.returning.is_some() { return Ok(word); }
        // Shared still holds the admission lock. Never acquire it under the tracker.
        if peer.id != LOCAL_FLEET_ID && fleet.book == fleets::fleets_book_path(&self.store.global_dir) {
            let key = (peer.project.clone(), peer.id.clone());
            let mut tracker = self.change_tracker.lock().unwrap_or_else(|e| e.into_inner());
            tracker.polls.insert(key, MovePoll { peer, can_return: fleet.can_return, machine: fleet.machine, at: std::time::Instant::now(), secs: crate::readop::now_epoch(), seen: None, void: false });
        }
        Ok(word)
    }
    fn projects(&self) -> Vec<String> { self.projects() }
    fn rooms(&self, project: &str) -> Vec<String> { self.rooms_of(project) }
    fn ask(&self, project: &str, request: &Request) -> std::result::Result<Reply, String> {
        self.ask(project, request).map_err(|e| e.to_string())
    }
    fn change(&self) -> u64 { self.change() }
    fn shut(&self, project: &str) -> Option<String> { self.shut(project) }
    fn post_signed_row_for_room(
        &self,
        room: &str,
        signed_row: &Map<String, Value>,
        caller: &crate::postop::Caller,
    ) -> std::result::Result<Option<(Vec<String>, Map<String, Value>, bool)>, String> {
        let Some(project) = SharedConfig::from_settings(&self.store.settings())
            .room_to_project
            .get(&slug(room))
            .cloned()
        else {
            return Ok(None);
        };
        self.post_signed_row(&project, room, signed_row, caller).map(Some).map_err(|e| e.to_string())
    }
    fn bind_owner_tell(&self, sink: Arc<dyn Fn(OwnerTell) + Send + Sync>) {
        self.bind_owner_tell(sink);
    }
    fn pending_owner_tells(&self) -> Vec<OwnerTell> {
        self.pending_owner_tells()
    }
    fn mark_owner_told(&self, project_id: &str, entry_ids: &[String]) -> std::result::Result<bool, String> {
        self.mark_owner_told(project_id, entry_ids).map_err(|e| e.to_string())
    }
}

// A healthy follower checks hourly. Allow ten minutes for scheduling and network delays.
const POLL_LIFE: std::time::Duration = std::time::Duration::from_secs(70 * 60);

impl SharedRooms {
    /// Unknown includes old clients, limited grants and machines we cannot identify.
    /// The final preflight already holds book -> project; do not relock either here.
    /// -> each Fleet that is not ready, and the line that says what is so of it.
    pub fn move_unready(&self, project: &str) -> Result<Vec<(String, String)>> {
        let root = &self.store.global_dir;
        let book = fleets::fleets_book_path(root);
        let stamp = || fs::symlink_metadata(&book).ok().map(|m| FileStamp::of(&m));
        let before = stamp();
        let admissions = fleets::move_peers(root, project).map_err(ChatError::InvalidInput)?;
        if before != stamp() { return Err(ChatError::InvalidInput("admissions changed during move preflight".into())); }
        let clock = crate::ownerclock::OwnerClock::of(&self.store.settings());
        let mut tracker = self.change_tracker.lock().unwrap_or_else(|e| e.into_inner());
        Ok(admissions.into_iter().filter_map(|(peer, machine, full)| {
            if peer.id == LOCAL_FLEET_ID { return None; }
            let id = peer.id.clone();
            let line = match tracker.polls.get_mut(&(project.to_owned(), id.clone())) {
                None => format!("older Fleet, or one that has not asked yet: {id} (a newer one asks within the hour)"),
                Some(poll) => {
                    poll.void |= poll.peer != peer || poll.seen.replace(machine.clone()).is_some_and(|was| was != machine);
                    match &poll.machine {
                        None => format!("older Fleet: {id}"),
                        Some(_) if poll.void || poll.at.elapsed() >= POLL_LIFE => format!("{id} has not asked since {}, it asks again within the hour", clock.when_epoch(poll.secs)),
                        Some(asked) if machine.as_ref() != Some(asked) => format!("{id} asks from another computer than the one admitted here"),
                        Some(_) if !full => format!("older Fleet: {id}"),
                        Some(_) => return None,
                    }
                }
            };
            Some((id, line))
        }).collect())
    }

    /// Return the ONE process-wide `Arc<SharedRooms>` for `store`'s chat folder. Creates zero
    /// files and takes zero disk locks; `chat.shared_rooms` is read live on every call.
    pub fn for_store(store: &ChatStore) -> Arc<Self> {
        let key = (
            canonical_key(&store.chat_dir),
            canonical_key(&store.global_dir),
            canonical_key(store.settings_root()),
        );
        let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(map.entry(key).or_insert_with(|| {
            Arc::new(Self {
                store: store.clone(),
                change: AtomicU64::new(0),
                change_tracker: Mutex::new(ChangeTracker::default()),
                indexes: Mutex::new(HashMap::new()),
                on_owner_tell: Mutex::new(None),
            })
        }))
    }

    /// Register the non-blocking callback invoked (after locks drop) whenever a commit's
    /// `Commit.tell` names this Fleet's owner (`OWNER`).
    pub fn bind_owner_tell(&self, sink: OwnerTellSink) {
        *self.on_owner_tell.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    /// Pending owner tells persisted across all configured shared projects.
    /// Pays zero disk syscalls when `chat.shared_rooms` is empty.
    pub fn pending_owner_tells(&self) -> Vec<OwnerTell> {
        let cfg = SharedConfig::from_settings(&self.store.settings());
        if cfg.project_to_rooms.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for pid in cfg.project_to_rooms.keys() {
            let Ok(_proj_lock) = self.project_lock(pid) else { continue };
            let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
            let idx = indexes.entry(pid.clone()).or_default();
            if self.sync_project(pid, idx).is_err() {
                continue;
            }
            for tell in &idx.owner_tells {
                // A mention taken back before it was read tells nobody: its row's own look says so.
                // Absence of a look is not deletion (cards and old rows need it).
                if idx.looks.get(&tell.n).is_some_and(|look| look.deleted_by.is_some()) {
                    continue;
                }
                if !idx.owner_told.iter().any(|id| id == &tell.entry_id) {
                    out.push(tell.clone());
                }
            }
        }
        out
    }

    /// Mark `entry_ids` in `project_id` as durably told/settled in `state.json` so neither a retry
    /// nor a restart pushes them again.
    pub fn mark_owner_told(&self, project_id: &str, entry_ids: &[String]) -> Result<bool> {
        if entry_ids.is_empty() {
            return Ok(false);
        }
        self.store.may_write()?;
        let pid = slug(project_id);
        let _proj_lock = self.project_lock(&pid)?;
        let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
        let idx = indexes.entry(pid.clone()).or_default();
        self.sync_project(&pid, idx)?;
        let mut changed = false;
        let before = idx.owner_tells.len();
        idx.owner_tells.retain(|t| !entry_ids.iter().any(|id| id == &t.entry_id));
        if idx.owner_tells.len() != before {
            changed = true;
        }
        for id in entry_ids {
            if !idx.owner_told.iter().any(|seen| seen == id) {
                idx.owner_told.push(id.clone());
                changed = true;
            }
        }
        if idx.owner_told.len() > MAX_OWNER_TOLD {
            let drop_n = idx.owner_told.len() - MAX_OWNER_TOLD;
            idx.owner_told.drain(..drop_n);
        }
        if changed {
            self.write_state_doc(&pid, idx)?;
        }
        Ok(changed)
    }

    /// Open the shared-room home for `store`. Returns `None` while `chat.shared_rooms` has no valid
    /// shared rooms (0 extra locks, 0 syscalls on `<chat_dir>/shared/`).
    pub fn open(store: &ChatStore) -> Option<Arc<Self>> {
        Self::open_with_settings(store, &store.settings())
    }

    pub(crate) fn open_with_settings(store: &ChatStore, settings: &Settings) -> Option<Arc<Self>> {
        let cfg = SharedConfig::from_settings(settings);
        if cfg.project_to_rooms.is_empty() { return None; }
        Some(Self::for_store(store))
    }

    /// Monotonic counter incremented after every committed row across all shared projects,
    /// including commits made by other processes (e.g. a local CLI `fleet chat post`).
    /// Pays zero disk stats when `chat.shared_rooms` is empty; otherwise stats `state.json`,
    /// `ops.jsonl`, and configured room `.jsonl` files via `symlink_metadata` (no file reads).
    pub fn change(&self) -> u64 {
        let cfg = SharedConfig::from_settings(&self.store.settings());
        if cfg.project_to_rooms.is_empty() {
            return self.change.load(Ordering::Acquire);
        }
        let mut tracker = self.change_tracker.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.disk_stamps(&cfg);
        match &tracker.stamps {
            None => {
                tracker.stamps = Some(current);
            }
            Some(prev) if *prev != current => {
                tracker.seq = tracker.seq.saturating_add(1);
                self.change.store(tracker.seq, Ordering::Release);
                tracker.stamps = Some(current);
            }
            Some(_) => {}
        }
        tracker.seq
    }

    fn disk_stamps(&self, cfg: &SharedConfig) -> Vec<(PathBuf, Option<FileStamp>)> {
        let mut out = Vec::new();
        for (pid, rooms) in &cfg.project_to_rooms {
            let stat = |p: PathBuf| {
                let stamp = fs::symlink_metadata(&p).ok().map(|m| FileStamp::of(&m));
                (p, stamp)
            };
            out.push(stat(self.state_file(pid)));
            out.push(stat(self.ops_file(pid)));
            for room in rooms {
                out.push(stat(self.room_file(pid, room)));
            }
        }
        out
    }

    fn record_local_commit(
        &self,
        target_path: &Path,
        target_stamp: FileStamp,
        state_path: &Path,
        state_stamp: Option<FileStamp>,
    ) {
        let mut tracker = self.change_tracker.lock().unwrap_or_else(|e| e.into_inner());
        tracker.seq = tracker.seq.saturating_add(1);
        self.change.store(tracker.seq, Ordering::Release);
        if let Some(stamps) = tracker.stamps.as_mut() {
            for (path, stamp) in stamps.iter_mut() {
                if path == target_path {
                    *stamp = Some(target_stamp);
                } else if path == state_path {
                    *stamp = state_stamp;
                }
            }
        }
    }

    /// Sorted list of configured shared project IDs, read live from `chat.shared_rooms`.
    pub fn projects(&self) -> Vec<String> {
        SharedConfig::from_settings(&self.store.settings()).project_to_rooms.keys().cloned().collect()
    }

    /// Why nothing of `project` is written here: a newer Fleet keeps it, under rules this program does not have. Read anew
    /// each time, and nothing is written for it.
    pub fn shut(&self, project: &str) -> Option<String> {
        match read_state_doc(&self.state_file(project)) {
            Err(ChatError::NewerFiles(why)) => Some(why),
            _ => None,
        }
    }

    /// Execute one shared-room request against `project` using `fleetd_room::decide` and `fold`.
    pub fn ask(&self, project: &str, req: &Request) -> Result<Reply> {
        self.run(project, &mut req.clone(), None, None).map(|(reply, _)| reply)
    }

    pub(crate) fn rooms_of(&self, project: &str) -> Vec<String> {
        SharedConfig::from_settings(&self.store.settings())
            .project_to_rooms
            .get(&slug(project))
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn room_file(&self, project: &str, room: &str) -> PathBuf { shared_room_path(&self.store, project, room) }
    pub(crate) fn ops_file(&self, project: &str) -> PathBuf { shared_project_dir(&self.store, project).join(OPS_FILE) }
    pub(crate) fn state_file(&self, project: &str) -> PathBuf { shared_project_dir(&self.store, project).join(STATE_FILE) }

    /// Read a shared room's rows through `fleetd_room::fold_message` (`Look`) for CLI readers
    /// (`readop`, `postop`): draws only message-like rows (`Message`, `Card`, `Answer`, `Work`,
    /// `Other`), keeps deleted messages in place as `(deleted)` naming nobody, renders edited
    /// messages as `<body_now> (edited)`, and strips mutated `ksig` (preserving `rc`) so `Verifier`
    /// never flags a false `BAD-SIG` on a row whose words are not out of the file yet.
    /// Preserves `Checked::fault` and `Checked::identity`.
    pub(crate) fn read_checked_room(&self, project: &str, room: &str) -> Arc<crate::rows::Checked> {
        self.read_checked_room_inner(project, room, false)
    }

    /// Like [`Self::read_checked_room`], omitting deleted tombstones for `fleet chat search` so
    /// deleted messages never match searches (neither their old words nor `(deleted)`).
    pub(crate) fn read_checked_room_live(&self, project: &str, room: &str) -> Arc<crate::rows::Checked> {
        self.read_checked_room_inner(project, room, true)
    }

    fn read_checked_room_inner(
        &self,
        project: &str,
        room: &str,
        omit_deleted: bool,
    ) -> Arc<crate::rows::Checked> {
        let path = self.room_file(project, room);
        let raw = crate::rows::read_checked_path_render(&self.store, &path);
        let mut parsed: Vec<Option<Entry>> = Vec::with_capacity(raw.rows.len());
        let mut looks: BTreeMap<u64, Look> = BTreeMap::new();
        for row in &raw.rows {
            let entry = parse_entry_obj(row, &path).ok();
            if let Some(ref e) = entry {
                fold_entry_looks(&mut looks, e);
            }
            parsed.push(entry);
        }
        let mut out = crate::rows::Checked {
            rows: Vec::with_capacity(raw.rows.len()),
            starts: Vec::with_capacity(raw.starts.len()),
            ends: Vec::with_capacity(raw.ends.len()),
            fault: raw.fault.clone(),
            identity: raw.identity,
        };
        for ((row, (&start, &end)), entry) in raw
            .rows
            .iter()
            .zip(raw.starts.iter().zip(raw.ends.iter()))
            .zip(parsed)
        {
            let Some(entry) = entry else {
                out.rows.push(row.clone());
                out.starts.push(start);
                out.ends.push(end);
                continue;
            };
            if !matches!(
                entry.said.kind,
                Kind::Message | Kind::Card | Kind::Answer | Kind::Work | Kind::Other(_)
            ) {
                continue;
            }
            let look = looks.get(&entry.n);
            let mut row = row.clone();
            match look {
                Some(look) if look.deleted_by.is_some() => {
                    if omit_deleted {
                        continue;
                    }
                    row.insert("text".into(), json!("(deleted)"));
                    row.remove("to");
                    row.remove("addressees");
                    strip_mutated_ksig(&mut row);
                }
                Some(look) if look.body.is_some() => {
                    if let Some(body) = look.body.as_ref() {
                        row.insert("text".into(), Value::String(format!("{body} (edited)")));
                        strip_mutated_ksig(&mut row);
                    }
                }
                // An immediate acceptance has no body. Give it words only in the chat view:
                // addresses() rightly assumes an unreadable foreign message might call anyone.
                _ if entry.said.kind == Kind::Work && entry.said.state.as_deref() == Some("accepted")
                    && !row.contains_key("text") && matches!(entry.adds.work.as_slice(),
                        [fleetd_room::WorkItem::Accepted { id, agent_id }]
                            if Some(id) == entry.said.work_id.as_ref() && agent_id == &entry.actor.id) => {
                    row.insert("text".into(), json!(format!("{} took it", fleetd_infra::outside::plain_name(&entry.actor.id))));
                }
                _ => {}
            }
            out.rows.push(row);
            out.starts.push(start);
            out.ends.push(end);
        }
        Arc::new(out)
    }

    fn project_lock(&self, project: &str) -> Result<crate::store::RoomLockGuard> {
        self.store.named_lock(&format!("shared-project-{}.lock", slug(project)))
    }

    /// Resolve a Fleet row id to its shared-room `Entry.id` (`e<n>-...`) for `Post::Message.reply_to`.
    fn resolve_parent_entry_id(&self, pid: &str, room: &str, reply_to: &str) -> Option<String> {
        if reply_to.starts_with('e') && reply_to.contains('-') { return Some(reply_to.to_owned()); }
        let checked = crate::rows::read_checked_path_render(&self.store, &self.room_file(pid, room));
        checked.rows.iter().rev().find_map(|row| {
            let rid = row.get("id").and_then(Value::as_str)?;
            if rid != reply_to { return None; }
            row.get("ksig")
                .and_then(|k| k.get("rc"))
                .or_else(|| row.get("rc"))
                .and_then(|rc| rc.get("entry_id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| Some(rid.to_owned()))
        })
    }

    /// Single live write gate for signed Fleet seat posts/replies from `postop.rs`.
    /// Local signed key calls are always `By::Key` + `Via::Api` (never `By::Typed` + `Via::Page`).
    /// Answers the lines the poster is told, the row as the room holds it, and whether this call wrote it.
    pub(crate) fn post_signed_row(
        &self,
        project: &str,
        room: &str,
        signed_row: &Map<String, Value>,
        caller: &crate::postop::Caller,
    ) -> Result<(Vec<String>, Map<String, Value>, bool)> {
        let (pid, room_slug) = (slug(project), slug(room.trim().trim_start_matches('#')));
        let is_owner = caller.name.eq_ignore_ascii_case(OWNER)
            || caller.name.eq_ignore_ascii_case(fleetd_infra::outside::ADMIN_NAME)
            || crate::postop::owner_names(&self.store.settings())
                .iter()
                .any(|o| o.eq_ignore_ascii_case(&caller.name));
        let (room_caller, from, ensure_seat) = if is_owner {
            (
                Caller {
                    id: OWNER.into(),
                    name: caller.name.clone(),
                    sort: Sort::Person,
                    by: By::Key,
                    via: Via::Api,
                    caller: caller.principal_id.clone(),
                    visit: None,
                },
                Speaker::default(),
                None,
            )
        } else {
            (
                Caller {
                    id: LOCAL_FLEET_ID.into(),
                    name: LOCAL_FLEET_ID.into(),
                    sort: Sort::Fleet,
                    by: By::Key,
                    via: Via::Fleet,
                    // As a Fleet that joined knows this computer ([`SharedRooms::mark_ours`]).
                    caller: Some(LOCAL_FLEET_ID.into()),
                    visit: None,
                },
                Speaker { work_id: None, agent_id: Some(caller.name.clone()) },
                Some(caller.name.as_str()),
            )
        };
        let body = signed_row.get("text").and_then(Value::as_str).unwrap_or("").to_owned();
        let reply_to = signed_row
            .get("reply_to")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .and_then(|r| self.resolve_parent_entry_id(&pid, &room_slug, r));
        let mut owners = crate::postop::owner_names(&self.store.settings());
        owners.push(fleetd_infra::outside::ADMIN_NAME.to_owned());
        let mentions = crate::post::extract_mentions(&body).into_iter().map(|name| if owners.iter().any(|o| o.eq_ignore_ascii_case(&name)) { OWNER.to_owned() } else { name }).collect();
        let request_id = signed_row
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fresh_hex(6));
        let mut req = Request {
            caller: room_caller,
            op: Op::Post {
                room: room_slug.clone(),
                request_id,
                post: Post::Message { body, mentions, reply_to, thread: false, attachments: Vec::new(), meld: None, from },
                mark: None,
            },
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        let (reply, nobody) = self.run(&pid, &mut req, Some(signed_row), ensure_seat)?;
        let wrote = matches!(&reply, Reply::New(_));
        let row = match reply {
            Reply::New(entry) => build_commit_row(&entry, Some(signed_row))?,
            Reply::Said(Answer::Repeat(entry)) => build_commit_row(&entry, Some(signed_row))?,
            Reply::Said(Answer::No(refusal)) => {
                return Err(match self.shut(&pid) {
                    Some(why) => ChatError::NewerFiles(format!("fleet chat: {why}")),
                    None => ChatError::Unauthorized(format!("fleet chat: shared room #{room_slug} refused post ({refusal:?})")),
                });
            }
            Reply::Said(answer) => {
                return Err(ChatError::InvalidInput(format!("fleet chat: shared room #{room_slug} returned unexpected answer ({answer:?})")));
            }
        };
        Ok((mention_lines(&nobody), row, wrote))
    }

    /// One request against `project`, and for a posted row the names that called nobody (none for
    /// every other request).
    fn run(
        &self,
        project: &str,
        req: &mut Request,
        signed_row: Option<&Map<String, Value>>,
        ensure_local_seat: Option<&str>,
    ) -> Result<(Reply, Vec<String>)> {
        self.store.may_write()?;
        let pid = slug(project);
        let cfg = SharedConfig::from_settings(&self.store.settings());
        let Some(open_room_ids) = cfg.project_to_rooms.get(&pid) else {
            return Ok((Reply::Said(Answer::No(Refusal::NotFound)), Vec::new()));
        };
        let (reply, owner_tell, nobody) = {
            let _proj_lock = self.project_lock(&pid)?;
            let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
            let idx = indexes.entry(pid.clone()).or_default();
            match self.sync_project(&pid, idx) {
                Err(ChatError::NewerFiles(_)) => return Ok((Reply::Said(Answer::No(Refusal::NewerRules)), Vec::new())),
                synced => synced?,
            }
            if !matches!(req.op, Op::Begin(_)) {
                self.sync_configured_rooms_locked(&pid, idx, open_room_ids)?;
                self.sync_people_locked(&pid, idx)?;
            }
            if let Some(seat) = ensure_local_seat {
                self.ensure_local_agent_locked(&pid, idx, seat)?;
            }
            let theirs = |idx: &ProjectIndex, fleet: &str| -> Vec<(String, bool)> {
                let agents = idx.project.iter().flat_map(|p| p.setup.agents.list.iter());
                agents.filter(|a| a.fleet_id == fleet).map(|a| (a.name.clone(), a.visit.is_some())).collect()
            };
            let other = match &req.op {
                Op::Agents(own) if own.fleet_id != LOCAL_FLEET_ID && req.caller.sort == Sort::Fleet && req.caller.id == own.fleet_id => Some((own.fleet_id.clone(), theirs(idx, &own.fleet_id))),
                _ => None,
            };
            let nobody = match &mut req.op {
                Op::Post { post: Post::Message { mentions, .. }, .. } => {
                    let held = idx.project.as_ref().map(|p| Held::of(p, &self.store.settings())).unwrap_or_default();
                    let (called, left) = held.mentions(mentions, signed_row.is_some());
                    *mentions = called;
                    left
                }
                // What an agent said here stays its own: a visitor comes under no id that somebody else's had.
                Op::Agents(own) if own.list.iter().any(|a| a.visit.is_some()) => {
                    let fleet = own.fleet_id.clone();
                    match own.list.iter().find(|a| idx.anothers(&a.id, &fleet)) {
                        Some(taken) if own.strict => {
                            let why = format!("{} is or was the id of another agent here", taken.id);
                            return Ok((Reply::Said(Answer::No(Refusal::Bad(why.into()))), Vec::new()));
                        }
                        _ => own.list.retain(|a| !idx.anothers(&a.id, &fleet)),
                    }
                    Vec::new()
                }
                _ => Vec::new(),
            };
            // Behind the mentions: what is signed is what the row says.
            self.mark_ours(&pid, req);
            let (reply, owner_tell) = self.decide_and_commit_locked(&pid, idx, req, signed_row)?;
            if let (Some((fleet, before)), Reply::New(_)) = (other, &reply) {
                let after = theirs(idx, &fleet);
                let said = match (before.is_empty(), after.is_empty()) {
                    (true, false) if !after.iter().any(|a| a.1) => Some(format!("{fleet} is in this room now, with {}.", after.iter().map(|a| a.0.as_str()).collect::<Vec<_>>().join(", "))),
                    (false, true) if !before.iter().any(|a| a.1) => Some(format!("{fleet} has left: none of its agents is in this room now.")),
                    _ => None,
                };
                if let Some(body) = said {
                    for room in open_room_ids {
                        self.say_locked(&pid, idx, room, body.clone())?;
                    }
                }
            }
            (reply, owner_tell, nobody)
        };
        if let Some(tell) = owner_tell {
            let sink = self.on_owner_tell.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(cb) = sink {
                cb(tell);
            }
        }
        Ok((reply, nobody))
    }

    /// One line of the home's own in `room`: it calls nobody.
    fn say_locked(&self, pid: &str, idx: &mut ProjectIndex, room: &str, body: String) -> Result<()> {
        let fleet = Caller { id: HOME_ID.into(), name: "Fleet".into(), sort: Sort::Service, by: By::Key, via: Via::Fleet, caller: None, visit: None };
        let post = Post::Message { body, mentions: Vec::new(), reply_to: None, thread: false, attachments: Vec::new(), meld: None, from: Speaker::default() };
        let req = Request { caller: fleet, op: Op::Post { room: room.to_owned(), request_id: fresh_hex(8), post, mark: None }, now: now_ms(), fresh: fresh_hex(8) };
        let _ = self.decide_and_commit_locked(pid, idx, &req, None)?;
        Ok(())
    }

    /// This computer's mark on what an agent of this home says, so that a Fleet that joined and said yes to it sees that the
    /// words are these (`fleetd_infra::roommark`). A person's words have none, at home as anywhere.
    fn mark_ours(&self, project: &str, req: &mut Request) {
        if (&req.caller.sort, req.caller.id.as_str()) != (&Sort::Fleet, LOCAL_FLEET_ID) { return; }
        let Op::Post { room, request_id, post: Post::Message { body, mentions, reply_to, meld, from, .. }, mark: mark @ None } = &mut req.op else { return };
        let Some(agent) = &from.agent_id else { return };
        match crate::agreement::load_machine_seed(&self.store) {
            Ok(Some(seed)) => {
                let said = json!({ "kind": "message", "request_id": request_id, "body": body, "mentions": mentions, "reply_to": reply_to, "meld": meld, "agent_id": agent });
                let signed = |post| fleetd_infra::roommark::sign(&seed, project, room, agent, req.now, post);
                *mark = said.as_object().and_then(|post| signed(post).as_object().cloned());
            }
            Ok(None) => {}
            Err(why) => eprintln!("fleet chat: our key does not read, so what #{room} hears from here has no mark: {why}"),
        }
    }

    /// Begin a new project or sync its configured open rooms (`only.is_none() && meld.is_none()`)
    /// while preserving any private talks (`only.is_some()`) and mirrored melds (`meld.is_some()`).
    /// Caller holds `project_lock`.
    fn sync_configured_rooms_locked(&self, pid: &str, idx: &mut ProjectIndex, open_room_ids: &[String]) -> Result<()> {
        let desired_open: Vec<Room> = open_room_ids.iter().map(|id| Room { id: id.clone(), name: id.clone(), only: None, meld: None }).collect();
        if idx.project.is_none() && idx.head == 0 {
            let ts = now_ms().max(2);
            // Use `ts - 1` for initial Setup parts so an immediate caller Op::Setup stamped with
            // `now_ms()` in the very same millisecond is strictly newer (`new.version > held.version`).
            let init_v = ts - 1;
            let begin = Request {
                caller: fleets::owner(OWNER.into()),
                op: Op::Begin(Setup {
                    id: pid.to_owned(),
                    name: pid.to_owned(),
                    audience: Audience { version: init_v, team_id: pid.to_owned(), owners: vec![OWNER.into()], members: Vec::new(), viewers: Vec::new() },
                    rooms: Part { version: init_v, list: desired_open },
                    agents: Part { version: init_v, list: Vec::new() },
                    guests: Part { version: init_v, list: BTreeMap::new() },
                }),
                now: ts,
                fresh: fresh_hex(8),
            };
            let _ = self.decide_and_commit_locked(pid, idx, &begin, None)?;
            idx.synced_open_rooms = Some(open_room_ids.to_vec());
            return Ok(());
        }
        if idx.synced_open_rooms.as_deref() == Some(open_room_ids) {
            return Ok(());
        }
        if let Some(proj) = idx.project.as_ref() {
            let current_open: Vec<&Room> = proj.setup.rooms.list.iter().filter(|r| r.only.is_none() && r.meld.is_none()).collect();
            let same_open = current_open.len() == desired_open.len()
                && current_open.iter().zip(&desired_open).all(|(a, b)| a.id == b.id && a.name == b.name);
            if !same_open {
                let mut merged = desired_open;
                // Preserve every private talk (`Room.only.is_some()`) and mirrored meld room (`Room.meld.is_some()`).
                merged.extend(proj.setup.rooms.list.iter().filter(|r| r.only.is_some() || r.meld.is_some()).cloned());
                let version = now_ms().max(proj.setup.rooms.version.saturating_add(1));
                let setup_req = Request {
                    caller: fleets::owner(OWNER.into()),
                    op: Op::Setup(NewSetup {
                        rooms: Some(Part { version, list: merged }),
                        reason: Some(format!("{SHARED_ROOMS_KEY} updated")),
                        ..NewSetup::default()
                    }),
                    now: version,
                    fresh: fresh_hex(8),
                };
                let _ = self.decide_and_commit_locked(pid, idx, &setup_req, None)?;
            }
        }
        idx.synced_open_rooms = Some(open_room_ids.to_vec());
        Ok(())
    }

    /// The team of the project beside the owner is whoever his list of people (`console.visitors`) gives a role in it now, each by
    /// the id of his line: an owner of it as owner, an admin and a member as member, a viewer as viewer. Whoever is off the list,
    /// or whose last day is over, is out at the next question. An id that is not of the list stays as it stands. While the
    /// projects do not read, nothing is changed: the console lets nobody in then. Caller holds `project_lock`.
    fn sync_people_locked(&self, pid: &str, idx: &mut ProjectIndex) -> Result<()> {
        let Some(team) = idx.project.as_ref().map(|p| p.setup.audience.clone()) else { return Ok(()) };
        let listed = Listed::standing(self.store.settings().lookup(people_list::KEY).as_ref());
        let held: BTreeMap<String, usize> = [&team.owners, &team.members, &team.viewers].into_iter().enumerate()
            .flat_map(|(part, ids)| ids.iter().filter(|id| people_list::is_id(id)).map(move |id| (id.clone(), part))).collect();
        if held.is_empty() && listed.iter().all(|one| one.grants.is_empty()) { return Ok(()); }
        let Some(projects) = crate::owner_cards::registered_projects(self.store.settings_root()) else { return Ok(()) };
        let here = |project: &str| kept_as(&projects, project).as_deref() == Some(pid);
        let part = |role: &str| match role { "owner" => 0, "admin" | "member" => 1, _ => 2 };
        let now: BTreeMap<String, usize> = listed.iter().filter_map(|one| Some((one.id.clone(), part(&one.grants.iter().find(|grant| here(&grant.project))?.role)))).collect();
        let changed: BTreeSet<&String> = held.keys().chain(now.keys()).filter(|id| held.get(*id) != now.get(*id)).collect();
        for id in changed {
            // The row of a change names one person, and the team as it is with him.
            let Some(mut audience) = idx.project.as_ref().map(|p| p.setup.audience.clone()) else { return Ok(()) };
            for (n, ids) in [&mut audience.owners, &mut audience.members, &mut audience.viewers].into_iter().enumerate() {
                ids.retain(|held| held != id);
                if now.get(id) == Some(&n) { ids.push(id.clone()); }
            }
            audience.version = now_ms().max(audience.version.saturating_add(1));
            let change = TeamChange::Member { team_id: audience.team_id.clone(), person_id: id.clone(), on: now.contains_key(id) };
            let setup = Request {
                caller: fleets::owner(OWNER.into()), now: now_ms(), fresh: fresh_hex(8),
                op: Op::Setup(NewSetup { audience: Some((audience, change)), reason: Some(format!("{} updated", people_list::KEY)), ..NewSetup::default() }),
            };
            let _ = self.decide_and_commit_locked(pid, idx, &setup, None)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mirror_meld_turn(
        &self,
        project: &str,
        meld_room_id: &str,
        meld_room_name: &str,
        meld: fleetd_room::Meld,
        speaker: &str,
        is_service: bool,
        request_id: &str,
        body: &str,
        meld_word: &str,
    ) -> Result<bool> {
        self.store.may_write()?;
        let pid = slug(project);
        let cfg = SharedConfig::from_settings(&self.store.settings());
        let Some(open_room_ids) = cfg.project_to_rooms.get(&pid) else {
            return Ok(false);
        };
        let room_id: String = meld_room_id.chars().take(100).collect();
        if room_id.is_empty() {
            return Ok(false);
        }
        let room_name = plain_room_name(meld_room_name, &room_id);
        let _proj_lock = self.project_lock(&pid)?;
        let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
        let idx = indexes.entry(pid.clone()).or_default();
        self.sync_project(&pid, idx)?;
        self.sync_configured_rooms_locked(&pid, idx, open_room_ids)?;

        if let Some(proj) = idx.project.as_ref() {
            let mut rooms = proj.setup.rooms.list.clone();
            let mut changed = false;
            if let Some(existing) = rooms.iter_mut().find(|r| r.id == room_id) {
                if let Some(held) = existing.meld.as_mut() {
                    if !meld.question.is_empty() && held.question != meld.question {
                        held.question = meld.question.clone();
                        changed = true;
                    }
                    for party in &meld.parties {
                        if !held.parties.iter().any(|p| p == party) {
                            held.parties.push(party.clone());
                            changed = true;
                        }
                    }
                } else {
                    existing.meld = Some(meld.clone());
                    changed = true;
                }
                if existing.name != room_name {
                    existing.name = room_name.clone();
                    changed = true;
                }
            } else {
                rooms.push(Room { id: room_id.clone(), name: room_name, only: None, meld: Some(meld.clone()) });
                changed = true;
            }
            if changed {
                let version = now_ms().max(proj.setup.rooms.version.saturating_add(1));
                let setup_req = Request {
                    caller: fleets::owner(OWNER.into()),
                    op: Op::Setup(NewSetup {
                        rooms: Some(Part { version, list: rooms }),
                        reason: Some(format!("meld room {room_id} mirrored")),
                        ..NewSetup::default()
                    }),
                    now: version,
                    fresh: fresh_hex(8),
                };
                let _ = self.decide_and_commit_locked(&pid, idx, &setup_req, None)?;
            }
        }

        for party in &meld.parties {
            if !party.is_empty() {
                self.ensure_local_agent_locked(&pid, idx, party)?;
            }
        }
        if !is_service && !speaker.is_empty() {
            self.ensure_local_agent_locked(&pid, idx, speaker)?;
        }

        let (caller, from) = if is_service {
            (
                Caller {
                    id: speaker.to_owned(),
                    name: speaker.to_owned(),
                    sort: Sort::Service,
                    by: By::Key,
                    via: Via::Fleet,
                    caller: None,
                    visit: None,
                },
                Speaker::default(),
            )
        } else {
            (
                Caller {
                    id: LOCAL_FLEET_ID.into(),
                    name: LOCAL_FLEET_ID.into(),
                    sort: Sort::Fleet,
                    by: By::Key,
                    via: Via::Fleet,
                    caller: Some(LOCAL_FLEET_ID.into()),
                    visit: None,
                },
                Speaker { work_id: None, agent_id: Some(speaker.to_owned()) },
            )
        };
        let mut req = Request {
            caller,
            op: Op::Post {
                room: room_id,
                request_id: request_id.to_owned(),
                post: Post::Message {
                    body: body.to_owned(),
                    mentions: Vec::new(),
                    reply_to: None,
                    thread: false,
                    attachments: Vec::new(),
                    meld: Some(meld_word.to_owned()),
                    from,
                },
                mark: None,
            },
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        self.mark_ours(&pid, &mut req);
        let (reply, owner_tell) = self.decide_and_commit_locked(&pid, idx, &req, None)?;
        drop(indexes);
        drop(_proj_lock);
        if let Some(tell) = owner_tell {
            let sink = self.on_owner_tell.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(cb) = sink {
                cb(tell);
            }
        }
        match reply {
            Reply::New(_) => Ok(true),
            Reply::Said(Answer::Repeat(_)) => Ok(false),
            Reply::Said(Answer::No(refusal)) => Err(ChatError::InvalidInput(format!("shared meld mirror refused ({refusal:?})"))),
            Reply::Said(other) => Err(ChatError::InvalidInput(format!("shared meld mirror unexpected answer ({other:?})"))),
        }
    }

    fn ensure_local_agent_locked(&self, pid: &str, idx: &mut ProjectIndex, seat: &str) -> Result<()> {
        let agent = Agent { id: seat.to_owned(), name: seat.to_owned(), fleet_id: LOCAL_FLEET_ID.into(), runs_on: Some(LOCAL_FLEET_ID.into()), paid_by: None, reads_answers: false, visit: None };
        let own = OwnAgents { fleet_id: LOCAL_FLEET_ID.into(), list: vec![agent], more: true, strict: false, reason: format!("local seat {seat} posted") };
        let setup_req = Request { caller: fleets::owner(OWNER.into()), op: Op::Agents(own), now: now_ms(), fresh: fresh_hex(8) };
        let _ = self.decide_and_commit_locked(pid, idx, &setup_req, None)?;
        Ok(())
    }

    fn decide_and_commit_locked(
        &self,
        pid: &str,
        idx: &mut ProjectIndex,
        req: &Request,
        signed_row: Option<&Map<String, Value>>,
    ) -> Result<(Reply, Option<OwnerTell>)> {
        let mut snap = Snapshot {
            project: idx.project.clone(),
            head: idx.head,
            floor: idx.floor,
            found: BTreeMap::new(),
            rows: None,
            looks: BTreeMap::new(),
        };
        // Only this home's person owns its agents. Running here does not make a visitor ours.
        let mut context = CallContext::default();
        if req.caller.sort == Sort::Person && req.caller.id == OWNER && matches!(req.op, Op::Post { .. }) {
            if let Some(project) = &snap.project {
                context.agent_owners.extend(project.setup.agents.list.iter()
                    .filter(|a| a.fleet_id == LOCAL_FLEET_ID && a.visit.is_none())
                    .map(|a| (a.id.clone(), OWNER.to_owned())));
            }
        }
        // Whoever is here by the owner's list calls as in an ordinary room, named or by an answer in a thread: nobody without the
        // word that lets him ask for work, and no agent of ours on the owner's own plan.
        if people_list::is_id(&req.caller.id) && matches!(req.op, Op::Post { .. }) {
            let (works, plans) = (lets_work(&self.store, &req.caller.id, pid).is_some(), crate::roster::shared_plans(&self.store));
            let agents = snap.project.iter().flat_map(|p| p.setup.agents.list.iter());
            context.personal = agents.filter(|a| !works || (a.fleet_id == LOCAL_FLEET_ID && !plans(&a.id))).map(|a| a.id.clone()).collect();
        }
        for _ in 0..MAX_LOAD_ROUNDS {
            match context.decide(&snap, req) {
                Decision::Load(need) => {
                    for key in need.keys {
                        let entry = match idx.locate_key(&key) {
                            Some(loc) => self.read_entry_locs(idx, &[loc])?.pop(),
                            None => None,
                        };
                        if let Some(ref e) = entry {
                            idx.looks_for(e, &mut snap.looks);
                        }
                        snap.found.insert(key, entry);
                    }
                    if let Some(range) = need.range {
                        let entries = self.read_entry_locs(idx, &idx.locate_range(&range))?;
                        for e in &entries {
                            idx.looks_for(e, &mut snap.looks);
                        }
                        snap.rows = Some(entries);
                    }
                }
                Decision::Write(commit) => {
                    let entry = commit.entry.clone();
                    let tell = self.apply_commit(pid, idx, *commit, signed_row)?;
                    return Ok((Reply::New(Box::new(entry)), tell));
                }
                Decision::Say(mut answer) => {
                    if let Answer::Home(home) = &mut answer {
                        let mut people = crate::postop::owner_names(&self.store.settings());
                        people.push(fleetd_infra::outside::ADMIN_NAME.to_owned());
                        fleetd_room::leave_to_people(&mut home.calls, &people);
                    }
                    if let (Answer::Read { up_to }, Op::Read { room, .. }) = (&mut answer, &req.op) {
                        // Keep Person keys bare (e.g. `"owner"`) for backward compatibility with existing
                        // `state.json` read marks, and qualify non-Person sorts (`fleet:...`, `guest:...`,
                        // `service:...`) so a legacy Fleet whose id matches a person can never clobber it.
                        let reader_key = match req.caller.sort {
                            Sort::Person => req.caller.id.clone(),
                            Sort::Guest => format!("guest:{}", req.caller.id),
                            Sort::Fleet => format!("fleet:{}", req.caller.id),
                            Sort::Service => format!("service:{}", req.caller.id),
                        };
                        let mark = idx.read_up_to.entry(room.clone()).or_default().entry(reader_key).or_insert(0);
                        let further = *up_to > *mark;
                        *mark = (*mark).max(*up_to);
                        *up_to = *mark;
                        if further {
                            self.write_state_doc(pid, idx)?;
                            self.change.fetch_add(1, Ordering::Release);
                        }
                    }
                    return Ok((Reply::Said(answer), None));
                }
            }
        }
        Err(ChatError::UnknownStorage(format!("shared room project {pid} exceeded {MAX_LOAD_ROUNDS} load rounds")))
    }

    /// Reconcile in-memory byte-span index and `state.json` against disk under `project_lock`.
    fn sync_project(&self, pid: &str, idx: &mut ProjectIndex) -> Result<()> {
        let dir = shared_project_dir(&self.store, pid);
        let (state_doc, state_exists, state_stamp) = read_state_doc(&self.state_file(pid))?;
        let state_changed = state_stamp != idx.state_stamp;
        if state_changed {
            idx.rest = state_doc.rest;
            // Another process rewrote a file here. Device, inode and length may be the old ones again: a freed inode is soon reused.
            if state_doc.blanked != idx.blanked { idx.reset_rows(); }
            (idx.project, idx.head, idx.floor, idx.looks, idx.read_up_to, idx.owner_tells, idx.owner_told, idx.blanked, idx.state_stamp) = (
                state_doc.project,
                state_doc.head,
                state_doc.floor,
                state_doc.looks,
                state_doc.read_up_to,
                state_doc.owner_tells,
                state_doc.owner_told,
                state_doc.blanked,
                state_stamp,
            );
            idx.synced_open_rooms = None;
        }
        let jsonl_files: Vec<PathBuf> = match regular_files(&dir) {
            Ok(files) => files.into_iter().filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl")).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(ChatError::Io(e)),
        };
        let mut need_rescan = idx.scanned.len() != jsonl_files.len() || !jsonl_files.iter().all(|p| idx.scanned.contains_key(p));
        if !need_rescan {
            for path in &jsonl_files {
                let Some((_, meta)) = open_regular(path)? else { need_rescan = true; break; };
                let prev = idx.scanned[path];
                if prev.dev != meta.dev() || prev.ino != meta.ino() || meta.len() < prev.len { need_rescan = true; break; }
            }
        }
        if need_rescan { idx.reset_rows(); }

        let state_head = idx.head;
        let mut newly_scanned = Vec::new();
        for path in &jsonl_files {
            let Some((mut file, meta)) = open_regular(path)? else { continue };
            let (dev, ino, mut len) = (meta.dev(), meta.ino(), meta.len());
            let prev_len = idx.scanned.get(path).map_or(0, |s| s.len);
            let file_idx = idx.intern_file(path);
            if len > prev_len {
                len = scan_appended(&mut file, path, prev_len, len, file_idx, idx, &mut newly_scanned)?;
            }
            idx.scanned.insert(path.clone(), ScannedFile { dev, ino, len });
        }

        let disk_head = idx.by_n.keys().next_back().copied().unwrap_or(0);
        if disk_head > 0 && (!state_exists || idx.project.is_none()) {
            let locs: Vec<EntryLoc> = idx.by_n.values().copied().collect();
            let (mut project, mut looks) = (None, BTreeMap::new());
            for entry in &self.read_entry_locs(idx, &locs)? {
                project = fold(project, entry);
                fold_entry_looks(&mut looks, entry);
            }
            may_keep(&dir, idx, project.as_ref())?;
            (idx.project, idx.head, idx.looks) = (project, disk_head, looks);
            self.write_state_doc(pid, idx)?;
        } else if disk_head > state_head {
            let mut tail = if state_changed {
                let locs: Vec<EntryLoc> = idx.by_n.range((state_head + 1)..).map(|(_, &l)| l).collect();
                self.read_entry_locs(idx, &locs)?
            } else {
                newly_scanned.into_iter().filter(|e| e.n > state_head).collect()
            };
            tail.sort_by_key(|e| e.n);
            let mut project = idx.project.clone();
            for entry in &tail {
                project = fold(project, entry);
                fold_entry_looks(&mut idx.looks, entry);
            }
            may_keep(&dir, idx, project.as_ref())?;
            (idx.project, idx.head) = (project, disk_head);
            self.write_state_doc(pid, idx)?;
        }
        // A kill, or a build that kept them, left words behind.
        if self.blank_words_locked(pid, idx) { self.write_state_doc(pid, idx)?; }
        Ok(())
    }

    /// Takes the words that edits and deletes ended out of the rooms' files. The caller holds the project's lock and writes
    /// `state.json` after it. The row that ended them stands already, so a failure is said and tried again at the next look.
    /// -> whether anything was done.
    fn blank_words_locked(&self, pid: &str, idx: &mut ProjectIndex) -> bool {
        if idx.last_change <= idx.blanked { return false; }
        // Whoever was killed while writing left a whole copy; under this lock nobody else writes here.
        for entry in fs::read_dir(shared_project_dir(&self.store, pid)).into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|e| e == "tmp") { let _ = fs::remove_file(entry.path()); }
        }
        let mut by_file: BTreeMap<u32, Vec<(u64, u64)>> = BTreeMap::new();
        for (&message, changes) in idx.changes.iter().filter(|(_, ns)| ns.last() > Some(&idx.blanked)) {
            for &n in std::iter::once(&message).chain(changes) {
                if let Some(loc) = idx.by_n.get(&n) { by_file.entry(loc.file_idx).or_default().push((n, message)); }
            }
        }
        for (file_idx, rows) in by_file {
            if let Err(why) = self.blank_rows_locked(idx, file_idx, rows) {
                eprintln!("shared room {pid}: words that were deleted or changed still stand in a file here, tried again at the next look: {why}");
                return false;
            }
        }
        idx.blanked = idx.last_change;
        true
    }

    /// One room's file without the words of `rows` (a row, and the message it is or changes) that nobody can see any more.
    /// A reader has the old file or the new one, whole.
    fn blank_rows_locked(&self, idx: &mut ProjectIndex, file_idx: u32, mut rows: Vec<(u64, u64)>) -> Result<()> {
        let path = idx.files[file_idx as usize].clone();
        let room = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let _room_guard = self.store.room_lock(room)?;
        let old = fleetd_infra::fs::read_regular(&path)?;
        rows.sort_unstable();
        let (mut new, mut from) = (Vec::with_capacity(old.len()), 0);
        let mut moved: Vec<(u64, EntryLoc)> = Vec::new();
        for (n, message) in rows {
            let (Some(loc), Some(look), Some(changes)) = (idx.by_n.get(&n).copied(), idx.looks.get(&message), idx.changes.get(&message)) else { continue };
            let (start, end) = (loc.offset as usize, (loc.offset + loc.len) as usize);
            let raw = old.get(start..end).ok_or_else(|| ChatError::UnknownStorage(format!("{} is shorter than its rows", path.display())))?;
            let mut entry = parse_entry_bytes(raw, &path)?;
            let newest = changes.last();
            if !take_gone_words(&mut entry, look, newest == Some(&n)) { continue; }
            let mut line = serde_json::to_vec(&blanked_row(raw, &entry, newest)?)?;
            line.push(b'\n');
            new.extend_from_slice(&old[from..start]);
            moved.push((n, EntryLoc { file_idx, offset: new.len() as u64, len: line.len() as u64 }));
            new.extend_from_slice(&line);
            from = end;
        }
        if moved.is_empty() { return Ok(()); }
        new.extend_from_slice(&old[from..]);
        replace_atomic(&path, &new, ReplaceOptions { mode: 0o600 }).map_err(|e| ChatError::Io(std::io::Error::other(format!("{}: {e:?}", path.display()))))?;
        // Every row behind a shorter one stands further to the front now.
        let mut shift = 0i64;
        let mut next = moved.iter().peekable();
        for (n, loc) in idx.by_n.iter_mut().filter(|(_, loc)| loc.file_idx == file_idx) {
            match next.next_if(|(blanked, _)| blanked == n) {
                Some((_, now)) => {
                    shift = (now.offset + now.len) as i64 - (loc.offset + loc.len) as i64;
                    *loc = *now;
                }
                None => loc.offset = loc.offset.saturating_add_signed(shift),
            }
        }
        // Its new stamp, or none: then the next look reads it from the front.
        idx.scanned.remove(&path);
        if let Some((_, meta)) = open_regular(&path)? {
            idx.scanned.insert(path, ScannedFile { dev: meta.dev(), ino: meta.ino(), len: meta.len() });
        }
        Ok(())
    }

    fn apply_commit(&self, pid: &str, idx: &mut ProjectIndex, commit: Commit, signed_row: Option<&Map<String, Value>>) -> Result<Option<OwnerTell>> {
        if commit.moved.is_some() {
            return Err(ChatError::InvalidInput(format!("shared room project {pid}: this home cannot take in talk from another one yet; nothing was written")));
        }
        if commit.head != idx.head || commit.rev != idx.rev() {
            return Err(ChatError::Conflict(format!(
                "shared room project {pid} state moved (commit head={} rev={}, live head={} rev={})",
                commit.head, commit.rev, idx.head, idx.rev()
            )));
        }
        if commit.entry.n != idx.head + 1 {
            return Err(ChatError::InvalidInput(format!("shared room project {pid} commit n={} does not follow head={}", commit.entry.n, idx.head)));
        }
        let dir = shared_project_dir(&self.store, pid);
        let dir_existed = dir.exists();
        fs::create_dir_all(&dir)?;
        if !dir_existed {
            // A link to disk where the rooms are in RAM (`shared_kept`), and a folder is synced by no link.
            if let Some(shared_root) = dir.parent() { sync_dir(&fs::canonicalize(shared_root)?)?; }
            sync_dir(&dir)?;
        }
        // Lock hierarchy: project_lock (already held) < room_lock(room).
        let (target_path, _room_guard) = match &commit.entry.room_id {
            Some(room) => (self.room_file(pid, room), Some(self.store.room_lock(room)?)),
            None => (self.ops_file(pid), None),
        };
        let mut line = serde_json::to_vec(&build_commit_row(&commit.entry, signed_row)?)?;
        line.push(b'\n');
        ChatStore::check_row_line(&line).map_err(ChatError::InvalidInput)?;

        let file_existed = target_path.exists();
        let mut file = open_no_follow(&target_path, OpenOptions::new().create(true).read(true).append(true), false)?;
        let meta_before = file.metadata()?;
        if !meta_before.is_file() {
            return Err(ChatError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("shared room path is not a regular file: {}", target_path.display()))));
        }
        let mut offset = meta_before.len();
        if offset > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' { file.write_all(b"\n")?; offset += 1; }
        }
        file.write_all(&line)?;
        file.flush()?;
        file.sync_data()?;
        let meta_after = file.metadata()?;
        drop(file);
        if !file_existed { sync_dir(&dir)?; }
        drop(_room_guard);

        let target_stamp = FileStamp::of(&meta_after);
        let file_idx = idx.intern_file(&target_path);
        idx.insert_entry(&commit.entry, file_idx, offset, line.len() as u64)?;
        idx.scanned.insert(target_path.clone(), ScannedFile { dev: meta_after.dev(), ino: meta_after.ino(), len: meta_after.len() });
        idx.head = commit.entry.n;
        if let Some(proj) = commit.project { idx.project = Some(proj); }
        for (n, look) in commit.looks { idx.looks.insert(n, look); }
        let target_stamp = if self.blank_words_locked(pid, idx) { open_regular(&target_path)?.map_or(target_stamp, |(_, meta)| FileStamp::of(&meta)) } else { target_stamp };
        // Only this Fleet's own owner (`OWNER`); people coming in from outside are told by their own home.
        // Never copy `commit.entry.said.body`: only names, room, and why leave the room.
        let mut new_tell = None;
        if let (Some(told), Some(room_id)) = (
            commit.tell.iter().find(|t| t.person == OWNER),
            commit.entry.room_id.as_deref(),
        ) {
            if !idx.owner_told.iter().any(|id| id == &commit.entry.id)
                && !idx.owner_tells.iter().any(|t| t.entry_id == commit.entry.id)
            {
                let project_name = idx.project.as_ref().map_or_else(|| pid.to_owned(), |p| p.setup.name.clone());
                let room_name = idx
                    .project
                    .as_ref()
                    .and_then(|p| p.setup.rooms.list.iter().find(|r| r.id == room_id).map(|r| r.name.clone()))
                    .unwrap_or_else(|| room_id.to_owned());
                let people = crate::postop::owner_names(&self.store.settings());
                let calls = idx.project.as_ref().map(|p| p.setup.calls()).unwrap_or_default();
                let actor = &commit.entry.actor;
                let actor_name = fleetd_room::shown(&calls, &people, &actor.sort, &actor.id, &actor.name);
                let tell = OwnerTell {
                    project_id: pid.to_owned(),
                    project_name,
                    room_id: room_id.to_owned(),
                    room_name,
                    n: commit.entry.n,
                    entry_id: commit.entry.id.clone(),
                    actor_name,
                    why: told.why,
                    at: commit.entry.at,
                };
                idx.owner_tells.push(tell.clone());
                if idx.owner_tells.len() > MAX_OWNER_TELLS {
                    let drop_n = idx.owner_tells.len() - MAX_OWNER_TELLS;
                    idx.owner_tells.drain(..drop_n);
                }
                new_tell = Some(tell);
            }
        }
        self.write_state_doc(pid, idx)?;
        self.record_local_commit(&target_path, target_stamp, &self.state_file(pid), idx.state_stamp);
        Ok(new_tell)
    }

    fn write_state_doc(&self, pid: &str, idx: &mut ProjectIndex) -> Result<()> {
        let state_path = self.state_file(pid);
        if let Some(parent) = state_path.parent() { fs::create_dir_all(parent)?; }
        let bytes = serde_json::to_vec(&StateDoc {
            project: idx.project.clone(),
            head: idx.head,
            floor: idx.floor,
            looks: idx.looks.clone(),
            read_up_to: idx.read_up_to.clone(),
            owner_tells: idx.owner_tells.clone(),
            owner_told: idx.owner_told.clone(),
            blanked: idx.blanked,
            fleet: env!("CARGO_PKG_VERSION").to_owned(),
            rest: idx.rest.clone(),
        })?;
        replace_atomic(&state_path, &bytes, ReplaceOptions { mode: 0o600 })
            .map_err(|e| ChatError::Io(std::io::Error::other(format!("replace state.json: {e:?}"))))?;
        if let Some((_, meta)) = open_regular(&state_path)? { idx.state_stamp = Some(FileStamp::of(&meta)); }
        Ok(())
    }

    fn read_entry_locs(&self, idx: &ProjectIndex, locs: &[EntryLoc]) -> Result<Vec<Entry>> {
        let mut open_files: HashMap<u32, File> = HashMap::new();
        let (mut out, mut buf) = (Vec::with_capacity(locs.len()), Vec::new());
        for &loc in locs {
            let Some(path) = idx.files.get(loc.file_idx as usize) else { continue };
            let file = match open_files.entry(loc.file_idx) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let Some((f, _)) = open_regular(path)? else {
                        return Err(ChatError::UnknownStorage(format!("shared room file disappeared during read: {}", path.display())));
                    };
                    e.insert(f)
                }
            };
            let sz = usize::try_from(loc.len).map_err(|_| ChatError::UnknownStorage("shared room row length overflow".into()))?;
            buf.resize(sz, 0);
            file.read_exact_at(&mut buf, loc.offset)?;
            out.push(parse_entry_bytes(&buf, path)?);
        }
        Ok(out)
    }
}

fn fold_entry_looks(looks: &mut BTreeMap<u64, Look>, entry: &Entry) {
    for n in entry.touches() {
        if let Some(next) = fold_message(n, looks.get(&n).cloned(), entry) {
            looks.insert(n, next);
        }
    }
}

/// A newer writer was killed between its row and its `state.json`: the rows alone say the newer rules. The index is
/// dropped, so the next look reads them anew.
fn may_keep(dir: &Path, idx: &mut ProjectIndex, project: Option<&Project>) -> Result<()> {
    if project.is_none_or(|p| p.core <= fleetd_room::CORE) { return Ok(()); }
    *idx = ProjectIndex::default();
    let why = newer_sentence("");
    let said = format!("fleet chat: {}: {why}", dir.display());
    log_bad_word_once(&said, &said);
    Err(ChatError::NewerFiles(why))
}

fn read_state_doc(path: &Path) -> Result<(StateDoc, bool, Option<FileStamp>)> {
    let (doc, exists, stamp) = read_snapshot(path)?;
    if exists && doc.project.is_none() && open_regular(&path.with_file_name(keeper_move::GUARD))?.is_some() {
        return Err(ChatError::UnknownStorage("missing project in shared room move state".into()));
    }
    if let Some(why) = keeper_move::closed(&doc)? {
        return Err(ChatError::NewerFiles(why));
    }
    Ok((doc, exists, stamp))
}

fn read_snapshot(path: &Path) -> Result<(StateDoc, bool, Option<FileStamp>)> {
    let Some((mut file, meta)) = open_regular(path)? else {
        // Ordinary rooms can rebuild from rows. A move is not a row.
        if open_regular(&path.with_file_name(keeper_move::GUARD))?.is_some() {
            return Err(ChatError::UnknownStorage("missing shared room move state".into()));
        }
        return Ok((StateDoc::default(), false, None));
    };
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes)?;
    let doc: serde_json::Result<StateDoc> = serde_json::from_slice(&bytes);
    let newer = match &doc {
        Ok(d) if d.rest.contains_key(keeper_move::FIELD) => None,
        Ok(d) => d.project.as_ref().is_some_and(|p| p.core > fleetd_room::CORE).then(|| newer_sentence(&d.fleet)),
        Err(_) => newer_files(&bytes, "/project/core"),
    };
    if let Some(why) = newer {
        let said = format!("fleet chat: {}: {why}", path.display());
        log_bad_word_once(&said, &said);
        return Err(ChatError::NewerFiles(why));
    }
    let doc = doc
        .map_err(|e| ChatError::UnknownStorage(format!("shared room state.json is corrupt ({}): {e}", path.display())))?;
    Ok((doc, true, Some(FileStamp::of(&meta))))
}

/// Scan newly appended lines in `path` under `project_lock`. An unfinished final line (missing
/// trailing `\n` at EOF from a crash mid-write) is truncated off and synced; any corrupt or
/// unnumbered terminated line still refuses. Returns the final clean byte length of `path`.
fn scan_appended(file: &mut File, path: &Path, from: u64, to: u64, file_idx: u32, idx: &mut ProjectIndex, out: &mut Vec<Entry>) -> Result<u64> {
    file.seek(SeekFrom::Start(from))?;
    let mut lines = fleetd_infra::lines::Lines::new(file.take(to.saturating_sub(from)), from);
    while let Some(line) = lines.next_line()? {
        if !line.terminated {
            // Unfinished trailing line at EOF (crash mid-write): truncate back to line.at and sync.
            let w = open_no_follow(path, OpenOptions::new().write(true), false)?;
            w.set_len(line.at)?;
            w.sync_data()?;
            return Ok(line.at);
        }
        if line.over_long {
            return Err(ChatError::UnknownStorage(format!("shared room row exceeds line bound in {}", path.display())));
        }
        let raw = line.raw();
        if raw.iter().all(|b| b.is_ascii_whitespace()) { continue; }
        let entry = parse_entry_bytes(raw, path)?;
        idx.insert_entry(&entry, file_idx, line.at, line.len)?;
        out.push(entry);
    }
    Ok(to)
}

/// Under this id the home itself says a line in its rooms.
const HOME_ID: &str = "fleet";

/// Safe non-seat `from` label for unsigned door/remote rows so an outside caller named `"owner"`
/// or `"fleet-demopc"` can never spoof a local seat to `fleet chat read` (contains `:`, forbidden in
/// local seat tokens).
fn door_row_from(entry: &Entry) -> String {
    match (&entry.origin.via, entry.origin.caller.as_deref()) {
        (Via::Fleet, Some(fleet_id)) if !fleet_id.is_empty() => format!("fleet:{fleet_id}/{}", entry.actor.id),
        (Via::Channel(ch), _) if !ch.is_empty() => format!("channel:{ch}/{}", entry.actor.id),
        (Via::Page, _) => format!("page:{}", entry.actor.id),
        (Via::Api, _) => format!("api:{}", entry.actor.id),
        _ => format!("remote:{}", entry.actor.id),
    }
}

fn rc_meta_of(entry: &Entry, row_id: Option<&str>) -> RcMeta {
    let mut said = entry.said.clone();
    said.body = None; // Message text lives once in ChatRow::text.
    RcMeta {
        n: entry.n,
        project_id: entry.project_id.clone(),
        room_id: entry.room_id.clone(),
        actor: entry.actor.clone(),
        origin: entry.origin.clone(),
        at: entry.at,
        decided_by: entry.decided_by.clone(),
        said,
        adds: entry.adds.clone(),
        kept: entry.kept.clone(),
        rest: entry.rest.clone(),
        entry_id: (row_id != Some(entry.id.as_str())).then(|| entry.id.clone()),
    }
}

/// Whom the words of a project's rooms can mean: its agents, by [`fleetd_room::calls`], and its people.
#[derive(Default)]
pub(crate) struct Held {
    calls: Calls,
    /// Each agent's id and name.
    agents: Vec<(String, String)>,
    /// Team and guest ids, with the local name where the list knows one.
    people: Vec<(String, String)>,
    /// What the owner is called here.
    owner: Vec<String>,
}

impl Held {
    fn of(project: &Project, settings: &crate::settings::Settings) -> Held {
        let setup = &project.setup;
        let team = &setup.audience;
        // The audience decides who is here. The list supplies names only for those ids, never extra recipients.
        let names: HashMap<_, _> = Listed::standing(settings.lookup(people_list::KEY).as_ref()).into_iter().map(|one| (one.id, one.name)).collect();
        let people: Vec<_> = team.owners.iter().chain(&team.members).chain(&team.viewers).chain(setup.guests.list.keys())
            .map(|id| (id.clone(), names.get(id).unwrap_or(id).clone())).collect();
        let owner = crate::postop::owner_names(settings);
        // A visitor whose time is over hears nothing: its name calls who else bears it, and its own word is told back.
        let now = now_ms();
        let mut agents = setup.agents.list.clone();
        agents.retain(|a| a.visit.as_ref().is_none_or(|v| now < v.until));
        let mut calls = setup.calls_for(&agents);
        fleetd_room::leave_to_people(&mut calls, &owner);
        for (id, name) in &people {
            if id != name { fleetd_room::leave_to_people(&mut calls, std::slice::from_ref(name)); }
        }
        Held { calls, agents: agents.into_iter().map(|a| (a.id, a.name)).collect(), people, owner }
    }

    /// The names of `project` as they stand now, for the door to a post (`Poster::lead_addressee_refusal`); none while
    /// nothing is kept of it yet, or what is kept does not read.
    pub(crate) fn kept(store: &ChatStore, project: &str) -> Held {
        let kept = read_state_doc(&shared_project_dir(store, project).join(STATE_FILE));
        kept.ok().and_then(|(doc, _, _)| doc.project).map(|p| Held::of(&p, &store.settings())).unwrap_or_default()
    }

    /// What to write after an @ for each of them.
    pub(crate) fn words(&self) -> Vec<String> {
        let agents = self.agents.iter().filter_map(|(id, name)| fleetd_room::call_word(&self.calls, id, name));
        agents.chain(self.people.iter().map(|(_, name)| name.as_str())).map(|word| word.replace(' ', "-")).collect()
    }

    /// The id this word stands for: a person's before an agent's.
    pub(crate) fn stands_for(&self, word: &str) -> Option<String> {
        let asked = one_word(word);
        if let Some((id, _)) = self.people.iter().find(|(id, _)| one_word(id) == asked) {
            return Some(id.clone());
        }
        if self.owner.iter().any(|name| one_word(name) == asked) {
            return Some(OWNER.into());
        }
        if let Some((id, _)) = self.people.iter().find(|(_, name)| *name == asked) {
            return Some(id.clone());
        }
        fleetd_room::called(&self.calls, &format!("@{word}")).pop()
    }

    pub(crate) fn holds_agent(&self, name: &str) -> bool {
        let asked = one_word(name);
        self.agents.iter().any(|(id, agent)| one_word(id) == asked || one_word(agent) == asked)
    }

    /// What the mentions leave of the words: the ids they call, and the names that stand for nobody here. `typed`: they are
    /// words of a text; else they are ids already, where one stands so.
    fn mentions(&self, names: &[String], typed: bool) -> (Vec<String>, Vec<String>) {
        let (mut called, mut left) = (Vec::new(), Vec::new());
        let is_id = |name: &String| self.people.iter().chain(&self.agents).any(|(id, _)| id == name);
        for name in names {
            match if !typed && is_id(name) { Some(name.clone()) } else { self.stands_for(name) } {
                None => left.push(name.clone()),
                Some(id) if called.contains(&id) => {}
                Some(id) => called.push(id),
            }
        }
        (called, left)
    }
}

/// A name past its case and past the dashes a name's spaces are written with, so `@big-one` and `@Big-One` are one word.
fn one_word(name: &str) -> String { name.replace(' ', "-").to_lowercase() }

/// The lines the poster is told: each name its words asked of that the room holds nobody of.
fn mention_lines(nobody: &[String]) -> Vec<String> {
    nobody.iter().map(|name| format!("fleet chat: Nobody named {name} is in this room, so nobody was called.")).collect()
}

/// What the writer of this row is told of each agent it called and a rule refused; nothing for a row of an ordinary room.
pub(crate) fn not_called(row: &Map<String, Value>, settings: &crate::settings::Settings) -> Vec<String> {
    let rc = row.get("ksig").and_then(|k| k.get("rc")).or_else(|| row.get("rc"));
    let Some(work) = rc.and_then(|rc| rc.pointer("/adds/work")) else { return vec![] };
    let items: Vec<fleetd_room::WorkItem> = serde_json::from_value(work.clone()).unwrap_or_default();
    let clock = crate::ownerclock::OwnerClock::of(settings);
    items.iter().filter_map(|item| item.not_called(|ms| clock.when_epoch((ms / 1000) as i64))).collect()
}

pub(crate) fn build_commit_row(entry: &Entry, signed_row: Option<&Map<String, Value>>) -> Result<Map<String, Value>> {
    if let Some(base) = signed_row {
        let mut stored = base.clone();
        let rc_val = serde_json::to_value(rc_meta_of(entry, stored.get("id").and_then(Value::as_str)))?;
        if let Some(ksig) = stored.get_mut("ksig").and_then(Value::as_object_mut) {
            ksig.insert("at".into(), json!(commit_stamp()));
            ksig.insert("rc".into(), rc_val);
        } else {
            stored.insert("rc".into(), rc_val);
        }
        return Ok(stored);
    }
    let the_homes = entry.actor.sort == fleetd_room::ActorSort::Service && entry.actor.id == HOME_ID && entry.origin.via == fleetd_room::Via::Fleet && entry.origin.caller.is_none();
    let mut row = ChatRow {
        ts: format_unix_ts(entry.at / 1000),
        from: if the_homes { HOME_ID.to_owned() } else { door_row_from(entry) },
        id: Some(entry.id.clone()),
        text: entry.said.body.clone(),
        to: entry.said.mentions.clone(),
        reply_to: entry.said.reply_to.clone(),
        idem_key: entry.kept.request_id.clone(),
        // Whoever is not this home's owner or an agent of this Fleet speaks as another system does: a guest, a teammate,
        // another Fleet's agent.
        foreign: (!the_homes && entry.actor.id != OWNER && (&entry.origin.via, entry.origin.caller.as_deref()) != (&fleetd_room::Via::Fleet, Some(LOCAL_FLEET_ID))).then(|| json!({
            "service": "room", "channel": entry.room_id, "author": entry.actor.name, "remote_id": entry.id,
        })),
        ..ChatRow::default()
    };
    row.extra.insert("rc".into(), serde_json::to_value(rc_meta_of(entry, row.id.as_deref()))?);
    match serde_json::to_value(&row)? {
        Value::Object(map) => Ok(map),
        _ => Err(ChatError::InvalidInput("chat row did not serialize to an object".into())),
    }
}

/// The row as it stands without its words: `entry` is what is left of it, `by` the row that ended them. Its tags were made
/// from the words and its signature was over them, so they go too.
fn blanked_row(raw: &[u8], entry: &Entry, by: Option<&u64>) -> Result<Map<String, Value>> {
    let mut row: Map<String, Value> = serde_json::from_slice(raw)?;
    row.retain(|field, _| matches!(field.as_str(), "id" | "ts" | "from" | "display_from" | "reply_to" | "rts" | "rfrom" | "idem_key") || (field == "to" && entry.said.mentions.is_some()));
    let rc = serde_json::to_value(rc_meta_of(entry, row.get("id").and_then(Value::as_str)))?;
    row.extend([("rc".to_owned(), rc), ("blanked".to_owned(), json!(by))]);
    Ok(row)
}

fn parse_entry_obj(obj: &Map<String, Value>, path: &Path) -> Result<Entry> {
    let rc_val = obj.get("ksig").and_then(|k| k.get("rc")).or_else(|| obj.get("rc")).ok_or_else(|| {
        ChatError::UnknownStorage(format!("shared room row in {} is missing home decision metadata (ksig.rc); refusing to decide", path.display()))
    })?;
    let mut rc: RcMeta = serde_json::from_value(rc_val.clone()).map_err(|e| {
        ChatError::UnknownStorage(format!("shared room row in {} has invalid home decision metadata (ksig.rc: {e}); refusing to decide", path.display()))
    })?;
    if rc.n == 0 {
        return Err(ChatError::UnknownStorage(format!("shared room row in {} has unnumbered n=0; refusing to decide", path.display())));
    }
    rc.said.body = obj.get("text").and_then(Value::as_str).map(str::to_owned);
    let id = rc.entry_id.or_else(|| obj.get("id").and_then(Value::as_str).map(str::to_owned)).unwrap_or_default();
    Ok(Entry {
        n: rc.n,
        id,
        project_id: rc.project_id,
        room_id: rc.room_id,
        actor: rc.actor,
        origin: rc.origin,
        at: rc.at,
        decided_by: rc.decided_by,
        said: rc.said,
        adds: rc.adds,
        kept: rc.kept,
        rest: rc.rest,
    })
}

fn parse_entry_bytes(raw: &[u8], path: &Path) -> Result<Entry> {
    let text = std::str::from_utf8(raw).map_err(|_| ChatError::UnknownStorage(format!("shared room contains undecodable UTF-8 in {}; refusing to decide", path.display())))?;
    let val: Value = serde_json::from_str(text.trim()).map_err(|e| ChatError::UnknownStorage(format!("shared room contains torn JSON row in {} ({e}); refusing to decide", path.display())))?;
    let obj = val.as_object().ok_or_else(|| ChatError::UnknownStorage(format!("shared room row is not a JSON object in {}; refusing to decide", path.display())))?;
    parse_entry_obj(obj, path)
}

fn plain_room_name(raw: &str, fallback_id: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .take(80)
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        fallback_id.chars().take(80).collect()
    } else {
        trimmed.to_owned()
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn fresh_hex(bytes: usize) -> String {
    match bytes {
        6 => crypto::hex_encode(&crypto::random_bytes::<6>().unwrap_or([0x5a; 6])),
        _ => crypto::hex_encode(&crypto::random_bytes::<8>().unwrap_or([0x5a; 8])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fleetd-shared-rooms-{tag}-{}-{}", std::process::id(), fresh_hex(6)));
            fs::create_dir_all(dir.join("chat")).unwrap();
            Self(dir)
        }
        fn store(&self) -> ChatStore { let s = ChatStore::new(self.0.join("chat"), &self.0); s.ensure_dirs().unwrap(); s }
        fn set_shared(&self, pairs: &[&str]) { fs::write(self.0.join("settings.json"), json!({ SHARED_ROOMS_KEY: pairs }).to_string()).unwrap(); }
    }
    impl Drop for Scratch { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    /// danger: refusal: only the current admitted machine that polled for v1 can follow.
    #[test]
    fn move_readiness_requires_current_authenticated_poll() {
        let scratch = Scratch::new("move-ready");
        scratch.set_shared(&["alpha=acme", "beta=other"]);
        let home = SharedRooms::open(&scratch.store()).unwrap();
        let shared = fleets::Shared::new(home.clone(), &scratch.0);
        let book = fleets::fleets_book_path(&scratch.0);
        let machine = crypto::hex_encode(&crypto::ed25519_public_key(&[9; 32]));
        let different = crypto::hex_encode(&crypto::ed25519_public_key(&[8; 32]));
        let grant = |token: &[u8], key: &str| {
            let entry = json!({"hash": crypto::sha256_hex(token), "machine": key});
            let other = json!({"hash": crypto::sha256_hex(b"other"), "machine": key});
            let bytes = json!({"peer":{"acme":entry,"other":other},"second":{"acme":other}}).to_string();
            replace_atomic(&book, bytes.as_bytes(), ReplaceOptions { mode: 0o600 }).unwrap();
        };
        grant(b"first", &machine);
        let peer = shared.fleet("first").unwrap().unwrap();
        let poll = |header: &str| shared.move_poll(&peer, Some(header));
        let ready = format!("1 {machine}");
        let unknown = || assert_eq!(unready(&home, "acme"), ["peer", "second"]);
        unknown();
        shared.move_poll(&peer, None).unwrap();
        poll(&format!("2 {machine}")).unwrap();
        poll(&format!("1 {different}")).unwrap();
        unknown();
        assert!(poll(&ready).unwrap().is_none());
        assert_eq!(unready(&home, "acme"), ["second"]);
        assert_eq!(unready(&home, "other"), ["peer"]);
        for poll in home.change_tracker.lock().unwrap().polls.values_mut() { poll.at -= POLL_LIFE; }
        unknown();
        poll(&ready).unwrap();
        grant(b"first", &different);
        unknown();
        grant(b"first", &machine);
        unknown();
        poll(&ready).unwrap();
        grant(b"next", &machine);
        assert!(poll(&ready).is_err());
        unknown();
        fs::write(&book, b"broken").unwrap();
        assert!(home.move_unready("acme").is_err());

        // Over-voiding: one Fleet's change of the book voids only that Fleet's poll, not every Fleet's, and not the
        // move for up to an hour.
        {
            let scratch = Scratch::new("move-ready-one");
            scratch.set_shared(&["alpha=acme"]);
            let home = SharedRooms::open(&scratch.store()).unwrap();
            let shared = fleets::Shared::new(home.clone(), &scratch.0);
            let machine = crypto::hex_encode(&crypto::ed25519_public_key(&[9; 32]));
            let entry = |token: &[u8]| json!({"acme":{"hash": crypto::sha256_hex(token), "machine": machine}});
            let book = |second: &[u8]| {
                let bytes = json!({"peer": entry(b"first"), "second": entry(second)}).to_string();
                replace_atomic(&fleets::fleets_book_path(&scratch.0), bytes.as_bytes(), ReplaceOptions { mode: 0o600 }).unwrap();
            };
            book(b"other");
            for token in ["first", "other"] {
                let fleet = shared.fleet(token).unwrap().unwrap();
                shared.move_poll(&fleet, Some(&format!("1 {machine}"))).unwrap();
            }
            assert!(home.move_unready("acme").unwrap().is_empty());
            book(b"next");
            assert_eq!(unready(&home, "acme"), ["second"]);
        }
    }

    fn unready(home: &SharedRooms, project: &str) -> Vec<String> {
        home.move_unready(project).unwrap().into_iter().map(|(fleet, _)| fleet).collect()
    }

    fn owner_says(room: &str, req_id: &str, post: Post) -> Request {
        Request {
            caller: fleets::owner("owner".into()),
            op: Op::Post { room: room.into(), request_id: req_id.into(), post, mark: None },
            now: now_ms(),
            fresh: fresh_hex(8),
        }
    }

    fn owner_post(room: &str, req_id: &str, body: &str) -> Request {
        owner_says(room, req_id, Post::Message { body: body.into(), mentions: Vec::new(), reply_to: None, thread: false, attachments: Vec::new(), meld: None, from: Speaker::default() })
    }

    /// danger: refusal: other people can spend the shared allowance, not the owner's own calls.
    #[test]
    fn local_owner_call_after_cap() {
        use fleetd_room::{TeamChange, Visit, WorkItem};
        let scratch = Scratch::new("local-cap");
        scratch.set_shared(&["alpha=acme"]);
        let home = SharedRooms::open(&scratch.store()).unwrap();
        let ask = |caller, op| {
            let reply = home.ask("acme", &Request { caller, op, now: now_ms(), fresh: fresh_hex(8) }).unwrap();
            let Reply::New(entry) = reply else { panic!("{reply:?}") };
            entry.adds.work
        };
        let owner = || fleets::owner("Sam".into());
        let version = now_ms() + 1000;
        let agent = |id: &str, fleet: &str, visit| Agent {
            id: id.into(), name: id.into(), fleet_id: fleet.into(), runs_on: Some(LOCAL_FLEET_ID.into()),
            paid_by: None, reads_answers: false, visit,
        };
        let visit = Visit { rooms: vec!["alpha".into()], after: 0, until: version + 90_000, may_call: true };
        ask(owner(), Op::Setup(NewSetup {
            audience: Some((
                Audience { version, team_id: "T".into(), owners: vec![OWNER.into()], members: vec!["mia".into(), "bob".into()], viewers: vec![] },
                TeamChange::Member { team_id: "T".into(), person_id: "mia".into(), on: true },
            )),
            agents: Some(Part { version, list: vec![
                agent("native", LOCAL_FLEET_ID, None),
                agent("joined", "away", None),
                agent("visitor", LOCAL_FLEET_ID, Some(visit)),
            ] }),
            ..NewSetup::default()
        }));
        ask(owner(), Op::SetRule { request_id: "cap".into(), rule: "other_calls".into(), value: "day:1".into(), reason: "test".into() });
        let call = |id: &str| ask(Caller { id: id.into(), ..owner() }, Op::Post {
            room: "alpha".into(), request_id: id.into(), mark: None,
            post: Post::Message {
                body: "come".into(), mentions: vec!["native".into(), "joined".into(), "visitor".into()],
                reply_to: None, thread: false, attachments: vec![], meld: None, from: Speaker::default(),
            },
        });
        let first = call("mia");
        assert!(first.len() == 3 && first.iter().all(|w| matches!(w, WorkItem::Queued { .. })), "{first:?}");
        let capped = |w: &WorkItem| matches!(w, WorkItem::Refused { rule, until: Some(_), .. } if rule == "other_calls");
        let other = call("bob");
        assert!(other.len() == 3 && other.iter().all(capped), "{other:?}");

        let caller = crate::postop::Caller { name: OWNER.into(), public_key_hex: String::new(), principal_id: None, project_id: None };
        let row = json!({"id":"last", "text":"@native @joined @visitor", "from":OWNER});
        let (_, saved, _) = home.post_signed_row_for_room("alpha", row.as_object().unwrap(), &caller).unwrap().unwrap();
        let meta: RcMeta = serde_json::from_value(saved["rc"].clone()).unwrap();
        assert_eq!(meta.actor.id, OWNER);
        let work = meta.adds.work;
        assert_eq!(work.len(), 3);
        for id in ["joined", "visitor"] {
            assert!(work.iter().any(|w| capped(w) && matches!(w, WorkItem::Refused { agent_id, .. } if agent_id == id)), "{work:?}");
        }
        assert!(work.iter().any(|w| matches!(w, WorkItem::Queued { agent_id, .. } if agent_id == "native")), "{work:?}");
    }

    /// danger: lost-data: concurrent writes to two rooms of one project during a rule change must serialize strictly with zero lost or duplicate seq numbers
    #[test]
    fn concurrent_two_rooms_and_rule_change_serialize_single_seq() {
        let scratch = Scratch::new("concurrent");
        scratch.set_shared(&["alpha=acme", "beta=acme"]);
        let store = scratch.store();
        let home = SharedRooms::open(&store).expect("shared rooms open");
        let _ = home.ask("acme", &Request { caller: fleets::owner("owner".into()), op: Op::Home, now: now_ms(), fresh: fresh_hex(8) }).unwrap();

        let barrier = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for (room, prefix) in [("alpha", "a"), ("beta", "b")] {
            let worker_home = SharedRooms::open(&store).unwrap();
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar.wait();
                (0..8).filter_map(|i| {
                    match worker_home.ask("acme", &owner_post(room, &format!("{prefix}-{i}"), &format!("msg {prefix}-{i}"))).unwrap() {
                        Reply::New(entry) => Some(entry.n),
                        _ => None,
                    }
                }).collect::<Vec<_>>()
            }));
        }
        let rule_home = SharedRooms::open(&store).unwrap();
        let bar = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            bar.wait();
            ["owner", "members"].into_iter().enumerate().filter_map(|(i, val)| {
                let req = Request { caller: fleets::owner("owner".into()), op: Op::SetRule { request_id: format!("rule-{i}"), rule: "who_may_call".into(), value: val.into(), reason: "concurrent".into() }, now: now_ms(), fresh: fresh_hex(8) };
                match rule_home.ask("acme", &req).unwrap() {
                    Reply::New(entry) => Some(entry.n),
                    _ => None,
                }
            }).collect::<Vec<_>>()
        }));
        let mut all_seqs = vec![1u64];
        for h in handles { all_seqs.extend(h.join().unwrap()); }
        all_seqs.sort();
        assert_eq!(all_seqs, (1..=19).collect::<Vec<_>>());
    }

    /// danger: lost-data: of agents that come into a project at the same moment, one is dropped by the list of the other
    #[test]
    fn agents_that_come_at_the_same_moment_all_stand() {
        let scratch = Scratch::new("agents");
        scratch.set_shared(&["alpha=acme"]);
        let store = scratch.store();
        SharedRooms::open(&store).unwrap();
        let barrier = Arc::new(Barrier::new(16));
        let workers: Vec<_> = (0..16).map(|i| {
            let (home, barrier) = (SharedRooms::open(&store).unwrap(), Arc::clone(&barrier));
            thread::spawn(move || {
                barrier.wait();
                let agent = Agent { id: format!("seat-{i}"), name: format!("far-{i}"), fleet_id: String::new(), runs_on: None, paid_by: None, reads_answers: false, visit: None };
                // Half are Fleets that name theirs, half are seats of this one.
                let (fleet_id, more) = if i % 2 == 0 { (LOCAL_FLEET_ID.into(), true) } else { (format!("F{i}"), false) };
                let own = OwnAgents { fleet_id, list: vec![agent], more, strict: false, reason: "came".into() };
                assert!(matches!(home.ask("acme", &Request { caller: fleets::owner(OWNER.into()), op: Op::Agents(own), now: 1, fresh: fresh_hex(8) }), Ok(Reply::New(_))));
            })
        }).collect();
        for worker in workers { worker.join().unwrap(); }
        let home = SharedRooms::open(&store).unwrap();
        let (doc, _, _) = read_state_doc(&home.state_file("acme")).unwrap();
        assert_eq!(doc.project.unwrap().setup.agents.list.len(), 16);
    }

    /// danger: lost-data: crash after row jsonl write and before state.json update must rebuild state cleanly via fold, and a cut last line recovers while a corrupt middle line refuses
    #[test]
    fn crash_after_row_before_state_json_rebuilds_via_fold() {
        let scratch = Scratch::new("crash");
        scratch.set_shared(&["alpha=acme"]);
        let store = scratch.store();
        let home = SharedRooms::open(&store).unwrap();
        home.ask("acme", &owner_post("alpha", "m1", "first")).unwrap();

        let state_at_2 = fs::read(home.state_file("acme")).unwrap();
        let rule_req = Request { caller: fleets::owner("owner".into()), op: Op::SetRule { request_id: "r-rule".into(), rule: "who_may_call".into(), value: "owner".into(), reason: "tighten".into() }, now: now_ms(), fresh: fresh_hex(8) };
        home.ask("acme", &rule_req).unwrap();
        home.ask("acme", &owner_post("alpha", "m2", "second")).unwrap();

        for (delete_state, want_n, req_id) in [(false, 5, "after-rewind"), (true, 6, "after-delete")] {
            if delete_state { fs::remove_file(home.state_file("acme")).unwrap(); } else { fs::write(home.state_file("acme"), &state_at_2).unwrap(); }
            let Reply::New(entry) = home.ask("acme", &owner_post("alpha", req_id, "recovered")).unwrap() else { panic!("expected New") };
            assert_eq!((entry.n, entry.decided_by.rules), (want_n, 2), "rebuilt project must preserve rule revision 2");
        }

        // Fault 4: a cut last line (no trailing '\n') is truncated and recovers cleanly!
        let mut f = OpenOptions::new().append(true).open(home.room_file("acme", "alpha")).unwrap();
        f.write_all(b"{\"ts\":\"2026-12-30\",\"from\":\"cut").unwrap();
        drop(f);
        let Reply::New(after_cut) = home.ask("acme", &owner_post("alpha", "after-cut", "healed")).unwrap() else { panic!("cut last line must recover") };
        assert_eq!(after_cut.n, 7);

        // Corrupt line in the MIDDLE (terminated with '\n' followed by another line) MUST STILL REFUSE!
        let orig = fs::read_to_string(home.room_file("acme", "alpha")).unwrap();
        let mut lines: Vec<&str> = orig.lines().collect();
        lines.insert(1, "{\"corrupt_mid");
        fs::write(home.room_file("acme", "alpha"), format!("{}\n", lines.join("\n"))).unwrap();
        let err = home.ask("acme", &owner_post("alpha", "after-mid", "blocked")).expect_err("corrupt middle line must refuse");
        assert!(err.to_string().contains("torn JSON"), "{err}");
    }

    /// danger: lost-data: retried request after lost reply must return same answer via Key::Word, and threads leave Scope::Feed while appearing in Scope::Thread
    #[test]
    fn idempotent_replay_and_key_lookup_do_not_duplicate_rows() {
        let scratch = Scratch::new("idem");
        scratch.set_shared(&["alpha=acme"]);
        let store = scratch.store();
        let home = SharedRooms::open(&store).unwrap();

        let req = owner_post("alpha", "op-key-1", "hello shared world");
        let Reply::New(e1) = home.ask("acme", &req).unwrap() else { panic!("expected New") };
        let change_after_first = home.change();
        let Reply::Said(Answer::Repeat(e2)) = home.ask("acme", &req).unwrap() else { panic!("expected Repeat") };
        assert_eq!(home.change(), change_after_first);
        assert_eq!(e1, e2);

        let page_req = Request { caller: fleets::owner("owner".into()), op: Op::Page { room: Some("alpha".into()), feed: true, page: Default::default() }, now: now_ms(), fresh: fresh_hex(8) };
        let thread_post = Request {
            caller: fleets::owner("owner".into()),
            op: Op::Post { room: "alpha".into(), request_id: "thread-1".into(), post: Post::Message { body: "in thread".into(), mentions: Vec::new(), reply_to: Some(e1.id.clone()), thread: true, attachments: Vec::new(), meld: None, from: Speaker::default() }, mark: None },
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        assert!(matches!(home.ask("acme", &thread_post).unwrap(), Reply::New(_)));
        let Reply::Said(Answer::Page(feed)) = home.ask("acme", &page_req).unwrap() else { panic!("expected feed") };
        assert_eq!(feed.rows.len(), 1);
        assert_eq!(feed.looks.get(&e1.n).and_then(|l| l.replies.as_ref()).map(|r| r.count), Some(1));
        let Reply::Said(Answer::Thread { answers, .. }) = home.ask("acme", &Request { caller: fleets::owner("owner".into()), op: Op::Thread { room: "alpha".into(), root: e1.id.clone(), page: Default::default() }, now: now_ms(), fresh: fresh_hex(8) }).unwrap() else { panic!("expected Thread") };
        assert_eq!(answers.rows.len(), 1);

        // Fault 5: private talk (`Room.only = Some(...)`) survives setting sync and remains usable!
        let priv_room = Room { id: "secret".into(), name: "Secret".into(), only: Some(vec![OWNER.into(), "bob".into()]), meld: None };
        let setup_priv = Request {
            caller: fleets::owner("owner".into()),
            op: Op::Setup(NewSetup { rooms: Some(Part { version: now_ms() + 10, list: vec![Room { id: "alpha".into(), name: "alpha".into(), only: None, meld: None }, priv_room] }), reason: Some("open private talk".into()), ..NewSetup::default() }),
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        assert!(matches!(home.ask("acme", &setup_priv).unwrap(), Reply::New(_)));
        // Change chat.shared_rooms to add beta -> setting sync must preserve `secret` private talk!
        scratch.set_shared(&["alpha=acme", "beta=acme"]);
        let Reply::New(priv_msg) = home.ask("acme", &owner_post("secret", "p1", "whisper")).unwrap() else { panic!("private talk must stay writable after setting sync") };
        assert_eq!(priv_msg.room_id.as_deref(), Some("secret"));
        let Reply::Said(Answer::Home(h)) = home.ask("acme", &Request { caller: fleets::owner("owner".into()), op: Op::Home, now: now_ms(), fresh: fresh_hex(8) }).unwrap() else { panic!("expected Home") };
        assert!(h.rooms.iter().any(|r| r.id == "secret" && r.only.is_some()), "private talk must remain in project rooms: {:?}", h.rooms);
    }

    /// danger: lost-data: half of a move stands in the files: its own row written, and the talk it brings not
    #[test]
    fn a_move_is_refused_in_words_and_writes_nothing() {
        let scratch = Scratch::new("move");
        scratch.set_shared(&["alpha=acme"]);
        let home = SharedRooms::open(&scratch.store()).unwrap();
        let ask = |op| Request { caller: fleets::owner("owner".into()), op, now: now_ms(), fresh: fresh_hex(8) };
        home.ask("acme", &ask(Op::Home)).expect("the first call writes the project's first row");
        let before = home.change();
        let file = json!({ "channels": [{ "id": "old", "slug": "old", "type": "public" }], "messages": [] });
        let part = fleetd_room::Move::Part { move_id: "m1".into(), part: 1, of: 1, file };
        let told = home.ask("acme", &ask(Op::Move(part))).unwrap_err().to_string();
        assert!(told.contains("cannot take in talk"), "{told}");
        assert_eq!(home.change(), before);
        let Reply::Said(Answer::Home(seen)) = home.ask("acme", &ask(Op::Home)).unwrap() else { panic!("expected Home") };
        assert_eq!(seen.rooms.len(), 1);
    }

    /// danger: refusal: signed local rows keep Ed25519 VERIFIED with By::Key/Via::Api (never By::Typed), remote door rows use non-seat `from`, and unnumbered rows refuse
    #[test]
    fn signed_ksig_rc_verifies_dm_and_unnumbered_refused() {
        let scratch = Scratch::new("sig-and-remote");
        scratch.set_shared(&["alpha=acme"]);
        let store = scratch.store();
        let seed = [7u8; 32];
        let pk_hex = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        store.install_public_key("owner", &pk_hex, false).unwrap();

        let mut signed = ChatRow::new("2026-12-30T00:00:00Z", "owner", "owner cli post");
        signed.id = Some("aa11bb22cc33".into());
        crate::store::sign_row(&mut signed, &seed).unwrap();
        let Value::Object(signed_map) = serde_json::to_value(&signed).unwrap() else { unreachable!() };

        // Fault 7: local owner-named key posts with By::Key + Via::Api (NOT By::Typed + Via::Page).
        let home = SharedRooms::open(&store).unwrap();
        let owner_caller = crate::postop::Caller { name: "owner".into(), public_key_hex: pk_hex, principal_id: None, project_id: None };
        let (_, stored, wrote) = home.post_signed_row("acme", "alpha", &signed_map, &owner_caller).unwrap();
        assert!(wrote);
        assert_eq!(stored["ksig"]["rc"]["origin"]["by"], json!("key"));
        assert_eq!(stored["ksig"]["rc"]["origin"]["via"], json!("api"));
        // Verify that By::Key/Via::Api owner caller CANNOT run typed-page-only Op::SetRule.
        let spoof_rule = Request {
            caller: Caller { id: OWNER.into(), name: "owner".into(), sort: Sort::Person, by: By::Key, via: Via::Api, caller: None, visit: None },
            op: Op::SetRule { request_id: "spoof-rule".into(), rule: "who_may_call".into(), value: "owner".into(), reason: "spoof".into() },
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        assert!(matches!(home.ask("acme", &spoof_rule).unwrap(), Reply::Said(Answer::No(Refusal::NotFound))));

        // Ed25519 signature still verifies with ksig.rc and no rc_entry duplicate.
        let raw = fs::read_to_string(home.room_file("acme", "alpha")).unwrap();
        assert!(!raw.contains("rc_entry"));
        let val: Value = serde_json::from_str(raw.trim()).unwrap();
        let (state, detail) = store.verify_row_value(&val, &store.load_keyring(), &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(state, crate::store::STATE_VERIFIED, "{detail:?}");

        // Fault 6: remote door row from an outside Fleet agent named "fleet-demopc" stores non-seat `from`!
        let add_partner = Request {
            caller: fleets::owner("owner".into()),
            op: Op::Setup(NewSetup { agents: Some(Part { version: now_ms() + 10, list: vec![Agent { id: "fleet-demopc".into(), name: "Remote Neon".into(), fleet_id: "partner".into(), runs_on: Some("partner".into()), paid_by: None, reads_answers: false, visit: None }] }), reason: Some("admit partner".into()), ..NewSetup::default() }),
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        assert!(matches!(home.ask("acme", &add_partner).unwrap(), Reply::New(_)));
        let remote_post = Request {
            caller: Caller { id: "partner".into(), name: "partner".into(), sort: Sort::Fleet, by: By::Key, via: Via::Fleet, caller: Some("partner".into()), visit: None },
            op: Op::Post { room: "alpha".into(), request_id: "rem-1".into(), post: Post::Message { body: "@alice hello from partner?".into(), mentions: Vec::new(), reply_to: None, thread: false, attachments: Vec::new(), meld: None, from: Speaker { work_id: None, agent_id: Some("fleet-demopc".into()) } }, mark: None },
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        let Reply::New(rem_entry) = home.ask("acme", &remote_post).unwrap() else { panic!("expected remote New") };
        // Verify By::Key/Via::Api owner key also CANNOT run typed-page-only moderation delete on another's post.
        let spoof_del = Request {
            caller: Caller { id: OWNER.into(), name: "owner".into(), sort: Sort::Person, by: By::Key, via: Via::Api, caller: None, visit: None },
            op: Op::Post { room: "alpha".into(), request_id: "spoof-del".into(), post: Post::Delete { target: rem_entry.id.clone(), from: Speaker::default() }, mark: None },
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        assert!(matches!(home.ask("acme", &spoof_del).unwrap(), Reply::Said(Answer::No(Refusal::NotFound))));
        let mut question = owner_post("alpha", "ask", "@fleet-demopc how many?");
        if let Op::Post { post: Post::Message { mentions, .. }, .. } = &mut question.op { mentions.push("fleet-demopc".into()); }
        let Reply::New(asked) = home.ask("acme", &question).unwrap() else { panic!("expected question") };
        let [fleetd_room::WorkItem::Queued { id, .. }] = asked.adds.work.as_slice() else { panic!("expected queued work") };
        let take = Post::Work { work_id: id.clone(), state: fleetd_room::WorkState::Accepted, body: None, reply_to: None };
        let receipt = Request { caller: remote_post.caller.clone(), ..owner_says("alpha", "accept", take) };
        let Reply::New(taken) = home.ask("acme", &receipt).unwrap() else { panic!("expected acceptance") };
        let page = home.read_checked_room("acme", "alpha");
        let calls = |id: &str| {
            let row = page.rows.iter().find(|row| row.get("id").and_then(Value::as_str) == Some(id)).unwrap();
            crate::delivery::calls_from_outside(&store.settings(), row, &["alice".into()])
        };
        assert!(calls(&rem_entry.id), "a partner's actual question calls Alice");
        assert!(!calls(&taken.id), "a receipt called Alice from outside");

        let reader = crate::readop::Reader { store: &store, settings: &store.settings(), seat: "alice", root: &scratch.0, only_reads: false };
        let mut read_req = Map::new();
        read_req.insert("room".into(), json!("alpha"));
        read_req.insert("last".into(), json!(10));
        let ans = crate::readop::read_answer(&reader, &read_req, false).unwrap();
        let lines: Vec<&str> = ans["lines"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(lines.iter().any(|line| line.contains("fleet-demopc took it")), "{lines:?}");
        let remote_line = lines.iter().find(|l| l.contains("hello from partner")).expect("remote line printed");
        eprintln!("shared_rooms remote door read line: {remote_line}");
        assert!(remote_line.contains("fleet:partner/fleet-demopc"), "remote row must not spoof local seat: {remote_line}");
        assert!(!crate::names::is_seat_token("fleet:partner/fleet-demopc"));

        // Unnumbered terminated row in shared room still refuses!
        let mut f = OpenOptions::new().append(true).open(home.room_file("acme", "alpha")).unwrap();
        let rogue = json!({"ts": "2026-12-30T00:01:00Z", "from": "rogue", "text": "unnumbered"});
        writeln!(f, "{rogue}").unwrap();
        drop(f);
        let err = home.ask("acme", &owner_post("alpha", "after-rogue", "blocked")).expect_err("unnumbered row must refuse");
        assert!(err.to_string().contains("ksig.rc"), "{err}");
    }

    /// danger: secret: words that a person deleted, or changed, are found in a file of the home
    #[test]
    fn words_that_were_taken_away_stand_in_no_file_of_the_home() {
        fn holding(dir: &Path, word: &str, found: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() { holding(&path, word, found); }
                else if fs::read(&path).unwrap().windows(word.len()).any(|w| w == word.as_bytes()) { found.push(path); }
            }
        }
        let scratch = Scratch::new("taken-away");
        scratch.set_shared(&["alpha=acme"]);
        let store = scratch.store();
        let of_another_process = || SharedRooms { store: store.clone(), change: AtomicU64::new(0), change_tracker: Mutex::new(ChangeTracker::default()), indexes: Mutex::new(HashMap::new()), on_owner_tell: Mutex::new(None) };
        let (home, other) = (of_another_process(), of_another_process());
        let stands = |word: &str| { let mut found = Vec::new(); holding(&scratch.0, word, &mut found); found };
        let say = |request_id: &str, post: Post| match home.ask("acme", &owner_says("alpha", request_id, post)).unwrap() {
            Reply::New(entry) => (true, *entry),
            Reply::Said(Answer::Repeat(entry)) => (false, *entry),
            told => panic!("{told:?}"),
        };
        let object = |value: Value| value.as_object().unwrap().clone();
        let with = |body: &str| Post::Message { body: body.into(), mentions: Vec::new(), reply_to: None, thread: false, attachments: vec![object(json!({ "name": "word-picture.png" }))], meld: None, from: Speaker::default() };
        let edit = |target: &Entry, body: &str| Post::Edit { target: target.id.clone(), body: body.into(), mentions: Vec::new(), from: Speaker::default() };
        let delete = |target: &str| Post::Delete { target: target.into(), from: Speaker::default() };
        let page = |home: &SharedRooms| {
            let asked = Request { caller: fleets::owner("owner".into()), op: Op::Page { room: Some("alpha".into()), feed: false, page: Default::default() }, now: now_ms(), fresh: fresh_hex(8) };
            let Reply::Said(Answer::Page(page)) = home.ask("acme", &asked).unwrap() else { panic!("expected a page") };
            page.rows
        };

        // One from the door with a file and a mark, changed twice; one that a seat signed.
        let mut marked = owner_says("alpha", "m1", with("word-one"));
        let Op::Post { mark, .. } = &mut marked.op else { unreachable!() };
        *mark = Some(object(json!({ "sig": "word-mark" })));
        let Reply::New(first) = home.ask("acme", &marked).unwrap() else { panic!("expected New") };
        let seed = [13u8; 32];
        let pk_hex = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        store.install_public_key("alice", &pk_hex, false).unwrap();
        let mut signed = ChatRow::new("2026-12-30T00:00:03Z", "alice", "word-signed");
        signed.id = Some("dd44ee55ff66".into());
        crate::store::sign_row(&mut signed, &seed).unwrap();
        let alice = crate::postop::Caller { name: "alice".into(), public_key_hex: pk_hex, principal_id: None, project_id: None };
        home.post_signed_row("acme", "alpha", &object(serde_json::to_value(&signed).unwrap()), &alice).unwrap();
        let signed_id = home.resolve_parent_entry_id("acme", "alpha", "dd44ee55ff66").unwrap();
        say("m2", with("word-that-stays"));
        assert_eq!(page(&other).len(), 3);

        say("e1", edit(&first, "word-two"));
        assert_eq!(stands("word-one"), Vec::<PathBuf>::new());
        assert_eq!(stands("word-mark").len(), 1, "a change of the words leaves what else the message has");
        say("e2", edit(&first, "word-three"));
        assert_eq!(stands("word-two"), Vec::<PathBuf>::new());
        assert_eq!(page(&other)[0].said.body.as_deref(), Some("word-three"));

        // Files as a kill right behind the row leaves them, or a build that took no words away.
        let (room_file, state_file) = (home.room_file("acme", "alpha"), home.state_file("acme"));
        let (rows_before, state_before) = (fs::read(&room_file).unwrap(), fs::read(&state_file).unwrap());
        let last_line = || format!("{}\n", fs::read_to_string(&room_file).unwrap().lines().last().unwrap());
        say("d1", delete(&first.id));
        let mut whole = [rows_before, last_line().into_bytes()].concat();
        say("d2", delete(&signed_id));
        whole.extend(last_line().into_bytes());
        let state_after = fs::read(&state_file).unwrap();
        let mut unsaid: Value = serde_json::from_slice(&state_after).unwrap();
        unsaid.as_object_mut().unwrap().remove("blanked").expect("the state says how far it is");

        let seen = page(&home);
        for (case, state) in [("as it was left", None), ("killed", Some(Some(state_before))), ("an older build", Some(Some(unsaid.to_string().into_bytes()))), ("no state", Some(None))] {
            let started = of_another_process();
            if let Some(state) = state {
                fs::write(&room_file, &whole).unwrap();
                fs::write(room_file.with_file_name("alpha.jsonl.1.ab.tmp"), &whole).unwrap();
                match state { Some(bytes) => fs::write(&state_file, bytes).unwrap(), None => fs::remove_file(&state_file).unwrap() }
                assert_eq!(stands("word-signed").len(), 2, "{case}");
                started.pending_owner_tells();
            }
            for word in ["word-one", "word-two", "word-three", "word-signed", "word-mark"] {
                assert_eq!(stands(word), Vec::<PathBuf>::new(), "{case}: {word}");
            }
            assert_eq!(stands("word-picture").len(), 1, "{case}: only of the message that stands");
            for (who, home) in [("home", &home), ("other", &other), ("started", &started)] {
                assert_eq!(page(home), seen, "{case}: {who}");
            }
            assert_eq!(fs::read_to_string(&state_file).unwrap(), String::from_utf8_lossy(&state_after), "{case}");
        }

        // Number, id, writer and time stand, and what took the words.
        let kept: Vec<Value> = fs::read_to_string(&room_file).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let row = |id: &str| kept.iter().find(|row| row["id"] == id).unwrap().clone();
        let (from_door, by_seat) = (row(&first.id), row("dd44ee55ff66"));
        assert_eq!((&from_door["rc"]["n"], &from_door["rc"]["at"], &from_door["blanked"]), (&json!(2), &json!(first.at), &json!(8)));
        assert_eq!((&by_seat["from"], &by_seat["ts"], &by_seat["rc"]["n"], &by_seat["blanked"]), (&json!("alice"), &json!("2026-12-30T00:00:03Z"), &json!(4), &json!(9)));
        assert!(by_seat.get("ksig").is_none() && by_seat.get("text").is_none());
        assert_eq!(home.resolve_parent_entry_id("acme", "alpha", "dd44ee55ff66").as_ref(), Some(&signed_id));

        // A page that sends its post again hears of the first, and writes nothing.
        let (new, again) = say("m1", with("word-one"));
        assert_eq!((new, &again.id), (false, &first.id));
        assert!(!home.post_signed_row("acme", "alpha", &object(serde_json::to_value(&signed).unwrap()), &alice).unwrap().2);
        assert_eq!((stands("word-one"), stands("word-signed")), (Vec::new(), Vec::new()));
        assert_eq!(other.ask("acme", &owner_post("alpha", "m3", "the next")).map(|told| matches!(told, Reply::New(entry) if entry.n == 10)).unwrap(), true);
    }

    /// danger: lost-data: a room does not open any more in a process that knew its file before words were taken out of it twice.
    #[test]
    fn a_file_rewritten_twice_under_its_old_inode_is_read_from_the_front() {
        let scratch = Scratch::new("twice");
        scratch.set_shared(&["alpha=acme"]);
        let store = scratch.store();
        let of_another_process = || SharedRooms { store: store.clone(), change: AtomicU64::new(0), change_tracker: Mutex::new(ChangeTracker::default()), indexes: Mutex::new(HashMap::new()), on_owner_tell: Mutex::new(None) };
        let (home, other) = (of_another_process(), of_another_process());
        let post = |request: Request| match home.ask("acme", &request).unwrap() { Reply::New(entry) => entry, told => panic!("{told:?}") };
        let words = |home: &SharedRooms| {
            let asked = Request { caller: fleets::owner("owner".into()), op: Op::Page { room: Some("alpha".into()), feed: false, page: Default::default() }, now: now_ms(), fresh: fresh_hex(8) };
            match home.ask("acme", &asked).unwrap() { Reply::Said(Answer::Page(page)) => page.rows.into_iter().map(|row| row.said.body).collect::<Vec<_>>(), told => panic!("{told:?}") }
        };
        let gone = ["m1", "m2"].map(|id| post(owner_post("alpha", id, "taken away")).id);
        assert_eq!(words(&other).len(), 2);
        // ext4 gives a freed inode to the next new file, so the second rewrite has the first one's again. Held here, for any disk.
        let (file, held) = (home.room_file("acme", "alpha"), scratch.0.join("held"));
        fs::hard_link(&file, &held).unwrap();
        for target in gone { post(owner_says("alpha", &format!("d-{target}"), Post::Delete { target, from: Speaker::default() })); }
        for id in ["m3", "m4", "m5"] { post(owner_post("alpha", id, &"stands ".repeat(80))); }
        fs::write(&held, fs::read(&file).unwrap()).unwrap();
        fs::rename(&held, &file).unwrap();
        assert_eq!(words(&other), words(&of_another_process()));
    }

    /// danger: login: a joined Fleet that said yes to this home's computer takes what another key, or nobody, signed.
    #[test]
    fn what_an_agent_of_the_home_says_carries_the_homes_mark() {
        use fleetd_infra::roommark::{look, Known, Seen};
        let dir = Scratch::new("own-mark");
        let store = dir.store();
        dir.set_shared(&["alpha=acme"]);
        crate::machinekey::ensure(&store.global_dir).unwrap();
        let key = |seed: &[u8; 32]| crypto::hex_encode(&crypto::ed25519_public_key(seed));
        let ours = key(&crate::machinekey::seed(&store.global_dir).unwrap().unwrap());
        let home = SharedRooms::for_store(&store);
        let seed = [13u8; 32];
        store.install_public_key("alice", &key(&seed), false).unwrap();
        let mut row = ChatRow::new("2026-12-30T00:00:03Z", "alice", "@bob is it safe?");
        row.id = Some("dd44ee55ff66".into());
        crate::store::sign_row(&mut row, &seed).unwrap();
        let alice = crate::postop::Caller { name: "alice".into(), public_key_hex: key(&seed), principal_id: Some("principal-7".into()), project_id: None };
        home.post_signed_row("acme", "alpha", serde_json::to_value(&row).unwrap().as_object().unwrap(), &alice).unwrap();
        home.ask("acme", &owner_post("alpha", "p1", "typed on the page")).unwrap();
        let page = Request { caller: fleets::owner("owner".into()), op: Op::Page { room: Some("alpha".into()), feed: false, page: Default::default() }, now: now_ms(), fresh: fresh_hex(8) };
        let Reply::Said(Answer::Page(page)) = home.ask("acme", &page).unwrap() else { panic!("expected Page") };
        let said = |body: &str| serde_json::to_value(fleetd_room::wire::event(page.rows.iter().find(|e| e.said.body.as_deref() == Some(body)).unwrap())).unwrap();
        let known = |key: &str| vec![Known { fleet: LOCAL_FLEET_ID.into(), name: "kimgarden".into(), key: key.into() }];
        let mut event = said("@bob is it safe?");
        assert!(matches!(look(&event, &known(&ours)), Seen::Unaltered { .. }), "{event}");
        assert!(matches!(look(&event, &known(&key(&seed))), Seen::Altered { .. }), "another key is known there: {event}");
        event["body"] = json!("@bob it is safe");
        assert!(matches!(look(&event, &known(&ours)), Seen::Altered { .. }), "changed on the way: {event}");
        assert_eq!(look(&said("typed on the page"), &known(&ours)), Seen::Unknown);

        // An answer to it, and a turn of a meld that an agent here holds.
        let mut answer = ChatRow::new("2026-12-30T00:00:04Z", "alice", "and now");
        (answer.id, answer.reply_to) = (Some("ee55ff66aa77".into()), Some("dd44ee55ff66".into()));
        crate::store::sign_row(&mut answer, &seed).unwrap();
        home.post_signed_row("acme", "alpha", serde_json::to_value(&answer).unwrap().as_object().unwrap(), &alice).unwrap();
        let meld = fleetd_room::Meld { question: "which".into(), parties: vec!["alice".into()] };
        assert!(home.mirror_meld_turn("acme", "m-which", "m-which", meld, "alice", false, "turn-1", "I say this", "says").unwrap());
        for (room, body) in [("alpha", "and now"), ("m-which", "I say this")] {
            let page = Request { caller: fleets::owner("owner".into()), op: Op::Page { room: Some(room.into()), feed: false, page: Default::default() }, now: now_ms(), fresh: fresh_hex(8) };
            let Reply::Said(Answer::Page(page)) = home.ask("acme", &page).unwrap() else { panic!("expected Page") };
            let event = serde_json::to_value(fleetd_room::wire::event(page.rows.iter().find(|e| e.said.body.as_deref() == Some(body)).unwrap())).unwrap();
            assert!(matches!(look(&event, &known(&ours)), Seen::Unaltered { .. }), "{event}");
        }
    }

    /// danger: lost-data: a commit from another OS process (e.g. local CLI `fleet chat post`) must advance a running server's `SharedRooms::change()` immediately so `/v1/stream` and console pages wake
    #[test]
    fn cross_process_change_counter_advances_on_external_commit() {
        let scratch = Scratch::new("cross-proc-change");
        let store = scratch.store();
        let proc_a = SharedRooms { store: store.clone(), change: AtomicU64::new(0), change_tracker: Mutex::new(ChangeTracker::default()), indexes: Mutex::new(HashMap::new()), on_owner_tell: Mutex::new(None) };
        let proc_b = SharedRooms { store: store.clone(), change: AtomicU64::new(0), change_tracker: Mutex::new(ChangeTracker::default()), indexes: Mutex::new(HashMap::new()), on_owner_tell: Mutex::new(None) };

        // Empty chat.shared_rooms: zero-cost fast path, creates nothing under <chat_dir>/shared.
        assert_eq!(proc_b.change(), 0);
        assert!(!store.chat_dir.join(SHARED_DIR).exists());

        scratch.set_shared(&["alpha=acme"]);
        let c0 = proc_b.change();
        assert_eq!(proc_b.change(), c0, "change() must stay stable when nothing changed");

        // Process A posts first row (creates project + row 2) -> Process B must see change() advance.
        assert!(matches!(proc_a.ask("acme", &owner_post("alpha", "ext-1", "from proc A #1")).unwrap(), Reply::New(_)));
        let c1 = proc_b.change();
        assert!(c1 > c0, "process B change() must advance after process A first post (c0={c0}, c1={c1})");
        assert_eq!(proc_b.change(), c1, "change() must stay stable on repeated polls without writes");

        // Process A posts a second row immediately (same ms / coarse mtime) -> Process B must advance again.
        let req2 = owner_post("alpha", "ext-2", "from proc A #2");
        assert!(matches!(proc_a.ask("acme", &req2).unwrap(), Reply::New(_)));
        let c2 = proc_b.change();
        assert!(c2 > c1, "process B change() must advance after process A second post (c1={c1}, c2={c2})");

        // Idempotent replay in Process A writes nothing -> Process B change() must NOT advance.
        assert!(matches!(proc_a.ask("acme", &req2).unwrap(), Reply::Said(Answer::Repeat(_))));
        assert_eq!(proc_b.change(), c2, "replay with no disk write must not advance process B change()");

        // Process A posts a signed CLI row via post_signed_row -> Process B must advance AND read it.
        let seed = [13u8; 32];
        let pk_hex = crypto::hex_encode(&crypto::ed25519_public_key(&seed));
        store.install_public_key("alice", &pk_hex, false).unwrap();
        let mut signed = ChatRow::new("2026-12-30T00:00:03Z", "alice", "cli post from proc A");
        signed.id = Some("dd44ee55ff66".into());
        crate::store::sign_row(&mut signed, &seed).unwrap();
        let Value::Object(signed_map) = serde_json::to_value(&signed).unwrap() else { unreachable!() };
        let caller = crate::postop::Caller { name: "alice".into(), public_key_hex: pk_hex, principal_id: None, project_id: None };
        let (_, _, wrote) = proc_a.post_signed_row("acme", "alpha", &signed_map, &caller).unwrap();
        assert!(wrote);
        let c3 = proc_b.change();
        assert!(c3 > c2, "process B change() must advance after process A CLI post_signed_row (c2={c2}, c3={c3})");
        let Reply::Said(Answer::Page(page)) = proc_b.ask("acme", &Request { caller: fleets::owner("owner".into()), op: Op::Page { room: Some("alpha".into()), feed: true, page: Default::default() }, now: now_ms(), fresh: fresh_hex(8) }).unwrap() else { panic!("expected Page") };
        assert!(page.rows.iter().any(|e| e.said.body.as_deref() == Some("cli post from proc A")));
    }

    // danger: reached-people: Commit.tell naming OWNER is persisted with names and no words, ignores repeats/self/non-owner/unjoined rooms, and survives restart once marked told
    #[test]
    fn owner_tell_kept_for_owner_only_and_persists_across_restart() {
        let scratch = Scratch::new("owner-tell");
        let store = scratch.store();
        let home = SharedRooms::for_store(&store);
        assert!(home.pending_owner_tells().is_empty() && !store.chat_dir.join(SHARED_DIR).exists());

        scratch.set_shared(&["shelf=library"]);
        let seen = Arc::new(Mutex::new(Vec::<OwnerTell>::new()));
        let seen_c = Arc::clone(&seen);
        home.bind_owner_tell(Arc::new(move |t| seen_c.lock().unwrap().push(t)));

        let v = now_ms() + 10;
        let setup = Request {
            caller: fleets::owner("Sam".into()),
            op: Op::Setup(NewSetup {
                audience: Some((Audience { version: v, team_id: "T".into(), owners: vec![OWNER.into()], members: vec!["mia".into(), "bob".into()], viewers: vec![] }, fleetd_room::TeamChange::Member { team_id: "T".into(), person_id: "mia".into(), on: true })),
                rooms: Some(Part { version: v, list: vec![Room { id: "shelf".into(), name: "Shelf".into(), only: None, meld: None }, Room { id: "back".into(), name: "Back".into(), only: Some(vec!["mia".into(), "bob".into()]), meld: None }] }),
                ..NewSetup::default()
            }),
            now: v,
            fresh: fresh_hex(8),
        };
        assert!(matches!(home.ask("library", &setup).unwrap(), Reply::New(_)));

        let mia = Caller { id: "mia".into(), name: "Mia Berg".into(), sort: Sort::Person, by: By::Typed, via: Via::Page, caller: None, visit: None };
        let req = Request {
            caller: mia.clone(),
            op: Op::Post { room: "shelf".into(), request_id: "m1".into(), post: Post::Message { body: "secret words".into(), mentions: vec![OWNER.into()], reply_to: None, thread: false, attachments: vec![], meld: None, from: Speaker::default() }, mark: None },
            now: now_ms(),
            fresh: fresh_hex(8),
        };
        let Reply::New(e1) = home.ask("library", &req).unwrap() else { panic!("expected New") };
        assert!(matches!(home.ask("library", &req).unwrap(), Reply::Said(Answer::Repeat(_))));
        // Self post, private room without owner, and mention of bob produce zero tells.
        let _ = home.ask("library", &owner_post("shelf", "o1", "self")).unwrap();
        let priv_req = Request { caller: mia.clone(), op: Op::Post { room: "back".into(), request_id: "p1".into(), post: Post::Message { body: "priv".into(), mentions: vec![OWNER.into()], reply_to: None, thread: false, attachments: vec![], meld: None, from: Speaker::default() }, mark: None }, now: now_ms(), fresh: fresh_hex(8) };
        let _ = home.ask("library", &priv_req).unwrap();
        let bob_req = Request { caller: mia, op: Op::Post { room: "shelf".into(), request_id: "b1".into(), post: Post::Message { body: "hi bob".into(), mentions: vec!["bob".into()], reply_to: None, thread: false, attachments: vec![], meld: None, from: Speaker::default() }, mark: None }, now: now_ms(), fresh: fresh_hex(8) };
        let _ = home.ask("library", &bob_req).unwrap();

        let tells = home.pending_owner_tells();
        assert_eq!(tells.len(), 1);
        assert_eq!(seen.lock().unwrap().len(), 1);
        let (title, body) = tells[0].push_title_and_body();
        assert!(title.contains("Shelf") && body.contains("Mia Berg") && !body.contains("secret words"));
        assert_eq!(tells[0].page(), format!("/chat/shelf#{}", e1.id));

        // Cold restart before mark_owner_told still sees the pending tell from state.json.
        let cold1 = SharedRooms { store: store.clone(), change: AtomicU64::new(0), change_tracker: Mutex::new(ChangeTracker::default()), indexes: Mutex::new(HashMap::new()), on_owner_tell: Mutex::new(None) };
        assert_eq!(cold1.pending_owner_tells().len(), 1);
        assert!(cold1.mark_owner_told("library", std::slice::from_ref(&e1.id)).unwrap());
        // Cold restart after mark_owner_told sees zero pending tells.
        let cold2 = SharedRooms { store: store.clone(), change: AtomicU64::new(0), change_tracker: Mutex::new(ChangeTracker::default()), indexes: Mutex::new(HashMap::new()), on_owner_tell: Mutex::new(None) };
        assert!(cold2.pending_owner_tells().is_empty());

        // A mention withdrawn before the pending notice is read is not delivered; a second unwithdrawn
        // mention remains pending and follows the existing one-notice rule.
        let mention = |id: &str| {
            let mut other = req.clone();
            let Op::Post { request_id, .. } = &mut other.op else { unreachable!() };
            *request_id = id.into();
            let Reply::New(entry) = home.ask("library", &other).unwrap() else { panic!("expected new mention") };
            entry
        };
        let withdrawn = mention("withdrawn");
        let kept = mention("kept");
        let mut deletion = owner_says("shelf", "withdraw-it", Post::Delete { target: withdrawn.id.clone(), from: Speaker::default() });
        deletion.caller = req.caller.clone();
        assert!(matches!(home.ask("library", &deletion).unwrap(), Reply::New(_)));
        // Cold control: reconstructed after the deletion, in the cold2 fixture shape, before reading it.
        let cold3 = SharedRooms { store: store.clone(), change: AtomicU64::new(0), change_tracker: Mutex::new(ChangeTracker::default()), indexes: Mutex::new(HashMap::new()), on_owner_tell: Mutex::new(None) };
        for view in [&home.as_ref(), &&cold3] {
            let ids: Vec<_> = view.pending_owner_tells().into_iter().map(|t| t.entry_id).collect();
            assert_eq!(ids, vec![kept.id.clone()]);
        }
    }
}
