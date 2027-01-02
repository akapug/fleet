//! The map index's five folds: files (journals, docs), rooms (chat), tasks and commits.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use fleetd_infra::crypto::sha256;
use serde_json::Value as JsonValue;

use super::words::Words;
use super::wordindex::{words_blob_bytes, words_blob_str, row_words, Row as ChatWordRow};
use super::{
    expanduser, now_epoch_f64, now_ns, pk_slug, read_bounded, relock, short_path,
    MapTasks, OPEN_STATUSES, MAX_FILE_READ_BYTES, MAX_PROC_OUTPUT_BYTES, GIT_TIMEOUT_S, TRUNKS, REF_FILES,
    StatSig, TaskUnion, TaskValue,
};

// ---------------------------------------------------------------- Fold 1 & 2: Files (journals & docs)

#[derive(Clone)]
pub(super) struct FileMeta {
    pub(super) sig: StatSig,
    /// When this process (or the one that kept it) read the body, for [`StatSig::racy`].
    pub(super) seen_ns: i64,
    pub(super) slot: usize,
}

impl FileMeta {
    pub(super) fn mtime_ns(&self) -> i128 {
        i128::from(self.sig.mtime_ns)
    }
}

pub(super) struct FilesState {
    pub(super) docs: HashMap<String, FileMeta>,
    pub(super) pos: HashMap<String, usize>,
    pub(super) order: Vec<String>,
    pub(super) missing: Vec<String>,
}

pub(super) struct FilesFold {
    pub(super) depth1: bool,
    pub(super) words: Words<String>,
    pub(super) state: Mutex<FilesState>,
    /// Source bodies this fold has read since it was made (the restart bench's count).
    pub(super) reads: AtomicU64,
}

impl FilesFold {
    /// Hold nothing, as when made; the count of its reads goes on.
    pub(super) fn let_go(&self) {
        *relock(&self.state) = Self::new(self.depth1).state.into_inner().unwrap_or_else(|e| e.into_inner());
        self.words.let_go();
    }

    pub(super) fn new(depth1: bool) -> Self {
        Self {
            depth1,
            words: Words::new(),
            state: Mutex::new(FilesState {
                docs: HashMap::new(),
                pos: HashMap::new(),
                order: Vec::new(),
                missing: Vec::new(),
            }),
            reads: AtomicU64::new(0),
        }
    }

    pub(super) fn walk(&self, root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        if self.depth1 {
            if let Ok(entries) = fs::read_dir(root) {
                let mut names: Vec<String> = entries
                    .filter_map(Result::ok)
                    .filter_map(|e| {
                        // The entry's own type (never a link's target): a link named *.md is no journal file.
                        if !e.file_type().ok()?.is_file() {
                            return None;
                        }
                        let name = e.file_name().to_str()?.to_string();
                        if name.ends_with(".md") {
                            Some(root.join(name).to_string_lossy().into_owned())
                        } else {
                            None
                        }
                    })
                    .collect();
                names.sort();
                out.extend(names);
            }
            return out;
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut subdirs = Vec::new();
            let mut files = Vec::new();
            for entry in entries.filter_map(Result::ok) {
                let p = entry.path();
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        subdirs.push(p);
                    } else if ft.is_file()
                        && p.extension().and_then(|s| s.to_str()) == Some("md")
                    {
                        files.push(p.to_string_lossy().into_owned());
                    }
                }
            }
            files.sort();
            subdirs.sort();
            out.extend(files);
            for d in subdirs.into_iter().rev() {
                stack.push(d);
            }
        }
        out
    }

    pub(super) fn refresh(&self, roots: &[String]) -> Result<(), String> {
        let mut seen = HashSet::new();
        let mut missing = Vec::new();
        let mut order = Vec::new();

        // Snapshot existing doc metadata so we don't hold state lock during disk I/O.
        let existing: HashMap<String, FileMeta> = relock(&self.state).docs.clone();
        let mut updated: HashMap<String, FileMeta> = existing.clone();

        for root in roots {
            let rpath = Path::new(root);
            if !rpath.is_dir() {
                missing.push(root.clone());
                continue;
            }
            for path in self.walk(rpath) {
                // No-follow: a file replaced by a link since the walk is skipped, never read through.
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.file_type().is_file() {
                    continue;
                }
                let sig = StatSig::of(&meta);
                seen.insert(path.clone());
                order.push(path.clone());
                if updated.get(&path).is_some_and(|held| held.sig == sig) {
                    continue;
                }
                let seen_ns = now_ns();
                self.reads.fetch_add(1, Ordering::Relaxed);
                let Ok(data) = read_bounded(Path::new(&path), MAX_FILE_READ_BYTES) else {
                    continue;
                };
                let blob = words_blob_bytes(&data);
                let old_slot = updated.get(&path).map(|m| m.slot);
                let slot = self.words.add(path.clone(), &blob)?;
                self.words.drop_slot(old_slot);
                updated.insert(path, FileMeta { sig, seen_ns, slot });
            }
        }

        let gone: Vec<String> = updated
            .keys()
            .filter(|k| !seen.contains(*k))
            .cloned()
            .collect();
        for g in gone {
            if let Some(m) = updated.remove(&g) {
                self.words.drop_slot(Some(m.slot));
            }
        }
        self.words.publish();

        let pos: HashMap<String, usize> = order
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), i))
            .collect();
        let mut guard = relock(&self.state);
        guard.docs = updated;
        guard.pos = pos;
        guard.order = order;
        guard.missing = missing;
        Ok(())
    }
}

