//! The retention table: one row per derived stream, each with a budget, a class and a finder; the resident gc loop's `retention` step.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::settings::Settings;

pub const DAY: f64 = 86400.0;
pub const CURSOR_MARK: &str = ".cursor.";
pub const BEACON_PREFIX: &str = ".beacon-";
pub const TXN_PREFIX: &str = ".cursor-txn-room.";
pub const ADOPTING_PREFIX: &str = ".cursor.adopting-";
pub const MELD_MARK: &str = ".meld.";
pub const TOPOLOGY_LOCK: &str = ".cursor-topology.lock";
pub const RENAME_JOURNAL: &str = ".seat-rename.json";
pub const RETIRED_INDEX: &str = "retired-rooms.json";
pub const SEAT_ROOM: &str = "seat:";
pub const PROXY_LEDGER: &str = "proxy-usage.jsonl";
pub const TRIM_RECEIPT: &str = ".trim.json";
pub const TRIM_GRAIN: u64 = 65536;
pub const CHAIN_SUFFIX: &str = ".chain";
pub const MOUNT_REGISTRY: &str = ".fleet-mount-trashes";

/// A finder that could not prove what it needs; its row is an ERR row and nothing in it is touched.
pub type Unprovable = String;

#[derive(Clone, Debug, Default)]
pub struct Live {
    pub full: BTreeSet<String>,
    pub sid8: BTreeSet<String>,
    pub pairs: BTreeSet<(String, String)>,
    pub anyseat: BTreeSet<String>,
}

pub type LivenessFn = dyn Fn() -> Result<Live, Unprovable> + Send + Sync;
pub type RosterFn = dyn Fn() -> (Map<String, Value>, bool) + Send + Sync;

pub struct Ctx<'a> {
    pub settings: &'a Settings,
    pub global_dir: PathBuf,
    pub chat_dir: PathBuf,
    pub fab_global: PathBuf,
    pub liveness: &'a LivenessFn,
    pub roster: &'a RosterFn,
    pub now: f64,
    pub home: PathBuf,
    listings: RefCell<HashMap<PathBuf, Vec<String>>>,
    cursors: RefCell<Option<Vec<Cursor>>>,
    live: RefCell<Option<Result<Live, String>>>,
    roster_rows: RefCell<Option<Map<String, Value>>>,
    retired: RefCell<Option<std::sync::Arc<BTreeMap<String, Value>>>>,
    gone: RefCell<HashMap<String, bool>>,
}

impl<'a> Ctx<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(settings: &'a Settings, global_dir: &Path, chat_dir: &Path, fab_global: &Path, liveness: &'a LivenessFn,
               roster: &'a RosterFn, now: f64, home: PathBuf) -> Self {
        Ctx { settings, global_dir: global_dir.to_path_buf(), chat_dir: chat_dir.to_path_buf(),
              fab_global: fab_global.to_path_buf(), liveness, roster, now, home,
              listings: RefCell::default(), cursors: RefCell::default(), live: RefCell::default(),
              roster_rows: RefCell::default(), retired: RefCell::default(), gone: RefCell::default() }
    }

    /// The same inputs read afresh: a re-proof never trusts the scan's liveness, roster, listings or room logs.
    pub fn fresh(&self) -> Ctx<'a> {
        Ctx::new(self.settings, &self.global_dir, &self.chat_dir, &self.fab_global, self.liveness, self.roster, self.now,
                 self.home.clone())
    }

    pub fn setting(&self, key: &str) -> Value {
        self.settings.value(key)
    }

    pub fn number(&self, key: &str) -> f64 {
        self.settings.number(key)
    }

    pub fn listing(&self, dir: &Path) -> Vec<String> {
        self.listings.borrow_mut().entry(dir.to_path_buf()).or_insert_with(|| listing(dir)).clone()
    }

    pub fn cursors(&self) -> Vec<Cursor> {
        if self.cursors.borrow().is_none() {
            let dir = self.chat_state("cursor");
            let got = self.listing(&dir).iter().filter_map(|n| parse_cursor_name(&dir, n)).collect();
            *self.cursors.borrow_mut() = Some(got);
        }
        self.cursors.borrow().clone().unwrap_or_default()
    }

    pub fn expand(&self, raw: &str) -> PathBuf {
        let s = raw.replace("{global}", &self.global_dir.to_string_lossy())
            .replace("{fab_global}", &self.fab_global.to_string_lossy())
            .replace("{home}", &self.home.to_string_lossy());
        expand_user(&s)
    }

    pub fn state(&self, parts: &[&str]) -> PathBuf {
        parts.iter().fold(self.global_dir.join(".state"), |p, x| p.join(x))
    }

    pub fn fab_state(&self, name: &str) -> PathBuf {
        self.fab_global.join(".state").join(name)
    }

    pub fn cache(&self, parts: &[&str]) -> PathBuf {
        let base = self.expand(self.setting("gcloop.cache_dir").as_str().unwrap_or(""));
        parts.iter().fold(base, |p, x| p.join(x))
    }

    pub fn chat_state(&self, family: &str) -> PathBuf {
        self.chat_dir.join("state").join(family)
    }

    pub fn journal_dir(&self) -> PathBuf {
        self.global_dir.join("journal")
    }

    /// The liveness census, read once per scan; an unprovable census is remembered and answered again.
    pub fn live(&self) -> Result<Live, Unprovable> {
        if self.live.borrow().is_none() {
            let got = (self.liveness)();
            *self.live.borrow_mut() = Some(got);
        }
        self.live.borrow().clone().unwrap_or_else(|| Err("unread".into()))
    }

    /// {seat: row}, unprovable when the roster is unreadable or a seat rename moves cursor ownership right now.
    pub fn roster_rows(&self) -> Result<Map<String, Value>, Unprovable> {
        if self.roster_rows.borrow().is_none() {
            if self.chat_dir.join(RENAME_JOURNAL).exists() {
                return Err("a seat rename is in flight, so cursor ownership is moving".into());
            }
            let (rows, failed) = (self.roster)();
            if failed {
                return Err("the roster is unreadable".into());
            }
            *self.roster_rows.borrow_mut() = Some(rows);
        }
        Ok(self.roster_rows.borrow().clone().unwrap_or_default())
    }

    /// {seat key} the roster holds, or None when that is unprovable (unknown keeps).
    pub fn rostered_keys(&self) -> Option<BTreeSet<String>> {
        self.roster_rows().ok().map(|rows| rows.keys().map(|s| seat_key(s)).collect())
    }

    /// {room: through} the retired-room index names; unreadable names none.
    pub fn retired(&self) -> std::sync::Arc<BTreeMap<String, Value>> {
        if self.retired.borrow().is_none() {
            let got = read_retired_index(&self.journal_dir().join(RETIRED_INDEX));
            *self.retired.borrow_mut() = Some(std::sync::Arc::new(got));
        }
        self.retired.borrow().as_ref().map(std::sync::Arc::clone).unwrap_or_default()
    }

    /// The room's log is PROVABLY absent: only NotFound is absence, an unstatable log keeps.
    pub fn room_absent(&self, key: &str) -> bool {
        if let Some(got) = self.gone.borrow().get(key) {
            return *got;
        }
        let got = matches!(fs::metadata(room_key_path(&self.chat_dir, key)), Err(e) if e.kind() == io::ErrorKind::NotFound);
        self.gone.borrow_mut().insert(key.to_string(), got);
        got
    }
}

pub fn seat_key(seat: &str) -> String {
    fleetd_chat::store::seat_key(seat)
}

pub fn expand_user(raw: &str) -> PathBuf {
    crate::prune::expand_tilde(raw)
}

/// <chat dir>/<key>.jsonl, or <chat dir>/dm/<rest>.jsonl for a dm-* key.
pub fn room_key_path(chat_dir: &Path, key: &str) -> PathBuf {
    match key.strip_prefix("dm-") {
        Some(rest) => chat_dir.join("dm").join(format!("{rest}.jsonl")),
        None => chat_dir.join(format!("{key}.jsonl")),
    }
}

pub fn read_json(path: &Path) -> Option<Value> {
    let f = open_regular(path).ok()?;
    serde_json::from_reader(BufReader::new(f)).ok()
}

fn open_regular(path: &Path) -> io::Result<File> {
    let f = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(f)
}

pub fn listing(dir: &Path) -> Vec<String> {
    fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
}

fn kids(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut names = listing(dir);
    names.sort();
    names.into_iter().filter(|n| keep(n)).map(|n| dir.join(n)).collect()
}

fn one(path: PathBuf) -> Vec<PathBuf> {
    if path.exists() { vec![path] } else { Vec::new() }
}

#[derive(Clone, Debug)]
pub struct Cursor {
    pub room: String,
    pub seat_key: String,
    pub session_key: Option<String>,
    pub beacon: bool,
    pub name: String,
    pub path: PathBuf,
}

pub fn parse_cursor_name(dir: &Path, name: &str) -> Option<Cursor> {
    if name.ends_with(".lock") {
        return None;
    }
    let beacon = name.starts_with(BEACON_PREFIX);
    let bare = if beacon { &name[BEACON_PREFIX.len()..] } else { name };
    let (room, rest) = bare.split_once(CURSOR_MARK)?;
    if room.is_empty() || rest.is_empty() {
        return None;
    }
    let (seat_key, session) = match rest.split_once('.') {
        Some((_, "")) => return None,
        Some((k, s)) => (k, Some(s.to_string())),
        None => (rest, None),
    };
    if seat_key.is_empty() {
        return None;
    }
    Some(Cursor { room: room.into(), seat_key: seat_key.into(), session_key: session, beacon, name: name.into(),
                  path: dir.join(name) })
}

pub fn parse_cursor_path(path: &Path) -> Option<Cursor> {
    let dir = path.parent()?;
    parse_cursor_name(dir, &path.file_name()?.to_string_lossy())
}

/// Every inode any process holds a lock on, or None when the table cannot be read. The device is left out: btrfs reports
/// another one in the table than stat does, and a wrong match only keeps a lock.
pub fn held_inodes(path: &Path) -> Option<BTreeSet<u64>> {
    let text = fleetd_infra::fs::lock_table(path).ok()?;
    let hex = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit());
    Some(text.lines().filter_map(|line| line.split_whitespace().find_map(|word| {
        let (device, inode) = word.rsplit_once(':')?;
        let (major, minor) = device.split_once(':')?;
        if hex(major) && hex(minor) { inode.parse().ok() } else { None }
    })).collect())
}

fn mtime_f(md: &fs::Metadata) -> f64 {
    md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9
}

fn untouched(path: &Path, now: f64, grace: f64) -> bool {
    fs::metadata(path).map(|m| now - mtime_f(&m) >= grace).unwrap_or(false)
}

fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).map(|m| m.file_type().is_file()).unwrap_or(false)
}

pub fn slug(s: &str) -> String {
    let out: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    let out: String = out.trim_matches('-').to_lowercase().chars().take(60).collect();
    if out.is_empty() { "default".into() } else { out }
}

// -- the chat finders ------------------------------------------------------------------------------------------------

/// The holder is rostered and `cur`'s DM lane is none of its own, former names and all. Unprovable keeps.
fn foreign_lane(ctx: &Ctx, cur: &Cursor) -> bool {
    let Ok(rows) = ctx.roster_rows() else { return false };
    let Some(name) = rows.keys().find(|s| seat_key(s) == cur.seat_key) else { return false };
    let store = fleetd_chat::ChatStore::new(&ctx.chat_dir, &ctx.global_dir);
    !fleetd_chat::readop::own_dm_lanes(&store, name).iter().any(|own| slug(own) == cur.room)
}