// ---------------------------------------------------------------- Fold 3: Rooms (chat)

/// Where a held entry's words came from: read in this process, or read back from the keep and not yet held to its
/// proof (a racy one never stands on its signature alone).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kept {
    No,
    Clean,
    Racy,
}

#[derive(Clone)]
pub(super) struct RoomHeld {
    /// The room's stat signature when its rows were last read (`size` below is what was read: whole rows only).
    pub(super) sig: StatSig,
    pub(super) seen_ns: i64,
    pub(super) kept: Kept,
    pub(super) size: u64,
    pub(super) rows: usize,
    pub(super) last: Vec<u8>,
    pub(super) slots: Vec<usize>,
}

impl RoomHeld {
    fn empty(sig: StatSig) -> Self {
        Self {
            sig,
            seen_ns: 0,
            kept: Kept::No,
            size: 0,
            rows: 0,
            last: Vec::new(),
            slots: Vec::new(),
        }
    }
}

/// What a room read back from the keep may stand on.
#[derive(PartialEq, Eq)]
pub(super) enum RoomProof {
    /// Its full signature is the one kept, and it was not racy: every held row stands.
    Unchanged,
    /// Same file, grown since, and the held last row still ends where the kept size says: the chat writer's append
    /// (a rewrite renames over, a new inode). Only the new rows are read.
    Appended,
    /// Anything else, a same-size rewrite included: the room is read whole again.
    Unproven,
}

pub(super) fn kept_room_proof(held: &RoomHeld, sig: &StatSig, path: &Path) -> RoomProof {
    if held.kept == Kept::Clean && held.sig == *sig {
        return RoomProof::Unchanged;
    }
    if (sig.dev, sig.ino) != (held.sig.dev, held.sig.ino) || sig.size <= held.sig.size || held.size > sig.size {
        return RoomProof::Unproven;
    }
    if held.size == 0 {
        return RoomProof::Appended;
    }
    let want_len = held.last.len() as u64 + 1;
    if want_len > held.size {
        return RoomProof::Unproven;
    }
    // fail-open-allow: a room file that cannot be opened or seeked is Unproven, and the fold re-reads it whole
    let tail = File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(held.size - want_len))?;
        let mut buf = vec![0u8; want_len as usize];
        f.read_exact(&mut buf)?;
        Ok(buf)
    });
    match tail {
        Ok(buf) if buf.ends_with(b"\n") && buf[..buf.len() - 1] == held.last[..] => RoomProof::Appended,
        _ => RoomProof::Unproven,
    }
}

pub(super) struct RoomsState {
    pub(super) rooms: BTreeMap<String, RoomHeld>,
    pub(super) ids: HashMap<String, usize>,
    pub(super) room_names: Vec<String>,
    pub(super) offset: Vec<u64>,
    pub(super) length: Vec<u32>,
    pub(super) ts: Vec<f64>,
}

pub(super) struct RoomsFold {
    pub(super) words: Words<usize>,
    pub(super) state: Mutex<RoomsState>,
    /// Room bodies this fold has read since it was made (whole or from a held size on).
    pub(super) reads: AtomicU64,
}

impl RoomsFold {
    /// Hold nothing, as when made; the count of its reads goes on.
    pub(super) fn let_go(&self) {
        *relock(&self.state) = Self::new().state.into_inner().unwrap_or_else(|e| e.into_inner());
        self.words.let_go();
    }

    pub(super) fn new() -> Self {
        Self {
            words: Words::new(),
            state: Mutex::new(RoomsState {
                rooms: BTreeMap::new(),
                ids: HashMap::new(),
                room_names: Vec::new(),
                offset: Vec::new(),
                length: Vec::new(),
                ts: Vec::new(),
            }),
            reads: AtomicU64::new(0),
        }
    }

    pub(super) fn list_rooms(chat_dir: &Path) -> Result<Vec<String>, String> {
        let entries = match fs::read_dir(chat_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("unreadable chat dir: {e}")),
        };
        let mut out = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if let Some(stem) = name.strip_suffix(".jsonl") {
                if !stem.is_empty()
                    && !stem.starts_with("dm-")
                    && pk_slug(stem) == stem
                    && entry.file_type().is_ok_and(|t| t.is_file())
                {
                    out.push(stem.to_string());
                }
            }
        }
        out.sort();
        Ok(out)
    }

    pub(super) fn refresh(&self, chat_dir: &Path) -> Result<(), String> {
        let names = Self::list_rooms(chat_dir)?;
        let name_set: HashSet<&str> = names.iter().map(String::as_str).collect();
        let mut state = relock(&self.state);
        let gone: Vec<String> = state
            .rooms
            .keys()
            .filter(|k| !name_set.contains(k.as_str()))
            .cloned()
            .collect();
        for g in gone {
            if let Some(h) = state.rooms.remove(&g) {
                for slot in h.slots {
                    self.words.drop_slot(Some(slot));
                }
            }
        }
        for room in names {
            let path = chat_dir.join(format!("{room}.jsonl"));
            let Ok(meta) = fs::symlink_metadata(&path).and_then(|m| {
                if m.file_type().is_file() { Ok(m) } else { Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)) }
            }) else {
                if let Some(h) = state.rooms.remove(&room) {
                    for slot in h.slots {
                        self.words.drop_slot(Some(slot));
                    }
                }
                continue;
            };
            let sig = StatSig::of(&meta);
            let (ino, size) = (sig.ino, sig.size);
            // A room read back from the keep stands on its proof first, never on the in-process rule below.
            let proof = state
                .rooms
                .get(&room)
                .filter(|h| h.kept != Kept::No)
                .map(|h| kept_room_proof(h, &sig, &path));
            match proof {
                Some(RoomProof::Unchanged) => {
                    if let Some(h) = state.rooms.get_mut(&room) {
                        h.kept = Kept::No;
                    }
                    continue;
                }
                Some(RoomProof::Appended) => {
                    if let Some(h) = state.rooms.get_mut(&room) {
                        h.kept = Kept::No;
                    }
                }
                Some(RoomProof::Unproven) => {
                    if let Some(h) = state.rooms.remove(&room) {
                        for slot in h.slots {
                            self.words.drop_slot(Some(slot));
                        }
                    }
                }
                None => {}
            }
            let unchanged = state
                .rooms
                .get(&room)
                .map(|h| h.sig.ino == ino && h.size == size)
                .unwrap_or(false);
            if unchanged {
                continue;
            }
            let replaced = state
                .rooms
                .get(&room)
                .map(|h| h.sig.ino != ino || size < h.size)
                .unwrap_or(true);
            let old = if replaced {
                state.rooms.remove(&room)
            } else {
                None
            };
            let mut held = if replaced {
                RoomHeld::empty(sig)
            } else {
                state
                    .rooms
                    .get(&room)
                    .cloned()
                    .unwrap_or_else(|| RoomHeld::empty(sig))
            };
            held.sig = sig;
            held.seen_ns = now_ns();
            let rid = if let Some(&id) = state.ids.get(&room) {
                id
            } else {
                let id = state.room_names.len();
                state.ids.insert(room.clone(), id);
                state.room_names.push(room.clone());
                id
            };
            let first_slot = held.slots.len();
            let mut at = held.size;
            self.reads.fetch_add(1, Ordering::Relaxed);
            let grow_res: Result<(), String> = (|| {
                // fail-open-allow: the closure's Result names the failure to the caller, which reads the room as unreadable
                let mut f = File::open(&path).map_err(|e| format!("open room {room}: {e}"))?;
                f.seek(SeekFrom::Start(at))
                    .map_err(|e| format!("seek room {room}: {e}"))?;
                let mut reader = BufReader::new(f);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    let n = reader
                        .read_until(b'\n', &mut buf)
                        .map_err(|e| format!("read room {room}: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    if !buf.ends_with(b"\n") {
                        break;
                    }
                    let raw = buf.strip_suffix(b"\n").unwrap_or(&buf);
                    let row_offset = at;
                    at += n as u64;
                    held.rows += 1;
                    held.last = raw.to_vec();
                    let parsed = match row_words(raw) {
                        ChatWordRow::NotRow => None,
                        ChatWordRow::Ok { ts, blob } => Some((ts.map(|v| v as f64), blob)),
                        ChatWordRow::Fallback => {
                            let blob = words_blob_bytes(raw);
                            Some((None, blob))
                        }
                    };
                    if let Some((ts_opt, blob)) = parsed {
                        let slot = self.words.add(rid, &blob)?;
                        // Ensure span arrays stay aligned with slot indices.
                        while state.offset.len() < slot {
                            state.offset.push(0);
                            state.length.push(0);
                            state.ts.push(f64::NAN);
                        }
                        if state.offset.len() == slot {
                            state.offset.push(row_offset);
                            state.length.push(raw.len() as u32);
                            state.ts.push(ts_opt.unwrap_or(f64::NAN));
                        } else {
                            state.offset[slot] = row_offset;
                            state.length[slot] = raw.len() as u32;
                            state.ts[slot] = ts_opt.unwrap_or(f64::NAN);
                        }
                        held.slots.push(slot);
                    }
                }
                Ok(())
            })();
            if let Err(e) = grow_res {
                for &slot in &held.slots[first_slot..] {
                    self.words.drop_slot(Some(slot));
                }
                held.slots.truncate(first_slot);
                return Err(e);
            }
            held.size = at;
            if let Some(old_h) = old {
                for slot in old_h.slots {
                    self.words.drop_slot(Some(slot));
                }
            }
            state.rooms.insert(room, held);
        }
        self.words.publish();
        Ok(())
    }
}