/// Seconds a roomless cursor must sit untouched before it is reaped as dead.
const ROOMLESS_CURSOR_S: f64 = 3600.0;
/// Seconds an orphan room lock must sit unminted before it is considered aged.
const ORPHAN_LOCK_IDLE_S: f64 = 86_400.0;

fn cursor_dead(ctx: &Ctx, cur: &Cursor, live: &BTreeSet<String>, seats: &RefCell<Option<Option<BTreeSet<String>>>>) -> bool {
    let room = &cur.room;
    let lane = room.starts_with("dm-");
    let idle = || untouched(&cur.path, ctx.now, ROOMLESS_CURSOR_S);
    // Another seat's DM lane: no walk of this seat's reads it.
    if lane && idle() && foreign_lane(ctx, cur) {
        return true;
    }
    // The position was taken in a log that is gone: a boot puts every position back and only a week of rooms. A seat's own
    // lane keeps its position, which reads the next log's first rows.
    if !lane && ctx.room_absent(room) && idle() && ctx.chat_dir.join(".restored-this-boot").exists()
        && read_json(&cur.path).is_some_and(|v| v.get("ino").and_then(Value::as_u64).is_some())
    {
        return true;
    }
    const RETIRED_CURSOR_S: f64 = 3600.0;
    if ctx.room_absent(room) && ctx.retired().contains_key(room)
        && untouched(&cur.path, ctx.now, RETIRED_CURSOR_S)
    {
        return true;
    }
    if let Some(sid) = &cur.session_key {
        return !live.contains(&sid.chars().take(8).collect::<String>());
    }
    ctx.room_absent(room) && idle() && {
        if seats.borrow().is_none() {
            *seats.borrow_mut() = Some(ctx.rostered_keys());
        }
        matches!(&*seats.borrow(), Some(Some(keys)) if !keys.contains(&cur.seat_key))
    }
}

fn dead_cursors(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let cursors: Vec<Cursor> = ctx.cursors().into_iter().filter(|c| !c.name.ends_with(".tmp")).collect();
    if cursors.is_empty() {
        return Ok(Vec::new());
    }
    let live = ctx.live()?.sid8;
    let seats = RefCell::new(None);
    let mut out: Vec<PathBuf> = cursors.iter().filter(|c| cursor_dead(ctx, c, &live, &seats)).map(|c| c.path.clone()).collect();
    out.sort();
    Ok(out)
}

fn unpaired_session_cursors(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let present: BTreeSet<String> = ctx.listing(&ctx.chat_state("cursor")).into_iter().collect();
    let mut candidates = Vec::new();
    for cur in ctx.cursors() {
        let Some(session) = &cur.session_key else { continue };
        if cur.room == slug(&format!("dm-{}", cur.seat_key)) {
            continue;
        }
        let base = &cur.name[..cur.name.len() - session.len() - 1];
        if !present.contains(base) {
            continue;
        }
        candidates.push((cur.path.clone(), cur.seat_key.clone(), session.chars().take(8).collect::<String>()));
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let rows = ctx.roster_rows()?;
    let live = ctx.live()?;
    let mut bound: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (seat, row) in &rows {
        let Some(row) = row.as_object() else { continue };
        for sid in sessions_of(row) {
            bound.entry(sid.chars().take(8).collect()).or_default().insert(seat_key(seat));
        }
    }
    let mut out = Vec::new();
    for (path, key, sid) in candidates {
        if !live.sid8.contains(&sid) || live.anyseat.contains(&sid) || live.pairs.contains(&(key.clone(), sid.clone())) {
            continue;
        }
        if let Some(owners) = bound.get(&sid) {
            if !owners.is_empty() && !owners.contains(&key) {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// A roster row's sessions: its `session` and every `sessions` entry, truthy only.
pub fn sessions_of(row: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |v: &Value| match v {
        Value::String(s) if !s.is_empty() => out.push(s.clone()),
        Value::Null | Value::Bool(false) => {}
        Value::String(_) => {}
        other => out.push(other.to_string()),
    };
    if let Some(v) = row.get("session") {
        push(v);
    }
    if let Some(Value::Array(a)) = row.get("sessions") {
        a.iter().for_each(&mut push);
    }
    out
}

pub fn latch_key(value: &str) -> String {
    fleetd_infra::crypto::blake2b_hex(value.as_bytes(), 8)
}

/// `ptusteer.<x>.<16hex>(.a<16hex>)?` -> the 16 hex.
pub fn latch_match(name: &str) -> Option<String> {
    let hex = |s: &str, n: usize| s.len() == n && s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    if let Some(rest) = name.strip_prefix("ptusteer.") {
        let (mid, tail) = rest.split_once('.')?;
        if mid.is_empty() || !mid.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return None;
        }
        let (key, extra) = match tail.split_once('.') { Some((k, e)) => (k, Some(e)), None => (tail, None) };
        if !hex(key, 16) {
            return None;
        }
        return match extra {
            None => Some(key.into()),
            Some(e) => e.strip_prefix('a').filter(|h| hex(h, 16)).map(|_| key.to_string()),
        };
    }
    let rest = name.strip_prefix("pturepeat.")?;
    let (key, tail) = rest.split_once('.')?;
    (hex(key, 16) && hex(tail, 32)).then(|| key.to_string())
}

fn dead_steer_latches(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let found: Vec<(PathBuf, String)> = ctx.listing(&ctx.chat_dir).into_iter()
        .filter_map(|n| latch_match(&n).map(|k| (ctx.chat_dir.join(&n), k))).collect();
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let keys: BTreeSet<String> = ctx.live()?.full.iter().map(|s| latch_key(s)).collect();
    let mut out: Vec<PathBuf> = found.into_iter().filter(|(_, k)| !keys.contains(k)).map(|(p, _)| p).collect();
    out.sort();
    Ok(out)
}

/// A `<cursor>.lock` sibling: a lock whose subject parses as a cursor.
pub fn is_sibling_lock(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match name.strip_suffix(".lock") {
        Some(subject) => path.parent().is_some_and(|d| parse_cursor_name(d, subject).is_some()),
        None => false,
    }
}

fn sibling_locks(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let names: Vec<String> = ctx.listing(&ctx.chat_dir).into_iter().filter(|n| n.ends_with(".lock")).collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    /// Path to the kernel lock table read for sibling cursor locks.
    const PROC_LOCKS_PATH: &str = "/proc/locks";
    let Some(held) = held_inodes(Path::new(PROC_LOCKS_PATH)) else {
        return Err("/proc/locks is unreadable, so no cursor lock can be proven unheld".into());
    };
    let mut out = Vec::new();
    for name in names {
        let path = ctx.chat_dir.join(&name);
        if !is_sibling_lock(&path) {
            continue;
        }
        let Ok(md) = fs::symlink_metadata(&path) else { continue };
        if !held.contains(&md.ino()) {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

pub fn room_state_key(family: &str, name: &str) -> Option<String> {
    if family == "cursor" {
        let inner = name.strip_prefix(TXN_PREFIX)?.strip_suffix(".json")?;
        return (!inner.is_empty()).then(|| inner.to_string());
    }
    let stem = name.strip_suffix(".lock")?;
    for prefix in [".cursor-room.", TXN_PREFIX] {
        if let Some(rest) = name.strip_prefix(prefix) {
            let key = &rest[..rest.len() - ".lock".len()];
            return (!key.is_empty()).then(|| key.to_string());
        }
    }
    (!name.starts_with('.') && !stem.is_empty()).then(|| stem.to_string())
}

fn in_flight(path: &Path) -> bool {
    let Ok(bytes) = fleetd_infra::fs::read_regular(path) else { return true };
    let Ok(text) = std::str::from_utf8(&bytes) else { return true };
    let mut last = None;
    for line in text.split('\n').filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(m)) => last = Some(m.get("state").cloned().unwrap_or(Value::Null)),
            _ => return true,
        }
    }
    !matches!(last.as_ref().and_then(Value::as_str), Some("committed" | "rolledback"))
}

fn seat_lock_keys(ctx: &Ctx) -> Option<BTreeSet<String>> {
    ctx.rostered_keys().map(|keys| keys.iter().map(|k| slug(&format!("{SEAT_ROOM}{k}"))).collect())
}

/// Nobody has minted this lock for 24h (`ORPHAN_LOCK_IDLE_S`); unstatable reads as young.
pub fn orphan_lock_aged(ctx: &Ctx, path: &Path) -> bool {
    untouched(path, ctx.now, ORPHAN_LOCK_IDLE_S)
}

/// Is this room lock or journal one of a gone room that no cursor names?
fn orphan_verdict(ctx: &Ctx, path: &Path, family: Option<&str>, named: &dyn Fn() -> BTreeSet<String>,
                  seats: &RefCell<Option<Option<BTreeSet<String>>>>, held: &RefCell<Option<BTreeSet<String>>>) -> bool {
    let fam = family.map(str::to_string).unwrap_or_else(|| {
        path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    });
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let Some(key) = room_state_key(&fam, &name) else { return false };
    if !ctx.room_absent(&key) {
        return false;
    }
    if fam == "lock" && !orphan_lock_aged(ctx, path) {
        return false;
    }
    if key.starts_with("seat-") && fam == "lock" {
        if seats.borrow().is_none() {
            *seats.borrow_mut() = Some(seat_lock_keys(ctx));
        }
        match &*seats.borrow() {
            Some(Some(keys)) if !keys.contains(&key) => {}
            _ => return false,
        }
    }
    if held.borrow().is_none() {
        *held.borrow_mut() = Some(named());
    }
    if held.borrow().as_ref().is_some_and(|h| h.contains(&key)) {
        return false;
    }
    fam != "cursor" || !in_flight(path)
}

fn orphan_room_state(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let named = || ctx.cursors().into_iter().map(|c| c.room).collect::<BTreeSet<_>>();
    let (seats, held) = (RefCell::new(None), RefCell::new(None));
    let mut out = Vec::new();
    for family in ["lock", "cursor"] {
        let dir = ctx.chat_state(family);
        for n in ctx.listing(&dir) {
            if room_state_key(family, &n).is_some() && orphan_verdict(ctx, &dir.join(&n), Some(family), &named, &seats, &held) {
                out.push(dir.join(&n));
            }
        }
    }
    out.sort();
    Ok(out)
}

fn meld_over(ctx: &Ctx, path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let key = name.split(MELD_MARK).next().unwrap_or("").to_string();
    if !ctx.room_absent(&key) {
        return false;
    }
    let room = read_json(path).and_then(|v| v.get("room").and_then(Value::as_str).map(str::to_string));
    matches!(room, Some(r) if !r.is_empty() && slug(&r) == key && ctx.retired().contains_key(&r))
}

fn meld_state(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let dir = ctx.chat_state("meld");
    let mut out: Vec<PathBuf> = listing(&dir).into_iter()
        .filter(|n| n.contains(MELD_MARK) && n.ends_with(".json"))
        .map(|n| dir.join(n)).filter(|p| regular(p) && meld_over(ctx, p)).collect();
    out.sort();
    Ok(out)
}

fn flat_layout(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let mut out: Vec<PathBuf> = ctx.listing(&ctx.chat_dir).into_iter()
        .filter(|n| n.ends_with(".lock") || (n.starts_with(TXN_PREFIX) && n.ends_with(".json")) || parse_cursor_name(&ctx.chat_dir, n).is_some())
        .map(|n| ctx.chat_dir.join(n)).collect();
    out.sort();
    Ok(out)
}

fn flat_state(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let mut out: Vec<PathBuf> = ctx.listing(&ctx.chat_dir).into_iter()
        .filter(|n| n.starts_with(".scan.") || n.starts_with(".seen.")).map(|n| ctx.chat_dir.join(n)).collect();
    out.sort();
    Ok(out)
}

fn adoption_remnants(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let dir = ctx.chat_dir.join("state");
    let mut out: Vec<PathBuf> = listing(&dir).into_iter().filter(|n| n.starts_with(ADOPTING_PREFIX)).map(|n| dir.join(n)).collect();
    out.sort();
    Ok(out)
}

// -- the measures ----------------------------------------------------------------------------------------------------

pub fn size_of(path: &Path) -> u64 {
    match fs::metadata(path) {
        Ok(m) if m.is_dir() => walk_files(path).iter().filter_map(|f| fs::metadata(f).ok()).map(|m| m.len()).sum(),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// Every file under `dir`, as os.walk names them (following no directory links).
fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(t) if t.is_symlink() && p.is_dir() => out.push(p),
                Ok(_) => out.push(p),
                Err(_) => {}
            }
        }
    }
    out
}

/// `^(\d{8}T\d{6})` or `\.jsonl\.(\d{8}T\d{6})Z?$` -> the epoch it names.
fn name_stamp(name: &str) -> Option<f64> {
    let take = |s: &str| -> Option<f64> {
        let b = s.as_bytes();
        (b.len() >= 15 && b[..8].iter().all(u8::is_ascii_digit) && b[8] == b'T' && b[9..15].iter().all(u8::is_ascii_digit))
            .then(|| parse_compact(&s[..15]))
            .flatten()
    };
    if let Some(t) = take(name) {
        return Some(t);
    }
    let at = name.rfind(".jsonl.")?;
    let tail = &name[at + 7..];
    let tail = tail.strip_suffix('Z').unwrap_or(tail);
    (tail.len() == 15).then(|| take(tail)).flatten()
}

/// `YYYYMMDDTHHMMSS` (UTC) -> epoch seconds, or None when it is not a real instant.
pub fn parse_compact(s: &str) -> Option<f64> {
    let iso = format!("{}-{}-{}T{}:{}:{}Z", &s[0..4], &s[4..6], &s[6..8], &s[9..11], &s[11..13], &s[13..15]);
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(&iso).map(|t| t.as_unix_f64())
}

/// A path's effective timestamp: the basename stamp first, else the newest mtime within; unreadable reads as now.
pub fn born(path: &Path) -> f64 {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(t) = name_stamp(&name) {
        return t;
    }
    match fs::metadata(path) {
        Ok(m) => {
            let mut newest = mtime_f(&m);
            if m.is_dir() {
                for f in walk_files(path) {
                    if let Ok(fm) = fs::metadata(&f) {
                        newest = newest.max(mtime_f(&fm));
                    }
                }
            }
            newest
        }
        Err(_) => crate::unix_now_f64(),
    }
}

pub fn human(n: u64) -> String {
    let mut x = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if x < 1024.0 || unit == "GB" {
            return if unit == "B" { format!("{}{unit}", x as u64) } else { format!("{x:.1}{unit}") };
        }
        x /= 1024.0;
    }
    unreachable!()
}

/// (dev, ino, file type bits) by lstat.
pub fn identity(path: &Path) -> io::Result<(u64, u64, u32)> {
    let md = fs::symlink_metadata(path)?;
    Ok((md.dev(), md.ino(), md.mode() & 0o170000))
}

const S_IFREG: u32 = 0o100000;

/// Shipped size budgets in bytes for retained JSONL/JSON streams.
pub(crate) const SIZE_BUDGETS: &[(&str, i64)] = &[
    ("inject-ledger", 6_291_456),
    ("events", 6_291_456),
    ("keepalive-log", 5_242_880),
    ("native-usage-history", 5_242_880),
    ("mints", 1_048_576),
    ("attest-queue", 262_144),
    ("coinages", 262_144),
    ("prompt-census", 524_288),
];
/// Shipped entry count budgets for retained directories and caches.
pub(crate) const COUNT_BUDGETS: &[(&str, i64)] = &[
    ("chat-adoption-remnants", 0),
    ("chat-flat-layout", 0),
    ("chat-flat-state", 0),
    ("chat-cursors", 0),
    ("chat-unpaired-cursors", 0),
    ("chat-steer-latches", 0),
    ("chat-cursor-locks", 0),
    ("chat-room-locks", 0),
    ("chat-meld-state", 0),
    ("gitfacts", 4096),
    ("drift-snapshots", 64),
];

/// The row's one budget. A count row whose value is 0 keeps none.
fn budget(ctx: &Ctx, policy: &Policy) -> Result<(&'static str, i64), String> {
    if policy.axis == "size" {
        return SIZE_BUDGETS
            .iter()
            .find(|(s, _)| *s == policy.stream)
            .map(|(_, v)| (policy.axis, *v))
            .ok_or_else(|| format!("no size budget for {} in its table", policy.stream));
    }
    if policy.axis != "age" {
        return COUNT_BUDGETS
            .iter()
            .find(|(s, _)| *s == policy.stream)
            .map(|(_, v)| (policy.axis, *v))
            .ok_or_else(|| format!("no {} budget for {} in its table", policy.axis, policy.stream));
    }
    let table = ctx.setting("gcloop.age_budgets");
    match table.get(policy.stream).and_then(Value::as_i64) {
        Some(v) if v >= 0 && !table.get(policy.stream).is_some_and(Value::is_boolean) => Ok((policy.axis, v)),
        _ => Err(format!("no {} budget for {} in its settings map", policy.axis, policy.stream)),
    }
}

fn measure(ctx: &Ctx, policy: &Policy, found: &[PathBuf]) -> Result<(String, String, Vec<PathBuf>, u64), String> {
    let (axis, value) = budget(ctx, policy)?;
    if axis == "size" {
        let total: u64 = found.iter().map(|p| size_of(p)).sum();
        let victims = if total > value as u64 { found.to_vec() } else { Vec::new() };
        return Ok((format!("size>{}", human(value as u64)), human(total), victims, total));
    }
    if axis == "age" {
        if policy.act == "trim" {
            return measure_trim(ctx, value, found);
        }
        let victims: Vec<PathBuf> = found.iter().filter(|p| born(p) < ctx.now - value as f64 * DAY).cloned().collect();
        let size: u64 = victims.iter().map(|p| size_of(p)).sum();
        let used = if victims.is_empty() { format!("{} fresh", found.len()) }
                   else { format!("{} stale of {} ({})", victims.len(), found.len(), human(size)) };
        return Ok((format!("age>{value}d"), used, victims, size));
    }
    let victims: Vec<PathBuf> = if value == 0 { found.to_vec() } else {
        let mut sorted: Vec<(f64, PathBuf)> = found.iter().map(|p| (born(p), p.clone())).collect();
        sorted.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        sorted.into_iter().skip(value as usize).map(|(_, p)| p).collect()
    };
    let size = victims.iter().map(|p| size_of(p)).sum();
    Ok((format!("count>{value}"), found.len().to_string(), victims, size))
}

// -- the in-file age trim ---------------------------------------------------------------------------------------------

fn trim_reader(path: &Path) -> Result<(File, fs::Metadata), String> {
    let f = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true)
        .map_err(|e| crate::py_os_error(&e, Some(&path.to_string_lossy())))?;
    let md = f.metadata().map_err(|e| e.to_string())?;
    if !md.is_file() {
        return Err(format!("cannot trim {}: not a regular file", path.display()));
    }
    Ok((f, md))
}

fn read_line(f: &mut BufReader<File>) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = f.read_until(b'\n', &mut buf);
    buf
}

fn row_ts(raw: &[u8]) -> Option<f64> {
    let v: Value = serde_json::from_slice(raw).ok()?;
    let ts = v.get("ts")?;
    if ts.is_boolean() { None } else { ts.as_f64() }
}

fn ts_after(f: &mut BufReader<File>, mut offset: u64) -> Option<f64> {
    f.seek(SeekFrom::Start(offset)).ok()?;
    if offset > 0 {
        offset += read_line(f).len() as u64;
    }
    for _ in 0..64 {
        let raw = read_line(f);
        if raw.is_empty() || !raw.ends_with(b"\n") {
            return None;
        }
        if let Some(ts) = row_ts(&raw) {
            return Some(ts);
        }
        offset += raw.len() as u64;
    }
    let _ = offset;
    None
}

fn seek_offset_stream(f: &mut BufReader<File>, size: u64, since: f64) -> u64 {
    let (mut lo, mut hi) = (0u64, size);
    while hi - lo > TRIM_GRAIN {
        let mid = (lo + hi) / 2;
        match ts_after(f, mid) {
            None => hi = mid,
            Some(ts) if ts >= since => hi = mid,
            Some(_) => lo = mid,
        }
    }
    if lo == 0 {
        return 0;
    }
    if f.seek(SeekFrom::Start(lo)).is_err() {
        return lo;
    }
    lo + read_line(f).len() as u64
}

fn trim_cutoff(path: &Path, since: f64) -> Result<u64, String> {
    let (file, md) = trim_reader(path)?;
    let size = md.len();
    let mut f = BufReader::new(file);
    let start = seek_offset_stream(&mut f, size, since).min(size);
    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut offset = start;
    loop {
        let line = read_line(&mut f);
        if line.is_empty() {
            return Ok(size);
        }
        if row_ts(&line).is_some_and(|ts| ts >= since) {
            return Ok(offset);
        }
        offset += line.len() as u64;
    }
}

fn first_ts(path: &Path) -> Option<f64> {
    let (file, _) = trim_reader(path).ok()?;
    let mut f = BufReader::new(file);
    row_ts(&read_line(&mut f))
}


/// Why this trim waits, or None to trim now.
fn trim_waits(settings: &Settings, now: f64, path: &Path, cut: u64, days: i64) -> Option<String> {
    let pct = settings.value("gcloop.trim_min_pct").as_f64()?;
    let late = settings.value("gcloop.trim_max_late_s").as_f64()?;
    let size = fs::metadata(path).ok()?.len();
    if size == 0 || cut as f64 * 100.0 >= size as f64 * pct {
        return None;
    }
    let oldest = first_ts(path)?;
    if oldest <= now - days as f64 * DAY - late {
        return None;
    }
    Some(format!("{} over {days}d is under gcloop.trim_min_pct {}% of {}; trimmed by then, or once its oldest row is gcloop.trim_max_late_s past the budget",
                 human(cut), crate::py_g(pct), human(size)))
}

fn measure_trim(ctx: &Ctx, days: i64, found: &[PathBuf]) -> Result<(String, String, Vec<PathBuf>, u64), String> {
    let since = ctx.now - days as f64 * DAY;
    let (mut victims, mut dropped, mut total, mut waiting) = (Vec::new(), 0u64, 0u64, Vec::new());
    for path in found {
        let cut = trim_cutoff(path, since)?;
        total += fs::metadata(path).map_err(|e| crate::py_os_error(&e, Some(&path.to_string_lossy())))?.len();
        if cut > 0 {
            if let Some(why) = trim_waits(ctx.settings, ctx.now, path, cut, days) {
                waiting.push(why);
                continue;
            }
            victims.push(path.clone());
            dropped += cut;
        }
    }
    let used = if !victims.is_empty() { format!("{} of {} is older than {days}d", human(dropped), human(total)) }
               else if !waiting.is_empty() { format!("waits: {}", waiting.join("; ")) }
               else { format!("{} fresh", human(total)) };
    Ok((format!("age>{days}d"), used, victims, dropped))
}