// ---------------------------------------------------------------- Fold 4: Tasks

#[derive(Clone, PartialEq)]
pub(super) struct TaskRev {
    pub(super) status: String,
    pub(super) last_updated: String,
    pub(super) ts: String,
}

#[derive(Clone)]
pub(super) struct TaskDoc {
    pub(super) rev: TaskRev,
    pub(super) slot: usize,
    pub(super) is_open: bool,
    pub(super) stamp: Option<f64>,
    pub(super) title_low: String,
    pub(super) project: Option<String>,
    /// SHA-256 of the indexed text: a doc read back from the keep stands only while the row still makes these words.
    pub(super) text_sha: [u8; 32],
    pub(super) kept: bool,
}

impl TaskDoc {
    /// Everything but the slot: what a kept doc is held to.
    fn same_words(&self, other: &TaskDoc) -> bool {
        self.rev == other.rev
            && self.text_sha == other.text_sha
            && self.is_open == other.is_open
            && self.stamp.map(f64::to_bits) == other.stamp.map(f64::to_bits)
            && self.title_low == other.title_low
            && self.project == other.project
    }
}

pub(super) struct TasksState {
    pub(super) docs: HashMap<String, TaskDoc>,
    pub(super) pos: HashMap<String, usize>,
    pub(super) union: Option<Arc<TaskUnion>>,
    pub(super) why: Option<String>,
    pub(super) as_of: Option<f64>,
}

pub(super) struct TasksFold {
    pub(super) words: Words<String>,
    pub(super) state: Mutex<TasksState>,
    /// Task rows this fold has (re)indexed since it was made.
    pub(super) reads: AtomicU64,
}

pub(super) fn task_val_str(v: Option<&JsonValue>) -> String {
    match v {
        None | Some(JsonValue::Null) => String::new(),
        Some(JsonValue::String(s)) => s.clone(),
        Some(JsonValue::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                n.as_f64().map(|f| f.to_string()).unwrap_or_default()
            }
        }
        Some(JsonValue::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        _ => String::new(),
    }
}