fn copy_n(src: &mut BufReader<File>, dst: &mut File, length: Option<u64>) -> io::Result<u64> {
    let mut done = 0u64;
    let mut buf = vec![0u8; TRIM_GRAIN as usize];
    loop {
        let want = match length { Some(n) if done >= n => break, Some(n) => (n - done).min(TRIM_GRAIN) as usize, None => TRIM_GRAIN as usize };
        let got = src.read(&mut buf[..want])?;
        if got == 0 {
            break;
        }
        dst.write_all(&buf[..got])?;
        done += got as u64;
    }
    Ok(done)
}

fn skipped(path: &Path, reason: &str) -> String {
    format!("SKIPPED {} ({reason})", path.display())
}

/// The `<file>.trim-tmp.<nonce>` a trim killed between its temp's create and its rename left beside `path`. The temp is
/// a copy of rows the file still holds, and the caller's lock admits one trim of this file, so every such name is stale;
/// its per-run nonce means no later trim reuses it, so without this sweep each crash keeps a copy of the kept rows.
// writes: fleet's own
fn sweep_trim_temps(path: &Path) {
    let (Some(dir), Some(base)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else { return };
    let prefix = format!("{base}.trim-tmp.");
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(nonce) = name.to_str().and_then(|n| n.strip_prefix(prefix.as_str())) else { continue };
        if nonce.is_empty() || nonce.len() > 16 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        // A link is removed, never followed; a directory is never ours.
        if e.file_type().is_ok_and(|t| t.is_file() || t.is_symlink()) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Drop this file's rows older than its age budget, under the caller's lock. -> (line, bytes dropped).
// writes: fleet's own
fn trim(ctx: &Ctx, path: &Path, policy: &Policy, trash: &mut Trash, stamp: &str) -> Result<(String, u64), String> {
    let days = budget(ctx, policy)?.1;
    let cut = trim_cutoff(path, ctx.now - days as f64 * DAY)?;
    if cut == 0 {
        return Ok((skipped(path, &format!("no row older than {days}d")), 0));
    }
    if let Some(late) = trim_waits(ctx.settings, ctx.now, path, cut, days) {
        return Ok((skipped(path, &late), 0));
    }
    let dir = trash.root_for(path).join(policy.stream);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let saved = dir.join(format!("{base}.{stamp}.trimmed"));
    let nonce = fleetd_infra::crypto::random_bytes::<8>()
        .map(|b| fleetd_infra::crypto::hex_encode(&b))
        .unwrap_or_else(|_| format!("{}", std::process::id()));
    let temp = PathBuf::from(format!("{}.trim-tmp.{nonce}", path.display()));
    let (file, before) = trim_reader(path)?;
    let mut src = BufReader::new(file);
    src.seek(SeekFrom::Start(cut - 1)).map_err(|e| e.to_string())?;
    let mut one = [0u8; 1];
    src.read_exact(&mut one).map_err(|e| e.to_string())?;
    if one[0] != b'\n' {
        return Err("the trim boundary is not a row boundary".into());
    }
    src.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut out = fleetd_infra::fs::open_no_follow(&saved, OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| e.to_string())?;
    if copy_n(&mut src, &mut out, Some(cut)).map_err(|e| e.to_string())? != cut {
        return Err("the trim prefix read short".into());
    }
    out.sync_all().map_err(|e| e.to_string())?;
    sweep_trim_temps(path);
    let mut tmp = fleetd_infra::fs::open_no_follow(&temp, OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| e.to_string())?;
    let kept = match copy_n(&mut src, &mut tmp, None).and_then(|n| tmp.sync_all().map(|()| n)) {
        Ok(n) => n,
        Err(e) => {
            let _ = fs::remove_file(&temp);
            return Err(e.to_string());
        }
    };
    fs::set_permissions(&temp, fs::Permissions::from_mode(before.mode() & 0o7777)).map_err(|e| {
        let _ = fs::remove_file(&temp);
        e.to_string()
    })?;
    fs::rename(&temp, path).map_err(|e| {
        let _ = fs::remove_file(&temp);
        e.to_string()
    })?;
    let after = fs::metadata(path).map_err(|e| e.to_string())?;
    let chain = PathBuf::from(format!("{}{CHAIN_SUFFIX}", path.display()));
    if fs::symlink_metadata(&chain).is_ok() {
        fs::rename(&chain, format!("{}{CHAIN_SUFFIX}", saved.display())).map_err(|e| e.to_string())?;
    }
    let receipt = json!({"v": 1, "at": ctx.now, "cutoff_ts": ctx.now - days as f64 * DAY, "days": days,
        "old": [before.dev(), before.ino()], "new": [after.dev(), after.ino()], "bytes_dropped": cut, "bytes_kept": kept,
        "trash": saved.to_string_lossy()});
    let text = serde_json::to_string_pretty(&receipt).unwrap_or_default();
    crate::atomic_write_bytes(&PathBuf::from(format!("{}{TRIM_RECEIPT}", path.display())), text.as_bytes()).map_err(|e| e.to_string())?;
    Ok((format!("trimmed {} -> {} ({} dropped, kept {})", path.display(),
                saved.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), human(cut), human(kept)), cut))
}


/// One proxy-usage trim's answer: the lines it printed to `fleet gc` output, the acts it performed, and any error.
#[derive(Default, Debug)]
pub struct TrimOut {
    pub lines: Vec<String>,
    pub acts: Vec<(String, String)>,
    pub error: Option<String>,
}

/// Read exactly `len` bytes at `start` from an open descriptor into `dst`.
fn copy_range(fd: &File, start: u64, len: u64, dst: &mut File, mode: Option<u32>) -> Result<u64, String> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; TRIM_GRAIN as usize];
    let (mut done, mut at) = (0u64, start);
    while done < len {
        let want = ((len - done).min(TRIM_GRAIN)) as usize;
        let got = fd.read_at(&mut buf[..want], at).map_err(|e| e.to_string())?;
        if got == 0 {
            break;
        }
        dst.write_all(&buf[..got]).map_err(|e| e.to_string())?;
        done += got as u64;
        at += got as u64;
    }
    let _ = mode;
    Ok(done)
}

/// The end of the last complete line at or before `size` (0 when there is none): the unlocked prefix a trim copies is
/// only whole rows; any half-written tail is copied under the lock with everything appended since.
fn complete_lines_end(fd: &File, size: u64) -> Result<u64, String> {
    use std::os::unix::fs::FileExt;
    let mut at = size;
    let mut chunk = vec![0u8; 65536];
    while at > 0 {
        let take = at.min(chunk.len() as u64) as usize;
        let start = at - take as u64;
        fd.read_at(&mut chunk[..take], start).map_err(|e| e.to_string())?;
        if let Some(pos) = chunk[..take].iter().rposition(|b| *b == b'\n') {
            return Ok(start + pos as u64 + 1);
        }
        at = start;
    }
    Ok(0)
}

/// Drop the ledger's rows older than `gcloop.age_budgets['proxy-usage']` days, owned solely by the release-gc timer.
///
/// THE CLASS this moved: the trim ran in the resident gc loop inside the front (`retention` step) and held the ledger's
/// lock across the whole multi-GB rewrite; the meter writer (`fleetd-front/src/proxyusage.rs`) gave up after a 5 s lock
/// wait and dropped the rows it had already popped. Now the keep-copy is made WITHOUT the lock, then the lock is taken
/// only for the rows appended since the first read (milliseconds): sync, rename, release. If the file's inode moved or
/// it shrank since the first read the trim stops and says so; a writer that still cannot append parks its rows in
/// `proxy-usage.pending.jsonl` and counts them. Same trash folder, same settings, same `.trim.json` receipt as the old row.
pub fn trim_proxy_usage(settings: &Settings, global: &Path, now: f64, apply: bool) -> TrimOut {
    trim_proxy_usage_hooked(settings, global, now, apply, &mut |_| {})
}