pub(super) fn task_stamp(row: &TaskValue) -> Option<f64> {
    for key in ["last_updated", "ts"] {
        if let Some(v) = row.get(key) {
            if let Some(n) = v.as_f64() {
                if n.is_finite() {
                    return Some(n);
                }
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.parse::<f64>() {
                    if n.is_finite() {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

pub(super) fn resolve_task_row(urow: &super::MapTaskRow) -> std::borrow::Cow<'_, TaskValue> {
    use std::io::{Read, Seek, SeekFrom};
    if let Some((path, offset, len)) = &urow.cold {
        // fail-open-allow: map_index falls back to the hot header row if the cold ledger line moved mid-scan.
        if let Ok(mut file) = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
            if file.seek(SeekFrom::Start(*offset)).is_ok() {
                let mut buf = vec![0u8; *len as usize];
                if file.read_exact(&mut buf).is_ok() {
                    if let Ok(full) = fleetd_infra::json::decode::<TaskValue>(&buf) {
                        return std::borrow::Cow::Owned(full);
                    }
                }
            }
        }
    }
    std::borrow::Cow::Borrowed(&*urow.whole)
}

pub(super) fn task_text(rid: &str, row: &TaskValue) -> String {
    let mut parts = vec![
        rid.to_string(),
        task_val_str(row.get("title")),
        task_val_str(row.get("note")),
    ];
    if let Some(JsonValue::Array(comments)) = row.get("comments") {
        for c in comments {
            if let Some(t) = c.get("text") {
                parts.push(task_val_str(Some(t)));
            } else {
                parts.push(task_val_str(Some(c)));
            }
        }
    }
    parts.join(" ")
}

impl TasksFold {
    /// Hold nothing, as when made; the count of its reads goes on.
    pub(super) fn let_go(&self) {
        *relock(&self.state) = Self::new().state.into_inner().unwrap_or_else(|e| e.into_inner());
        self.words.let_go();
    }

    pub(super) fn new() -> Self {
        Self {
            words: Words::new(),
            state: Mutex::new(TasksState {
                docs: HashMap::new(),
                pos: HashMap::new(),
                union: None,
                why: None,
                as_of: None,
            }),
            reads: AtomicU64::new(0),
        }
    }

    pub(super) fn refresh(&self, tasks_mount: Option<&Arc<dyn MapTasks>>) -> Result<(), String> {
        let Some(tm) = tasks_mount else {
            relock(&self.state).why = Some("no task fold is bound to this fleetd".to_string());
            return Ok(());
        };
        let union = match tm.map_union_snapshot() {
            Ok(Some(u)) => u,
            Ok(None) => {
                relock(&self.state).why = Some("no task fold is bound to this fleetd".to_string());
                return Ok(());
            }
            Err(why) => {
                relock(&self.state).why = Some(why);
                return Ok(());
            }
        };
        let existing_docs = relock(&self.state).docs.clone();
        let mut keep: HashMap<String, TaskDoc> = HashMap::with_capacity(union.rows.len());
        let mut pos: HashMap<String, usize> = HashMap::with_capacity(union.rows.len());

        for (idx, urow) in union.rows.iter().enumerate() {
            let rid = urow.rid.clone();
            pos.insert(rid.clone(), idx);
            let row = &urow.whole;
            let status = task_val_str(row.get("status"));
            let rev = TaskRev {
                status: status.clone(),
                last_updated: task_val_str(row.get("last_updated")),
                ts: task_val_str(row.get("ts")),
            };
            if let Some(held) = existing_docs.get(&rid) {
                if held.rev == rev && !held.kept {
                    keep.insert(rid, held.clone());
                    continue;
                }
            }
            let full = resolve_task_row(urow);
            let text = task_text(&rid, &full);
            let status_cmp = if status.is_empty() { "?" } else { status.as_str() };
            let mut doc = TaskDoc {
                rev,
                slot: 0,
                is_open: OPEN_STATUSES.contains(&status_cmp),
                stamp: task_stamp(row),
                title_low: task_val_str(row.get("title")).to_lowercase(),
                project: row.get("project").and_then(JsonValue::as_str).map(str::to_string),
                text_sha: sha256(&[text.as_bytes()]),
                kept: false,
            };
            // A kept doc whose row still makes the same words keeps its slot: no index write.
            if let Some(held) = existing_docs.get(&rid).filter(|h| h.kept && h.same_words(&doc)) {
                doc.slot = held.slot;
                keep.insert(rid, doc);
                continue;
            }
            self.reads.fetch_add(1, Ordering::Relaxed);
            let blob = words_blob_str(&text);
            let old_slot = existing_docs.get(&rid).map(|d| d.slot);
            doc.slot = self.words.add(rid.clone(), &blob)?;
            self.words.drop_slot(old_slot);
            keep.insert(rid, doc);
        }

        for (old_rid, old_doc) in &existing_docs {
            if !keep.contains_key(old_rid) {
                self.words.drop_slot(Some(old_doc.slot));
            }
        }
        self.words.publish();

        let mut guard = relock(&self.state);
        guard.docs = keep;
        guard.pos = pos;
        guard.union = Some(union);
        guard.why = None;
        guard.as_of = Some(now_epoch_f64());
        Ok(())
    }
}

// ---------------------------------------------------------------- Fold 5: Commits

#[derive(Clone, Eq, PartialEq, Hash)]
pub(super) struct CommitKey {
    pub(super) name: String,
    pub(super) sha: String,
    pub(super) ts: i64,
    pub(super) subject: String,
    pub(super) subject_low: String,
    pub(super) project: Option<String>,
    pub(super) path: String,
}

#[derive(Clone, PartialEq)]
pub(super) struct RefStamp {
    /// Each of [`REF_FILES`]' full stat signature; empty on a repo read back from the keep, which never matches, so its
    /// first refresh asks git for the trunk tip (content-addressed: an equal tip is the same history).
    pub(super) entries: Vec<Option<StatSig>>,
    pub(super) days_bits: u64,
    pub(super) cap: usize,
}

#[derive(Clone)]
pub(super) struct RepoHeld {
    pub(super) name: String,
    pub(super) tip: String,
    pub(super) project: Option<String>,
    pub(super) stamp: RefStamp,
    pub(super) window: (u64, usize),
    pub(super) slots: Vec<(i64, usize)>,
    pub(super) truncated: bool,
}

pub(super) struct CommitsState {
    pub(super) held: HashMap<String, RepoHeld>,
    pub(super) failed: HashMap<String, (RefStamp, String)>,
    pub(super) why: BTreeMap<String, String>,
    pub(super) as_of: Option<f64>,
}

pub(super) struct CommitsFold {
    pub(super) words: Words<CommitKey>,
    pub(super) state: Mutex<CommitsState>,
    /// `git log` reads (commit bodies) this fold has run since it was made.
    pub(super) reads: AtomicU64,
}

pub(super) fn git_dirs(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot = path.join(".git");
    if dot.is_dir() {
        return Some((dot.clone(), dot));
    }
    // fail-open-allow: a .git that is not a directory and does not read as a gitdir file means no repo here
    let content = fs::read_to_string(&dot).ok()?;
    let line = content.lines().next()?.trim();
    let rest = line.strip_prefix("gitdir:")?.trim();
    let gitdir = if Path::new(rest).is_absolute() {
        PathBuf::from(rest)
    } else {
        path.join(rest)
    };
    // fail-open-allow: a worktree gitdir with no commondir file is a plain repo dir; unread reads as none
    let common = fs::read_to_string(gitdir.join("commondir"))
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .filter(|s| !s.is_empty())
        .map(|rel| {
            if Path::new(&rel).is_absolute() {
                PathBuf::from(rel)
            } else {
                gitdir.join(rel)
            }
        })
        .unwrap_or_else(|| gitdir.clone());
    Some((gitdir, common))
}

pub(super) fn ref_stamp(common: &Path, days: f64, cap: usize) -> RefStamp {
    let mut entries = Vec::with_capacity(REF_FILES.len());
    for name in REF_FILES {
        let st = fs::metadata(common.join(name)).ok().map(|m| StatSig::of(&m));
        entries.push(st);
    }
    RefStamp {
        entries,
        days_bits: days.to_bits(),
        cap,
    }
}

/// Run a read-only bounded subprocess with a timeout, reading stdout/stderr concurrently to avoid deadlocks.
pub(super) fn run_bounded_cmd(
    program: &str,
    args: &[String],
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Result<(i32, Vec<u8>, String), std::io::Error> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let prog = program.rsplit('/').next().unwrap_or(program).to_owned();
    let out_handle = {
        let name = format!("map-proc:{prog}");
        thread::spawn(move || {
            fleetd_infra::dutyio::fold(&name, move || {
                let mut buf = Vec::new();
                if let Some(p) = stdout_pipe {
                    let _ = p.take(MAX_PROC_OUTPUT_BYTES as u64).read_to_end(&mut buf);
                }
                buf
            })
        })
    };
    let err_handle = {
        let name = format!("map-proc:{prog}");
        thread::spawn(move || {
            fleetd_infra::dutyio::fold(&name, move || {
                let mut buf = Vec::new();
                if let Some(p) = stderr_pipe {
                    let _ = p.take(1024 * 1024).read_to_end(&mut buf);
                }
                buf
            })
        })
    };

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "subprocess timed out",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let out = out_handle.join().unwrap_or_default();
    let err = err_handle.join().unwrap_or_default();
    let rc = status.code().unwrap_or(-1);
    let err_str = String::from_utf8_lossy(&err).trim().to_string();
    Ok((rc, out, err_str))
}

pub(super) fn git_run(path: &str, args: &[String]) -> (i32, Vec<u8>, String) {
    let mut full = vec![
        "-C".to_string(),
        path.to_string(),
        "-c".to_string(),
        "log.showSignature=false".to_string(),
        "-c".to_string(),
        "core.pager=cat".to_string(),
    ];
    full.extend_from_slice(args);
    let envs = [
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_OPTIONAL_LOCKS", "0"),
        ("GIT_PAGER", "cat"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ];
    match run_bounded_cmd("git", &full, &envs, Duration::from_secs_f64(GIT_TIMEOUT_S)) { // duration-secs-f64-allow: compile-time constant GIT_TIMEOUT_S
        Ok(res) => res,
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            let sub = args.first().map(String::as_str).unwrap_or("");
            (
                -1,
                Vec::new(),
                format!("git {sub} timed out after {GIT_TIMEOUT_S}s (agentmap.GIT_TIMEOUT_S)"),
            )
        }
        Err(e) => (-1, Vec::new(), format!("OSError: {e}")),
    }
}

/// Format unix seconds as `YYYY-MM-DD` (UTC), through fleetd-infra time.rs's one calendar.
pub(super) fn format_ymd_utc(ts: i64) -> String {
    let (year, m, d) = fleetd_infra::time::civil_from_days(ts.div_euclid(86_400));
    format!("{year:04}-{m:02}-{d:02}")
}

impl CommitsFold {
    /// Hold nothing, as when made; the count of its reads goes on.
    pub(super) fn let_go(&self) {
        *relock(&self.state) = Self::new().state.into_inner().unwrap_or_else(|e| e.into_inner());
        self.words.let_go();
    }

    pub(super) fn new() -> Self {
        Self {
            words: Words::new(),
            state: Mutex::new(CommitsState {
                held: HashMap::new(),
                failed: HashMap::new(),
                why: BTreeMap::new(),
                as_of: None,
            }),
            reads: AtomicU64::new(0),
        }
    }

    fn trim_repo(&self, held: &mut RepoHeld, cutoff: i64, cap: usize) {
        let expired = held.slots.iter().any(|(t, _)| *t < cutoff);
        if !expired && held.slots.len() <= cap {
            return;
        }
        held.slots.sort_by(|a, b| b.cmp(a));
        let in_window = held.slots.iter().filter(|(t, _)| *t >= cutoff).count();
        if in_window > cap {
            held.truncated = true;
        } else if expired {
            held.truncated = false;
        }
        let keep: Vec<(i64, usize)> = held
            .slots
            .iter()
            .copied()
            .filter(|(t, _)| *t >= cutoff)
            .take(cap)
            .collect();
        let keep_set: HashSet<usize> = keep.iter().map(|(_, s)| *s).collect();
        for &(_, slot) in &held.slots {
            if !keep_set.contains(&slot) {
                self.words.drop_slot(Some(slot));
            }
        }
        held.slots = keep;
    }

    pub(super) fn refresh(
        &self,
        repos: &[(Option<String>, String, Option<String>, bool)],
        days: f64,
        cap: usize,
    ) -> Result<(), String> {
        let cutoff = (now_epoch_f64() - days * 86_400.0) as i64;
        let mut chosen: HashMap<String, (String, String, Option<String>)> = HashMap::new();
        let mut why: BTreeMap<String, String> = BTreeMap::new();

        for (name_opt, raw_path, project, explicit) in repos {
            let expanded = expanduser(raw_path);
            let p = Path::new(&expanded);
            let dirs = if p.is_absolute() { git_dirs(p) } else { None };
            let Some((_, common_path)) = dirs else {
                if *explicit {
                    let key = name_opt
                        .clone()
                        .unwrap_or_else(|| expanded.clone());
                    let label = if !expanded.is_empty() {
                        short_path(&expanded)
                    } else {
                        format!("{name_opt:?}")
                    };
                    why.insert(
                        key,
                        format!("{label} is not a git checkout"),
                    );
                }
                continue;
            };
            let common = fs::canonicalize(&common_path)
                .unwrap_or(common_path)
                .to_string_lossy()
                .into_owned();
            let replace = match chosen.get(&common) {
                None => true,
                Some(prior) => prior.2.is_none() && project.is_some(),
            };
            if replace {
                let display_name = name_opt
                    .clone()
                    .or_else(|| project.clone())
                    .unwrap_or_else(|| {
                        Path::new(expanded.trim_end_matches('/'))
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("repo")
                            .to_string()
                    });
                chosen.insert(common, (display_name, expanded, project.clone()));
            }
        }

        let mut held_map = relock(&self.state).held.clone();
        let mut failed_map = relock(&self.state).failed.clone();

        for (common, (name, path, project)) in &chosen {
            let stamp = ref_stamp(Path::new(common), days, cap);
            let fault = if let Some((f_stamp, f_why)) = failed_map.remove(common) {
                if f_stamp == stamp {
                    Some(f_why)
                } else {
                    self.refresh_repo(&mut held_map, common, name, path, project.clone(), cutoff, stamp.clone(), cap)
                }
            } else {
                self.refresh_repo(&mut held_map, common, name, path, project.clone(), cutoff, stamp.clone(), cap)
            };
            if let Some(f) = fault {
                why.insert(name.clone(), f.clone());
                failed_map.insert(common.clone(), (stamp, f));
            }
        }

        let gone: Vec<String> = held_map
            .keys()
            .filter(|k| !chosen.contains_key(*k))
            .cloned()
            .collect();
        for g in gone {
            if let Some(h) = held_map.remove(&g) {
                for (_, slot) in h.slots {
                    self.words.drop_slot(Some(slot));
                }
            }
        }
        self.words.publish();

        let mut guard = relock(&self.state);
        guard.held = held_map;
        guard.failed = failed_map;
        guard.why = why;
        guard.as_of = Some(now_epoch_f64());
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn refresh_repo(
        &self,
        held_map: &mut HashMap<String, RepoHeld>,
        common: &str,
        name: &str,
        path: &str,
        project: Option<String>,
        cutoff: i64,
        stamp: RefStamp,
        cap: usize,
    ) -> Option<String> {
        let window = (stamp.days_bits, stamp.cap);
        if let Some(h) = held_map.get_mut(common) {
            if h.stamp == stamp && h.name == name && h.project == project {
                self.trim_repo(h, cutoff, cap);
                return None;
            }
        }
        let mut fer_args = vec![
            "for-each-ref".to_string(),
            "--format=%(refname)%00%(objectname)%00%(committerdate:unix)".to_string(),
        ];
        fer_args.extend(TRUNKS.iter().map(|s| s.to_string()));
        let (rc, out, err) = git_run(path, &fer_args);
        if rc != 0 {
            let e = if err.is_empty() { "no stderr" } else { &err };
            return Some(format!("git for-each-ref failed (rc {rc}): {e}"));
        }
        let out_str = String::from_utf8_lossy(&out);
        let mut tips: HashMap<String, (String, i64)> = HashMap::new();
        for line in out_str.lines() {
            let parts: Vec<&str> = line.split('\0').collect();
            if parts.len() == 3 && TRUNKS.contains(&parts[0]) {
                let ts = parts[2].parse::<i64>().unwrap_or(0);
                tips.insert(parts[0].to_string(), (parts[1].to_string(), ts));
            }
        }
        if tips.is_empty() {
            return Some(format!("no trunk ref ({})", TRUNKS.join(", ")));
        }
        let best_ref = tips
            .iter()
            .max_by_key(|(r, (_, ts))| {
                let idx = TRUNKS.iter().position(|t| *t == r.as_str()).unwrap_or(TRUNKS.len());
                (*ts, -(idx as isize))
            })
            .map(|(r, (sha, _))| (r.clone(), sha.clone()));
        let Some((chosen_ref, tip)) = best_ref else {
            return Some(format!("no trunk ref ({})", TRUNKS.join(", ")));
        };

        if let Some(h) = held_map.get_mut(common) {
            if h.tip == tip && h.name == name && h.project == project && h.window == window {
                h.stamp = stamp;
                self.trim_repo(h, cutoff, cap);
                return None;
            }
        }

        let prev = held_map.get(common).cloned();
        let grow = match &prev {
            Some(h) if h.name == name && h.project == project && h.window == window => {
                let mb_args = vec![
                    "merge-base".to_string(),
                    "--is-ancestor".to_string(),
                    h.tip.clone(),
                    tip.clone(),
                ];
                git_run(path, &mb_args).0 == 0
            }
            _ => false,
        };
        let rev_spec = match (&prev, grow) {
            (Some(h), true) => format!("{}..{}", h.tip, tip),
            _ => tip.clone(),
        };
        let log_limit = cap.saturating_add(1);
        let log_args = vec![
            "log".to_string(),
            "--no-color".to_string(),
            format!("--since={cutoff}"),
            "-n".to_string(),
            log_limit.to_string(),
            "--format=%H%x00%ct%x00%B%x1e".to_string(),
            rev_spec,
            "--".to_string(),
        ];
        self.reads.fetch_add(1, Ordering::Relaxed);
        let (rc, out, err) = git_run(path, &log_args);
        if rc != 0 {
            let e = if err.is_empty() { "no stderr" } else { &err };
            return Some(format!("git log {chosen_ref} failed (rc {rc}): {e}"));
        }
        let mut fresh = RepoHeld {
            name: name.to_string(),
            tip,
            project: project.clone(),
            stamp,
            window,
            slots: match (&prev, grow) {
                (Some(h), true) => h.slots.clone(),
                _ => Vec::new(),
            },
            truncated: match (&prev, grow) {
                (Some(h), true) => h.truncated,
                _ => false,
            },
        };
        for rec in out.split(|&b| b == 0x1e) {
            let mut slice = rec;
            while slice.starts_with(b"\n") {
                slice = &slice[1..];
            }
            let mut it = slice.splitn(3, |&b| b == 0);
            let (Some(sha_b), Some(ts_b), Some(msg_b)) = (it.next(), it.next(), it.next()) else {
                continue;
            };
            let sha = String::from_utf8_lossy(sha_b).into_owned();
            let ts = std::str::from_utf8(ts_b)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let msg = String::from_utf8_lossy(msg_b).into_owned();
            let subject_full = msg.trim().split('\n').next().unwrap_or("").trim();
            let subject: String = subject_full.chars().take(200).collect();
            let subject_low = subject.to_lowercase();
            let key = CommitKey {
                name: name.to_string(),
                sha: sha.clone(),
                ts,
                subject,
                subject_low,
                project: project.clone(),
                path: path.to_string(),
            };
            let blob = words_blob_str(&format!("{sha} {msg}"));
            if let Ok(slot) = self.words.add(key, &blob) {
                fresh.slots.push((ts, slot));
            }
        }
        if !grow {
            if let Some(h) = prev {
                for (_, slot) in h.slots {
                    self.words.drop_slot(Some(slot));
                }
            }
        }
        self.trim_repo(&mut fresh, cutoff, cap);
        held_map.insert(common.to_string(), fresh);
        None
    }
}