/// [`trim_proxy_usage`] with a seam run after the unlocked copy and before the lock (tests: move/shrink the ledger).
// writes: fleet's own
pub fn trim_proxy_usage_hooked(settings: &Settings, global: &Path, now: f64, apply: bool, before_lock: &mut dyn FnMut(&Path)) -> TrimOut {
    let path = global.join(PROXY_LEDGER);
    let mut out = TrimOut::default();
    let days = match settings.value("gcloop.age_budgets").get("proxy-usage").and_then(Value::as_i64) {
        Some(v) if v >= 0 && !settings.value("gcloop.age_budgets").get("proxy-usage").is_some_and(Value::is_boolean) => v,
        _ => {
            out.error = Some("no age budget for proxy-usage in its settings map".into());
            out.lines.push(format!("proxy-usage trim: {}", out.error.clone().unwrap()));
            return out;
        }
    };
    let segs = match fleetd_infra::ledger_resume::segments(&path) {
        Ok(s) => s,
        Err(e) => {
            out.error = Some(e.to_string());
            out.lines.push(format!("proxy-usage trim: {e}"));
            return out;
        }
    };
    if segs.is_empty() {
        out.lines.push("proxy-usage trim: no ledger; nothing to trim".into());
        return out;
    }
    let since = now - days as f64 * DAY;
    let daily_segs: Vec<_> = segs.iter().filter_map(|s| s.day.map(|d| (d, s.path.as_path()))).collect();
    if !daily_segs.is_empty() {
        let fence_list = fences(settings);
        let mut expired: Vec<(String, PathBuf)> = Vec::new();
        for (day, seg_path) in &daily_segs {
            if ((*day + 1) as f64) * DAY <= since {
                expired.push((fleetd_infra::ledger_resume::format_utc_day(*day), seg_path.to_path_buf()));
            }
        }
        // Once daily files exist, never rewrite the frozen legacy `proxy-usage.jsonl` (eliminating the 2.2 GB
        // copy and inode-replacement catch-up storms): unlink it in O(1) once all its rows have aged past `since`.
        if segs.iter().any(|s| s.day.is_none()) {
            if let Some(said) = protected_refusal(&path, &fence_list) {
                out.error = Some(said.clone());
                out.lines.push(format!("proxy-usage trim: {said}"));
                return out;
            }
            if let Ok(md) = fs::symlink_metadata(&path) {
                if md.file_type().is_file() {
                    if let Ok(cut) = trim_cutoff(&path, since) {
                        if cut >= md.len() {
                            expired.push(("legacy".into(), path.clone()));
                        }
                    }
                }
            }
        }
        if expired.is_empty() {
            out.lines.push(skipped(&path, &format!("no daily file older than {days}d")));
            return out;
        }
        for (label, target) in expired {
            if let Some(said) = protected_refusal(&target, &fence_list) {
                out.error = Some(said.clone());
                out.lines.push(format!("proxy-usage trim: {said}"));
                continue;
            }
            let sz = size_of(&target);
            if !apply {
                out.lines.push(format!("would unlink {} ({}, {label} older than {days}d)", target.display(), human(sz)));
                out.acts.push(("unlink".into(), target.to_string_lossy().into_owned()));
                continue;
            }
            match fs::remove_file(&target) {
                Ok(()) => {
                    out.lines.push(format!("unlinked {} ({}, {label} older than {days}d)", target.display(), human(sz)));
                    out.acts.push(("unlink".into(), target.to_string_lossy().into_owned()));
                }
                Err(e) => {
                    out.error = Some(e.to_string());
                    out.lines.push(format!("proxy-usage trim FAILED: {}: {e}", target.display()));
                }
            }
        }
        return out;
    }
    if let Some(said) = protected_refusal(&path, &fences(settings)) {
        out.error = Some(said.clone());
        out.lines.push(format!("proxy-usage trim: {said}"));
        return out;
    }
    let cut = match trim_cutoff(&path, since) {
        Ok(c) => c,
        Err(e) => { out.error = Some(e.clone()); out.lines.push(format!("proxy-usage trim: {e}")); return out; }
    };
    if cut == 0 {
        out.lines.push(skipped(&path, &format!("no row older than {days}d")));
        return out;
    }
    if let Some(late) = trim_waits(settings, now, &path, cut, days) {
        out.lines.push(skipped(&path, &late));
        return out;
    }
    if !apply {
        out.lines.push(format!("would trim {} of {} ({} rows older than {days}d)", human(cut), human(size_of(&path)), "-"));
        out.acts.push(("trim".into(), path.to_string_lossy().into_owned()));
        return out;
    }
    let mut trash = Trash::of(settings, now);
    let stamp = stamp_of(now);
    match trim_proxy_live(&path, now, days, cut, &mut trash, &stamp, before_lock) {
        Ok(line) => {
            out.lines.push(line);
            out.acts.push(("trim".into(), path.to_string_lossy().into_owned()));
        }
        Err(e) => {
            out.error = Some(e.clone());
            out.lines.push(format!("proxy-usage trim FAILED: {e}"));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
// writes: fleet's own
fn trim_proxy_live(path: &Path, now: f64, days: i64, cut: u64, trash: &mut Trash, stamp: &str,
                   before_lock: &mut dyn FnMut(&Path)) -> Result<String, String> {
    let dir = trash.root_for(path).join("proxy-usage");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let saved = dir.join(format!("{base}.{stamp}.trimmed"));
    let nonce = fleetd_infra::crypto::random_bytes::<8>()
        .map(|b| fleetd_infra::crypto::hex_encode(&b))
        .unwrap_or_else(|_| format!("{}", std::process::id()));
    let temp = PathBuf::from(format!("{}.trim-tmp.{nonce}", path.display()));
    let (file, before) = trim_reader(path)?;
    let first_size = before.len();
    let inode = (before.dev(), before.ino());
    if cut == 0 {
        return Err("no row to drop".into());
    }
    // The cut must land right after a row's newline, and the first read's whole rows must cover it: a half-written
    // append at the tail is never split (the dropped prefix goes to trash whole-row only, the rest is copied intact).
    let boundary = {
        use std::os::unix::fs::FileExt;
        let mut one = [0u8; 1];
        file.read_at(&mut one, cut - 1).map_err(|e| e.to_string())?;
        one[0]
    };
    if boundary != b'\n' {
        return Err("the trim boundary is not a row boundary".into());
    }
    let n0 = complete_lines_end(&file, first_size)?;
    if n0 < cut {
        return Err("the trim boundary is past the whole rows of the first read".into());
    }
    // 1. Unlocked: the dropped prefix to the trash copy, the kept rows so far to the temp file.
    let mut out = fleetd_infra::fs::open_no_follow(&saved, OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| e.to_string())?;
    if copy_range(&file, 0, cut, &mut out, None)? != cut {
        return Err("the trim prefix read short".into());
    }
    out.sync_all().map_err(|e| e.to_string())?;
    sweep_trim_temps(path);
    let mut tmp = fleetd_infra::fs::open_no_follow(&temp, OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| e.to_string())?;
    let kept_first = match copy_range(&file, cut, n0 - cut, &mut tmp, None) {
        Ok(n) => n,
        Err(e) => { let _ = fs::remove_file(&temp); return Err(e); }
    };
    if kept_first != n0 - cut {
        let _ = fs::remove_file(&temp);
        return Err("the trim kept prefix read short".into());
    }
    before_lock(path);
    // 2. Brief lock: rows appended since the first read, sync, rename, release.
    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let _guard = match fleetd_infra::fs::LockGuard::exclusive_until(&lock_path, std::time::Instant::now() + std::time::Duration::from_secs(30), std::time::Duration::from_millis(10)) {
        Ok(g) => g,
        Err(e) => { let _ = fs::remove_file(&temp); return Err(format!("ledger lock refused: {e}")); }
    };
    let now_md = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => { let _ = fs::remove_file(&temp); return Err(format!("the ledger vanished under the trim: {e}")); }
    };
    if !now_md.file_type().is_file() || (now_md.dev(), now_md.ino()) != inode {
        let _ = fs::remove_file(&temp);
        return Err("the ledger's inode changed under the trim; temp removed, nothing replaced".into());
    }
    if now_md.len() < n0 {
        let _ = fs::remove_file(&temp);
        return Err("the ledger shrank under the trim; temp removed, nothing replaced".into());
    }
    let tail = now_md.len() - n0;
    if let Err(e) = copy_range(&file, n0, tail, &mut tmp, None) {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    if let Err(e) = tmp.sync_all() {
        let _ = fs::remove_file(&temp);
        return Err(e.to_string());
    }
    let kept = kept_first + tail;
    if let Err(e) = fs::set_permissions(&temp, fs::Permissions::from_mode(before.mode() & 0o7777)) {
        let _ = fs::remove_file(&temp);
        return Err(e.to_string());
    }
    fs::rename(&temp, path).map_err(|e| { let _ = fs::remove_file(&temp); e.to_string() })?;
    let after = fs::metadata(path).map_err(|e| e.to_string())?;
    let chain = PathBuf::from(format!("{}{CHAIN_SUFFIX}", path.display()));
    if fs::symlink_metadata(&chain).is_ok() {
        fs::rename(&chain, format!("{}{CHAIN_SUFFIX}", saved.display())).map_err(|e| e.to_string())?;
    }
    let receipt = json!({"v": 1, "at": now, "cutoff_ts": now - days as f64 * DAY, "days": days,
        "old": [before.dev(), before.ino()], "new": [after.dev(), after.ino()], "bytes_dropped": cut, "bytes_kept": kept,
        "appended_bytes": tail, "trash": saved.to_string_lossy()});
    let text = serde_json::to_string_pretty(&receipt).unwrap_or_default();
    crate::atomic_write_bytes(&PathBuf::from(format!("{}{TRIM_RECEIPT}", path.display())), text.as_bytes()).map_err(|e| e.to_string())?;
    Ok(format!("trimmed {} -> {} ({} dropped, kept {})", path.display(),
                saved.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), human(cut), human(kept)))
}

/// Run the proxy-usage trim for the release-gc timer: applies (or reports), records the step in `.state/gcloop-rs.json`
/// where `fleet gc --status` reads it (step name `proxy-usage-trim`, shown `by fleetd-rs`), and posts the gc pass's one
/// FYI row to `gcloop.room` when it acted or failed, as the resident's pass does.
// writes: fleet's own
pub fn trim_proxy_usage_tick(global: &Path, state_root: &Path, now: f64, apply: bool) -> TrimOut {
    let settings = Settings::load(global);
    if !apply {
        return trim_proxy_usage(&settings, global, now, false);
    }
    let began = std::time::Instant::now();
    let mut out = trim_proxy_usage(&settings, global, now, true);
    let wall = (began.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    let state_dir = global.join(".state");
    let state_path = state_dir.join(crate::gc_loop::GCLOOP_RS_STATE_NAME);
    // A missing file is a first pass. One that is there and does not read holds the other steps' records, so it is named
    // and left alone, never written over.
    let prior = match fleetd_infra::fs::read_regular(&state_path) {
        Ok(bytes) => serde_json::from_slice::<Map<String, Value>>(&bytes).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::from_iter([("v".to_owned(), json!(1))])),
        Err(e) => Err(e.to_string()),
    };
    match prior {
        Err(why) => out.lines.push(format!("proxy-usage-trim: its step was not recorded: {} did not read ({why})", state_path.display())),
        Ok(mut doc) => {
            let mut steps = doc.get("steps").and_then(Value::as_object).cloned().unwrap_or_default();
            let last_acts: Vec<Value> = out.acts.iter().take(20).map(|(a, b)| json!([a, b])).collect();
            steps.insert("proxy-usage-trim".into(), json!({
                "ran_at": now, "last_pass": now, "ok": out.error.is_none(), "error": out.error,
                "acts": out.acts.len(), "cpu_s": 0.0, "wall_s": wall, "last_acts": last_acts,
            }));
            doc.insert("steps".into(), Value::Object(steps));
            doc.insert("last_pass".into(), json!(now));
            let text = fleetd_infra::pyjson::dumps_value(&Value::Object(doc), Some(1), true);
            let _ = crate::atomic_write_bytes(&state_path, text.as_bytes());
        }
    }
    if !out.acts.is_empty() || out.error.is_some() {
        let cd = settings.text("fleetd.chat_dir");
        let chat_dir = state_root.join(if cd.is_empty() { "chat" } else { &cd });
        let mut bit = format!("proxy-usage-trim {}", out.acts.len());
        if let Some(e) = &out.error { bit.push_str(&format!(" (failed: {})", e.chars().take(160).collect::<String>())); }
        let body = format!("[FYI] gc pass: {bit} — `fleet gc --status` has each step");
        let room = settings.text("gcloop.room");
        if let Err(e) = crate::post_machine(&chat_dir, state_root, &room, "worktree-gc", &body, None) {
            out.lines.push(format!("summary post failed: {e}"));
        }
    }
    out
}

// -- the table -------------------------------------------------------------------------------------------------------


type Finder = fn(&Ctx) -> Result<Vec<PathBuf>, Unprovable>;
type LockOf = fn(&Ctx, &Path) -> PathBuf;

pub struct Policy {
    pub stream: &'static str,
    pub cls: &'static str,
    pub act: &'static str,
    pub axis: &'static str,
    pub find: Finder,
    pub reproof: Option<Reproof>,
    pub lock: Option<LockOf>,
    pub immutable: bool,
    pub note: Option<&'static str>,
}

#[derive(Clone, Copy)]
pub enum Reproof {
    DeadCursor,
    SiblingLock,
    Orphan,
    Meld,
}

fn gitfacts(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let root = ctx.cache(&["gitfacts"]);
    Ok(kids(&root, |n| n.chars().count() == 2).into_iter().flat_map(|shard| listing(&shard).into_iter().map(move |n| shard.join(n))).collect())
}

fn keepalive(ctx: &Ctx) -> PathBuf {
    ctx.cache(&["keepalive-log.jsonl"])
}

fn keepalive_generations(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let live = keepalive(ctx);
    let base = live.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let dir = live.parent().map(Path::to_path_buf).unwrap_or_default();
    Ok(kids(&dir, |n| {
        n.strip_prefix(&format!("{base}.")).is_some_and(|t| {
            let t = t.strip_suffix('Z').unwrap_or(t);
            let b = t.as_bytes();
            b.len() == 15 && b[..8].iter().all(u8::is_ascii_digit) && b[8] == b'T' && b[9..].iter().all(u8::is_ascii_digit)
        })
    }))
}

fn drains(ctx: &Ctx) -> Result<Vec<PathBuf>, Unprovable> {
    let slug = format!("-{}", ctx.home.to_string_lossy().trim_matches('/').replace('/', "-"));
    let base = ctx.expand(ctx.setting("gcloop.claude_projects_dir").as_str().unwrap_or(""));
    Ok(kids(&base.join(slug).join("memory").join("archive"), |n| n.starts_with("drain-")))
}

fn topology(ctx: &Ctx, _p: &Path) -> PathBuf {
    ctx.chat_state("lock").join(TOPOLOGY_LOCK)
}

fn room_lock(ctx: &Ctx, path: &Path) -> PathBuf {
    if path.extension().is_some_and(|e| e == "lock") { path.to_path_buf() } else { topology(ctx, path) }
}

fn meld_lock(ctx: &Ctx, path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    ctx.chat_state("lock").join(format!("{}.lock", name.split(MELD_MARK).next().unwrap_or("")))
}

fn own(_ctx: &Ctx, path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn beside_lock(_ctx: &Ctx, path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.lock", path.display()))
}

const fn row(stream: &'static str, cls: &'static str, act: &'static str, axis: &'static str, find: Finder) -> Policy {
    Policy { stream, cls, act, axis, find, reproof: None, lock: None, immutable: false, note: None }
}

pub fn policies() -> Vec<Policy> {
    let note = |mut p: Policy, n: &'static str| { p.note = Some(n); p };
    vec![
        note(row("chat-adoption-remnants", "state", "report", "count", adoption_remnants),
             "a stopped flat-layout adopter's projection: legacy adoption residue, reported, never moved"),
        note(row("chat-flat-layout", "state", "report", "count", flat_layout),
             "flat cursors, locks and journals beside the rooms: legacy format residue, reported, never moved"),
        note(row("chat-flat-state", "state", "report", "count", flat_state),
             "flat scan rings and seen markers: legacy format residue, reported, never moved"),
        Policy { reproof: Some(Reproof::DeadCursor), lock: Some(topology),
                 note: Some("cursors of dead sessions, in another seat's DM lane, in a room whose log is gone, and of unrostered seats on rooms with no log; reaped under the cursor topology lock, each re-proven"),
                 ..row("chat-cursors", "exhaust", "prune", "count", dead_cursors) },
        row("chat-unpaired-cursors", "exhaust", "prune", "count", unpaired_session_cursors),
        note(row("chat-steer-latches", "exhaust", "prune", "count", dead_steer_latches),
             "once-per-context steer latches and refusal counts of dead sessions"),
        Policy { reproof: Some(Reproof::SiblingLock), lock: Some(own),
                 note: Some("per-cursor sibling flocks beside the rooms; each probed unheld before it moves"),
                 ..row("chat-cursor-locks", "exhaust", "prune", "count", sibling_locks) },
        Policy { reproof: Some(Reproof::Orphan), lock: Some(room_lock),
                 note: Some("locks and cursor journal of a room whose log is gone and that no cursor names; each lock unminted past 24h and probed unheld"),
                 ..row("chat-room-locks", "exhaust", "prune", "count", orphan_room_state) },
        Policy { reproof: Some(Reproof::Meld), lock: Some(meld_lock), note: Some("meld actor snapshots of a retired room whose log is gone"),
                 ..row("chat-meld-state", "exhaust", "prune", "count", meld_state) },
        row("inject-ledger", "exhaust", "rotate", "size", |c| Ok(one(c.state(&["inject-ledger.jsonl"])))),
        note(row("events", "state", "report", "size", |c| Ok(one(c.fab_state("events.jsonl")))),
             "live writer generation — owner rotation actuator required"),
        Policy { lock: Some(beside_lock), ..row("keepalive-log", "exhaust", "rotate", "size", |c| Ok(one(keepalive(c)))) },
        // proxy-usage is trimmed by `trim_proxy_usage_tick` from the release-gc timer, never by the resident retention step.
        note(row("native-usage-history", "state", "report", "size", |c| Ok(one(c.cache(&["native-usage-history.jsonl"])))),
             "live writer generation — owner rotation actuator required"),
        note(row("mints", "state", "report", "size", |c| Ok(one(c.cache(&["mints.jsonl"])))),
             "live writer generation — owner rotation actuator required"),
        Policy { immutable: true, ..row("rotated-generations", "exhaust", "prune", "age", keepalive_generations) },
        row("inject-seen", "exhaust", "prune", "age", |c| Ok(kids(&c.state(&["inject-seen"]), |_| true))),
        note(row("reflex-state", "state", "report", "age", |c| Ok(kids(&c.state(&["reflex-state"]), |_| true))),
             "mixed canonical todos + promoted-trash/residual authored bytes + derived recorder state — owner must separate exhaust first"),
        Policy { lock: Some(beside_lock),
                 ..row("store-cache", "exhaust", "prune", "age", |c| Ok(kids(&c.cache(&[]), |n| n.starts_with("store-cache-") && n.ends_with(".json")))) },
        row("gitfacts", "exhaust", "prune", "count", gitfacts),
        note(row("config-backups", "archive", "report", "age", |c| Ok(kids(&c.cache(&["config-backups"]), |_| true))),
             "authored-byte undo snapshots — owner reaps, never gc"),
        note(row("attest-queue", "source", "report", "size", |c| Ok(one(c.fab_state("attest-queue.jsonl")))),
             "pending attestations — fleet premise --retry-queue drains it"),
        note(row("coinages", "state", "report", "size", |c| Ok(one(c.state(&["coinages.json"])))),
             "self-bounding (COINAGE_CAP) — over budget means the cap broke"),
        note(row("prompt-census", "state", "report", "size", |c| Ok(one(c.state(&["prompt-census.json"])))),
             "self-bounding (promptcensus.CAP forms, WINDOW turns) — over budget means the bound broke"),
        note(row("drift-snapshots", "state", "report", "count", |c| Ok(kids(&c.state(&[]), |n| n.starts_with("drift-snapshot")))),
             "live diff baselines, one per scope"),
        note(row("skills-trash", "archive", "report", "age", |c| Ok(kids(&c.cache(&["skills-trash"]), |_| true))),
             "only copy of trashed skills (archive-not-delete law) — owner reaps"),
        note(row("drain-archives", "archive", "report", "age", drains), "authored raw originals — owner reaps, never gc"),
    ]
}

fn owner_bound(p: &Policy) -> bool {
    p.lock.is_some() || p.immutable
}

/// One measured row of the table.
pub struct Row<'p> {
    pub policy: &'p Policy,
    pub note: String,
    pub budget: String,
    pub used: String,
    pub victims: Vec<PathBuf>,
    pub bytes: u64,
    pub over: bool,
    pub claims: HashMap<PathBuf, (u64, u64, u32)>,
    pub protected: Vec<PathBuf>,
    pub error: Option<String>,
}

fn reapable(r: &Row) -> bool {
    r.over && r.policy.cls == "exhaust" && r.error.is_none()
}

pub fn fences(settings: &Settings) -> Vec<PathBuf> {
    crate::prune::fences(Some(settings.words("gc.protected_paths").as_slice()))
}

pub fn protected_refusal(path: &Path, fences: &[PathBuf]) -> Option<String> {
    crate::prune::is_protected(path, fences).then(|| format!("PROTECTED {} (gc.protected_paths)", path.display()))
}

/// The table measured: one row per stream, fail-open per stream.
pub fn scan<'p>(ctx: &Ctx, policies: &'p [Policy]) -> Vec<Row<'p>> {
    let fences = fences(ctx.settings);
    policies.iter().map(|p| {
        let mut row = Row { policy: p, note: p.note.unwrap_or("owner actuator unavailable").to_string(), budget: String::new(),
                            used: String::new(), victims: Vec::new(), bytes: 0, over: false, claims: HashMap::new(),
                            protected: Vec::new(), error: None };
        let got = (|| -> Result<(), String> {
            let found = (p.find)(ctx)?;
            if owner_bound(p) {
                for path in &found {
                    if fs::symlink_metadata(path).is_ok() {
                        row.claims.insert(path.clone(), identity(path).map_err(|e| e.to_string())?);
                    }
                }
            }
            let (words, used, mut victims, size) = measure(ctx, p, &found)?;
            let kept: Vec<PathBuf> = victims.iter().filter(|v| crate::prune::is_protected(v, &fences)).cloned().collect();
            if !kept.is_empty() {
                victims.retain(|v| !kept.contains(v));
                let said: Vec<String> = kept.iter().map(|v| protected_refusal(v, &fences).unwrap_or_else(|| v.display().to_string())).collect();
                row.note = if row.note.is_empty() { said.join(", ") } else { format!("{}; {}", row.note, said.join(", ")) };
                row.protected = kept.clone();
            }
            row.budget = words;
            row.used = used;
            if !victims.is_empty() || !kept.is_empty() {
                row.over = true;
                row.victims = victims;
                row.bytes = size;
            }
            Ok(())
        })();
        if let Err(e) = got {
            row.error = Some(e);
        }
        row
    }).collect()
}

/// Read `{room: through}` from `retired-rooms.json`; unreadable or absent names none.
fn read_retired_index(path: &Path) -> BTreeMap<String, Value> {
    let raw = read_json(path);
    raw.as_ref().and_then(|r| r.get("rooms")).and_then(Value::as_object).map(|rooms| {
        rooms.iter().filter_map(|(r, e)| e.as_object().map(|e| (r.clone(), e.get("through").cloned().unwrap_or(Value::Null)))).collect()
    }).unwrap_or_default()
}

type FileStamp = fleetd_infra::filecache::FileStamp;
/// A directory's identity & mtime stamp: `(dev, ino, mtime, mtime_nsec)`. Left as its own shape on
/// purpose — it stamps a directory (a different object than a file) and reads no `len`/`ctime`.
type DirStamp = (u64, u64, i64, i64);
type RetiredMap = std::sync::Arc<BTreeMap<String, Value>>;
type RetiredCache = (Option<FileStamp>, RetiredMap);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    fs::metadata(path).ok().map(|m| fleetd_infra::filecache::FileStamp::from_meta(&m))
}

fn dir_stamp(path: &Path) -> Option<DirStamp> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino(), m.mtime(), m.mtime_nsec()))
}

/// A row's per-victim re-proof, built once at its first victim.
struct Still<'c, 'a> {
    kind: Reproof,
    ctx: &'c Ctx<'a>,
    live: RefCell<Option<Result<Live, String>>>,
    retired: RefCell<Option<RetiredCache>>,
    cursor_rooms: RefCell<Option<(DirStamp, BTreeSet<String>)>>,
}

impl<'c, 'a> Still<'c, 'a> {
    fn new(kind: Reproof, ctx: &'c Ctx<'a>) -> Self {
        Self { kind, ctx, live: RefCell::new(None), retired: RefCell::new(None), cursor_rooms: RefCell::new(None) }
    }

    fn fresh(&self) -> Ctx<'_> {
        self.ctx.fresh()
    }

    fn live(&self) -> Result<Live, String> {
        if self.live.borrow().is_none() {
            *self.live.borrow_mut() = Some((self.ctx.liveness)());
        }
        self.live.borrow().clone().unwrap_or_else(|| Err("unread".into()))
    }

    /// Re-verify `retired-rooms.json` by metadata stamp; re-read only when its `(dev, ino, mtime, mtime_nsec, len)` changes.
    fn retired_fresh(&self) -> std::sync::Arc<BTreeMap<String, Value>> {
        let path = self.ctx.journal_dir().join(RETIRED_INDEX);
        let stamp = file_stamp(&path);
        if let Some((prev, map)) = self.retired.borrow().as_ref() {
            if *prev == stamp {
                return std::sync::Arc::clone(map);
            }
        }
        let map = std::sync::Arc::new(read_retired_index(&path));
        *self.retired.borrow_mut() = Some((stamp, std::sync::Arc::clone(&map)));
        map
    }

    /// Re-verify `chat/state/cursor` room set by directory mtime stamp; re-list only when the directory changes.
    fn cursor_rooms_fresh(&self, dir: &Path) -> BTreeSet<String> {
        let stamp = dir_stamp(dir);
        if let Some(s) = stamp {
            if let Some((prev, rooms)) = self.cursor_rooms.borrow().as_ref() {
                if *prev == s {
                    return rooms.clone();
                }
            }
        }
        let rooms: BTreeSet<String> = listing(dir).iter().filter_map(|n| parse_cursor_name(dir, n)).map(|c| c.room).collect();
        if let Some(s) = stamp {
            *self.cursor_rooms.borrow_mut() = Some((s, rooms.clone()));
        }
        rooms
    }

    fn check(&self, path: &Path) -> bool {
        match self.kind {
            Reproof::SiblingLock => is_sibling_lock(path),
            Reproof::DeadCursor => {
                let name = path.to_string_lossy();
                if name.ends_with(".lock") || name.ends_with(".tmp") {
                    return false;
                }
                let Some(cur) = parse_cursor_path(path) else { return false };
                let ctx = self.fresh();
                *ctx.live.borrow_mut() = Some(self.live());
                if ctx.room_absent(&cur.room) {
                    *ctx.retired.borrow_mut() = Some(self.retired_fresh());
                }
                match ctx.live() {
                    Ok(live) => cursor_dead(&ctx, &cur, &live.sid8, &RefCell::new(None)),
                    Err(_) => false,
                }
            }
            Reproof::Orphan => {
                let ctx = self.fresh();
                let dir = ctx.chat_state("cursor");
                let named = || self.cursor_rooms_fresh(&dir);
                orphan_verdict(&ctx, path, None, &named, &RefCell::new(None), &RefCell::new(None))
            }
            Reproof::Meld => {
                if !regular(path) {
                    return false;
                }
                let ctx = self.fresh();
                *ctx.retired.borrow_mut() = Some(self.retired_fresh());
                meld_over(&ctx, path)
            }
        }
    }
}

fn still_victim(ctx: &Ctx, row: &Row, still: &Option<Still>, path: &Path) -> bool {
    let Some(claim) = row.claims.get(path) else { return false };
    let Ok(current) = identity(path) else { return false };
    if current != *claim || claim.2 != S_IFREG {
        return false;
    }
    if let Some(s) = still {
        return budget(ctx, row.policy).map(|b| b.1 == 0).unwrap_or(false) && s.check(path);
    }
    let fresh = ctx.fresh();
    let Ok(found) = (row.policy.find)(&fresh) else { return false };
    if !found.iter().any(|f| f == path) {
        return false;
    }
    measure(ctx, row.policy, &found).map(|m| m.2.iter().any(|v| v == path)).unwrap_or(false)
}

pub struct Trash {
    pub base: PathBuf,
    pub rel: PathBuf,
    pub root: PathBuf,
    pub fences: Vec<PathBuf>,
    pub mount_dir: Option<String>,
    pub copy_out: Vec<String>,
    table: Option<Vec<(String, String)>>,
    now_s: i64,
    moved_sizes: std::collections::BTreeMap<PathBuf, (u64, u64)>,
}

/// Move-time size manifest written inside `<trash>/gcloop/<stamp>/`.
pub const SIZE_MANIFEST_NAME: &str = ".trash-size.json";

impl Trash {
    pub fn new(root: PathBuf, now: f64, fences: Vec<PathBuf>, mount_dir: Option<String>, copy_out: Vec<String>) -> Trash {
        let rel = PathBuf::from("gcloop").join(stamp_of(now));
        Trash { root: root.join(&rel), base: root, rel, fences, mount_dir, copy_out, table: None, now_s: now.floor() as i64, moved_sizes: std::collections::BTreeMap::new() }
    }

    /// The trash `gcloop.trash_dir` names for a pass at `now`, with gcmounts' settings.
    pub fn of(settings: &Settings, now: f64) -> Trash {
        let (mount_dir, copy_out) = mount_settings(settings);
        Trash::new(expand_user(&settings.text("gcloop.trash_dir")), now, fences(settings), mount_dir, copy_out)
    }

    pub fn root_for(&mut self, path: &Path) -> PathBuf {
        let Some(mount_dir) = self.mount_dir.clone() else { return self.root.clone() };
        if self.table.is_none() {
            self.table = Some(mounts().unwrap_or_default());
        }
        let base = trash_base(path, &self.base, &mount_dir, &self.copy_out, self.table.as_deref().unwrap_or(&[]));
        if base != self.base {
            let _ = register(&self.base, &base);
        }
        base.join(&self.rel)
    }

    /// The destination `put` would move `path` to, without moving anything.
    pub fn place(&mut self, path: &Path, stream: &str) -> Result<PathBuf, String> {
        if let Some(said) = protected_refusal(path, &self.fences) {
            return Err(said);
        }
        let dir = self.root_for(path).join(stream);
        create_dir_0700(&dir).map_err(|e| e.to_string())?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut dest = dir.join(&name);
        let mut n = 1;
        while fs::symlink_metadata(&dest).is_ok() {
            n += 1;
            dest = dir.join(format!("{name}.{n}"));
        }
        Ok(dest)
    }

    /// A rename on one filesystem, else a copy then an unlink of the source on EXDEV.
    // writes: ~/.trash, for fleet's own old files; shipped gcloop.trash_dir
    pub fn moved(&self, path: &Path, dest: &Path) -> io::Result<PathBuf> {
        match fs::rename(path, dest) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(18) => {
                let md = fs::symlink_metadata(path)?;
                if md.is_dir() {
                    copy_tree(path, dest)?;
                    fs::remove_dir_all(path)?;
                } else {
                    if md.file_type().is_symlink() {
                        std::os::unix::fs::symlink(fs::read_link(path)?, dest)?;
                    } else {
                        fs::copy(path, dest)?;
                        let _ = fs::set_permissions(dest, md.permissions());
                    }
                    fs::remove_file(path)?;
                }
            }
            Err(e) => return Err(e),
        }
        Ok(dest.to_path_buf())
    }

    pub fn put(&mut self, path: &Path, stream: &str) -> Result<PathBuf, PutError> {
        let dest = self.place(path, stream).map_err(PutError::Protected)?;
        let out = self.moved(path, &dest).map_err(PutError::Io)?;
        self.record_moved(&out);
        Ok(out)
    }

    /// Account one moved destination in its stamp directory's move-time manifest (`<stamp>/.trash-size.json`).
    fn record_moved(&mut self, dest: &Path) {
        let Some(stamp_dir) = dest.parent().and_then(Path::parent) else { return };
        let (bytes, nodes) = fleetd_tasks::workgc::tree_stats(dest);
        let entry = self.moved_sizes.entry(stamp_dir.to_path_buf()).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(bytes);
        entry.1 = entry.1.saturating_add(nodes);
    }

    /// Flush accumulated move-time sizes to `<stamp>/.trash-size.json` (best-effort atomic merge).
    // writes: fleet's own
    fn flush_manifests(&mut self) {
        let pending = std::mem::take(&mut self.moved_sizes);
        for (stamp_dir, (add_bytes, add_nodes)) in pending {
            let path = stamp_dir.join(SIZE_MANIFEST_NAME);
            let (prev_bytes, prev_nodes) = fleetd_infra::fs::read_no_follow(&path, 64 << 10, false)
                .ok()
                .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
                .map(|v| (v.get("bytes").and_then(Value::as_u64).unwrap_or(0), v.get("nodes").and_then(Value::as_u64).unwrap_or(0)))
                .unwrap_or((0, 0));
            let doc = json!({
                "bytes": prev_bytes.saturating_add(add_bytes),
                "nodes": prev_nodes.saturating_add(add_nodes),
                "sized_at": self.now_s,
            });
            let _ = crate::atomic_write_bytes(&path, doc.to_string().as_bytes());
        }
    }
}

impl Drop for Trash {
    fn drop(&mut self) {
        self.flush_manifests();
    }
}

#[derive(Debug)]
pub enum PutError {
    Protected(String),
    Io(io::Error),
}

impl std::fmt::Display for PutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PutError::Protected(s) => f.write_str(s),
            PutError::Io(e) => f.write_str(&crate::py_os_error(e, None)),
        }
    }
}

// writes: ~/.trash, for fleet's own old files; shipped gcloop.trash_dir
fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let (s, d) = (e.path(), dst.join(e.file_name()));
        let t = e.file_type()?;
        if t.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&s)?, &d)?;
        } else if t.is_dir() {
            copy_tree(&s, &d)?;
        } else {
            fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

pub fn create_dir_0700(dir: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

use std::os::unix::fs::DirBuilderExt;

/// `%Y%m%dT%H%M%SZ` of `now` (UTC, whole seconds).
pub fn stamp_of(now: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(now.floor() as i64, 0).map(|t| {
        let iso = t.format_utc_seconds();
        format!("{}{}{}T{}{}{}Z", &iso[0..4], &iso[5..7], &iso[8..10], &iso[11..13], &iso[14..16], &iso[17..19])
    }).unwrap_or_default()
}

// -- gcmounts ---------------------------------------------------------------------------------------------------------

/// (mount dir name, copy-out fstypes) from the settings; an unusable name turns per-mount trash off.
pub fn mount_settings(settings: &Settings) -> (Option<String>, Vec<String>) {
    let name = settings.text("trash.mount_dir").trim().to_string();
    let copy_out = settings.words("trash.copy_out_fstypes");
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return (None, copy_out);
    }
    (Some(name), copy_out)
}

fn under(path: &str, base: &str) -> bool {
    path == base || path.starts_with(&format!("{}/", base.trim_end_matches('/')))
}

fn unescape(field: &str) -> String {
    let b = field.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            out.push(u8::from_str_radix(&field[i + 1..i + 4], 8).unwrap_or(b'?'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// [(mount point, fstype)] of this process's mount table, or None when it cannot be read.
pub fn mounts() -> Option<Vec<(String, String)>> {
    let bytes = fleetd_infra::fs::read_regular(Path::new("/proc/self/mountinfo")).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let mut out = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split(' ').collect();
        if parts.len() < 5 {
            continue;
        }
        let Some(sep) = parts.iter().skip(5).position(|p| *p == "-").map(|i| i + 5) else { continue };
        let fstype = parts.get(sep + 1).copied().unwrap_or("");
        out.push((unescape(parts[4]), fstype.to_string()));
    }
    (!out.is_empty()).then_some(out)
}

fn realpath(p: &Path) -> String {
    crate::prune::lenient_realpath(p).to_string_lossy().into_owned()
}

fn mount_of(path: &Path, table: &[(String, String)]) -> Option<(String, String)> {
    let real = realpath(path);
    let mut best: Option<(String, String)> = None;
    for (point, fs) in table {
        if under(&real, point) && best.as_ref().is_none_or(|b| point.len() > b.0.len()) {
            best = Some((point.clone(), fs.clone()));
        }
    }
    best
}

fn access_wx(path: &Path) -> bool {
    fs::metadata(path).map(|m| {
        let uid = fleetd_infra::peer::effective_uid();
        let mode = m.mode();
        if uid == 0 { true } else if m.uid() == uid { mode & 0o300 == 0o300 } else { mode & 0o003 == 0o003 }
    }).unwrap_or(false)
}

/// The trash base a victim moves into: a per-mount trash on its own mount, else `configured`.
pub fn trash_base(victim: &Path, configured: &Path, mount_dir: &str, copy_out: &[String], table: &[(String, String)]) -> PathBuf {
    if table.is_empty() {
        return configured.to_path_buf();
    }
    let parent = victim.parent().unwrap_or(victim);
    let Some(holder) = mount_of(parent, table) else { return configured.to_path_buf() };
    if copy_out.contains(&holder.1) {
        return configured.to_path_buf();
    }
    if mount_of(configured, table).is_some_and(|h| h.0 == holder.0) {
        return configured.to_path_buf();
    }
    let candidate = Path::new(&holder.0).join(mount_dir);
    if table.iter().any(|(p, _)| Path::new(p) == candidate) {
        return configured.to_path_buf();
    }
    match fs::symlink_metadata(&candidate) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if access_wx(Path::new(&holder.0)) { candidate } else { configured.to_path_buf() }
        }
        Err(_) => configured.to_path_buf(),
        Ok(md) if md.is_dir() && md.uid() == fleetd_infra::peer::effective_uid() && access_wx(&candidate) => candidate,
        Ok(_) => configured.to_path_buf(),
    }
}

/// Record a per-mount trash in the configured trash's registry, so the reap finds it.
// writes: fleet's own
pub fn register(configured: &Path, trash: &Path) -> io::Result<()> {
    create_dir_0700(configured)?;
    let name = trash.to_string_lossy().into_owned();
    if registered_names_checked(configured)?.contains(&name) {
        return Ok(());
    }
    let mut f = fleetd_infra::fs::open_no_follow(&configured.join(MOUNT_REGISTRY), OpenOptions::new().append(true).create(true), false)?;
    writeln!(f, "{name}")
}

fn registered_names_checked(configured: &Path) -> io::Result<Vec<String>> {
    let bytes = match fleetd_infra::fs::read_regular(&configured.join(MOUNT_REGISTRY)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let text = String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(text.lines().map(str::trim).filter(|n| n.starts_with('/')).map(str::to_string).collect::<BTreeSet<_>>().into_iter().collect())
}

fn registered_names(configured: &Path) -> Vec<String> { registered_names_checked(configured).unwrap_or_default() }

/// The per-mount trashes the registry under `configured` names, each still <a mount point>/<mount_dir>, this user's own
/// real directory.
pub fn registered(configured: &Path, mount_dir: Option<&str>, table: &[(String, String)]) -> Vec<PathBuf> {
    let Some(mount_dir) = mount_dir else { return Vec::new() };
    let points: BTreeSet<&str> = table.iter().map(|(p, _)| p.as_str()).collect();
    registered_names(configured).into_iter().filter_map(|name| {
        let p = PathBuf::from(&name);
        let parent = p.parent().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
        if p.file_name().is_none_or(|n| n != mount_dir) || !points.contains(parent.as_str()) {
            return None;
        }
        let md = fs::symlink_metadata(&p).ok()?;
        (md.is_dir() && md.uid() == fleetd_infra::peer::effective_uid() && realpath(&p) == name).then_some(p)
    }).collect()
}

// -- reap and run -----------------------------------------------------------------------------------------------------

/// What one victim's owner lock holds while it is re-proven and moved: a lock that is its own victim is opened without
/// creating it, any other is minted; both are probed non-blocking, so a lock anybody holds is SKIPPED.
fn take_lock(path: &Path, victim: &Path) -> io::Result<fleetd_infra::fs::LockGuard> {
    let got = if path == victim { fleetd_infra::fs::LockGuard::try_existing(victim) } else { fleetd_infra::fs::LockGuard::try_exclusive(path) };
    got.map_err(|e| if e.kind() == io::ErrorKind::WouldBlock { io::Error::from_raw_os_error(11) } else { e })
}

/// Enforce one row -> (lines, items, bytes, acts).
// writes: ~/.trash, for fleet's own old files; shipped gcloop.trash_dir
fn reap(ctx: &Ctx, row: &Row, trash: &mut Trash, stamp: &str) -> (Vec<String>, usize, u64, Vec<(String, String)>) {
    let (mut lines, mut acts, mut items, mut reaped) = (Vec::new(), Vec::new(), 0usize, 0u64);
    let p = row.policy;
    let mut still: Option<Still> = None;
    for victim in &row.victims {
        let got = (|| -> Result<Option<(String, u64, &'static str)>, String> {
            let mut _lock = None;
            if owner_bound(p) {
                if let Some(lock_of) = p.lock {
                    let at = lock_of(ctx, victim);
                    _lock = Some(take_lock(&at, victim).map_err(|e| crate::py_os_error(&e, None))?);
                }
                if still.is_none() {
                    still = p.reproof.map(|kind| Still::new(kind, ctx));
                }
                if !still_victim(ctx, row, &still, victim) {
                    return Ok(None);
                }
            }
            match p.act {
                "trim" => {
                    let (line, n) = trim(ctx, victim, p, trash, stamp)?;
                    Ok(Some((line, n, "trim")))
                }
                "rotate" => {
                    let n = size_of(victim);
                    let dst = PathBuf::from(format!("{}.{stamp}", victim.display()));
                    if fs::symlink_metadata(&dst).is_ok() {
                        return Err("rotation generation already exists".into());
                    }
                    fs::rename(victim, &dst).map_err(|e| crate::py_os_error(&e, Some(&victim.to_string_lossy())))?;
                    Ok(Some((format!("rotated {} -> {}", victim.display(), dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()), n, "rotate")))
                }
                _ => {
                    let n = size_of(victim);
                    match trash.put(victim, p.stream) {
                        Ok(dest) => Ok(Some((format!("moved {} -> {}", victim.display(), dest.display()), n, "move"))),
                        Err(PutError::Protected(s)) => Err(format!("\u{0}{s}")),
                        Err(e) => Err(e.to_string()),
                    }
                }
            }
        })();
        match got {
            Ok(None) => lines.push(skipped(victim, "no longer owner-eligible or over budget")),
            Ok(Some((line, n, verb))) => {
                lines.push(line);
                acts.push((verb.to_string(), victim.to_string_lossy().into_owned()));
                items += 1;
                reaped += n;
            }
            Err(e) => match e.strip_prefix('\u{0}') {
                Some(protected) => lines.push(protected.to_string()),
                None => lines.push(skipped(victim, &e)),
            },
        }
    }
    (lines, items, reaped, acts)
}

#[derive(Default, Debug)]
pub struct RunOut {
    pub lines: Vec<String>,
    pub acts: Vec<(String, String)>,
    pub would: Vec<(String, String)>,
    pub errors: usize,
    /// (stream, why) for each stream that did not read; the others were still judged.
    pub failed: Vec<(String, String)>,
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

pub fn run(ctx: &Ctx, trash: &mut Trash, apply: bool) -> RunOut {
    let table = policies();
    let rows = scan(ctx, &table);
    let mut lines = vec![format!("fleet gc — declared retention over the derived exhaust ({})", if apply { "APPLYING" } else { "dry-run" })];
    let loud: Vec<&Row> = rows.iter().filter(|r| r.over || r.error.is_some()).collect();
    let w = loud.iter().map(|r| r.policy.stream.chars().count()).max().unwrap_or(0);
    let mut out = RunOut::default();
    let (mut reaped, mut bytes, mut skipped_n, mut report_over) = (0usize, 0u64, 0usize, 0usize);
    let stamp = stamp_of(ctx.now);
    let fences = fences(ctx.settings);
    for r in &loud {
        let stream = format!("{:<w$}", r.policy.stream);
        if let Some(e) = &r.error {
            out.errors += 1;
            out.failed.push((r.policy.stream.to_string(), e.clone()));
            lines.push(format!("  ERR   {stream}  {e}"));
            continue;
        }
        let head = format!("  OVER  {stream}  {:<7} {:<11} {}", r.policy.cls, r.budget, r.used);
        if !reapable(r) {
            report_over += 1;
            lines.push(format!("{head}  report-only: {}", r.note));
            continue;
        }
        if r.victims.is_empty() {
            lines.push(head);
            for v in &r.protected {
                lines.push(format!("        {}", protected_refusal(v, &fences).unwrap_or_default()));
            }
            skipped_n += r.protected.len();
            continue;
        }
        if !apply {
            let verb = if matches!(r.policy.act, "rotate" | "trim") { r.policy.act } else { "move" };
            out.would.extend(r.victims.iter().map(|v| (verb.to_string(), v.to_string_lossy().into_owned())));
            lines.push(format!("{head}  would {} {} item{}", r.policy.act, r.victims.len(), plural(r.victims.len())));
            continue;
        }
        lines.push(head);
        let (got, items, n, acts) = reap(ctx, r, trash, &stamp);
        lines.extend(got.into_iter().map(|l| format!("        {l}")));
        out.acts.extend(acts);
        reaped += items;
        bytes += n;
        skipped_n += r.victims.len() - items;
    }
    let fine: Vec<&str> = rows.iter().filter(|r| !r.over && r.error.is_none()).map(|r| r.policy.stream).collect();
    if !fine.is_empty() {
        lines.push(format!("  in budget: {} ({}/{} streams)", fine.join(", "), fine.len(), rows.len()));
    }
    // The proxy-usage ledger is trimmed by the release-gc timer, not this retention step. It is named apart as
    // timer-managed, never counted among the measured retention streams this step did not judge.
    if fleetd_infra::ledger_resume::has_ledger(&ctx.global_dir.join(PROXY_LEDGER)) {
        lines.push("  timer-managed: proxy-usage (trimmed by the release-gc timer: `fleetd tick release door gc --scheduled`; not measured by this step)".to_owned());
    }
    if apply {
        lines.push(format!("fleet gc: moved {reaped} item{} ({}) to the trash; {skipped_n} skipped; {report_over} report-only over budget; {} stream error{}",
                           plural(reaped), human(bytes), out.errors, plural(out.errors)));
    } else {
        lines.push(format!("fleet gc: {} item{} would move; {report_over} report-only over budget; {} stream error{} — nothing touched",
                           out.would.len(), plural(out.would.len()), out.errors, plural(out.errors)));
    }
    out.lines = lines;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_open_cure_in_flight_fails_closed_on_symlink() {
        let suffix = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-hk-inflight-sym-{suffix}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        let real = dir.join("txn.json");
        let link = dir.join("txn-link.json");
        fs::write(&real, "{\"state\":\"committed\"}\n").expect("write committed txn");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");
        assert!(!in_flight(&real), "regular committed journal is not in-flight");
        assert!(in_flight(&link), "symlinked journal must fail closed as in-flight");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fail_open_cure_read_json_and_register_refuse_symlinks() {
        let suffix = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-hk-retain-sym-{suffix}"));
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.json");
        fs::write(&real, r#"{"ok": true}"#).unwrap();
        assert!(read_json(&real).is_some());
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_json(&link).is_none(), "read_json must refuse symlink");

        let trash_ok = dir.join("trash-ok");
        let mount_a = dir.join("mount-a-trash");
        register(&trash_ok, &mount_a).expect("missing mount registry creates and records");
        let reg_text = fs::read_to_string(trash_ok.join(MOUNT_REGISTRY)).unwrap();
        assert!(reg_text.contains(&mount_a.to_string_lossy().into_owned()));

        let trash_sym = dir.join("trash-sym");
        fs::create_dir_all(&trash_sym).unwrap();
        let decoy = dir.join("decoy-reg");
        fs::write(&decoy, "").unwrap();
        std::os::unix::fs::symlink(&decoy, trash_sym.join(MOUNT_REGISTRY)).unwrap();
        assert!(register(&trash_sym, &mount_a).is_err(), "register must fail closed on symlinked registry");
        assert!(fs::read_to_string(&decoy).unwrap().is_empty(), "decoy target must remain untouched");
        let _ = fs::remove_dir_all(&dir);
    }
}
