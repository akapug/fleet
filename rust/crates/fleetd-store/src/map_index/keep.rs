//! The map index kept across a restart.
//!
//! `map-warm` re-read every journal, doc, chat room and trunk log after each restart: 68% of a core for minutes on the
//! live front, the map answering "index building" meanwhile. Each fold's word index is now written to
//! `<state root>/.state/map/<fold>.sqlite` (an SQLite backup of its in-memory FTS5 table, with the fold's held state in
//! one `keep_blobs` table beside it, renamed into place whole), and the first refresh of a new process reads it back.
//! The fold refreshes that follow replay only the sources that cannot be proven unchanged:
//!
//! - journals, docs: a file stands while its full stat signature (dev, inode, size, mtime ns, ctime ns) is the kept one
//!   and was not racy when read ([`StatSig::racy`]); anything else is read again.
//! - chat: a room stands on its full signature (not racy); a room grown in place whose kept last row still ends at the
//!   kept size has only its new rows read (the chat writer appends, and renames over to rewrite); any other room,
//!   a same-size rewrite included, is read whole.
//! - tasks: a kept row stands while the live row makes the same words (SHA-256 of its indexed text, and the fields the
//!   reader ranks on); the rows come from the task fold's own union, never from disk here.
//! - commits: a kept repo asks git for its trunk tip once; an equal tip is the same history (content-addressed), a
//!   descendant tip reads only the new commits, any other is read whole.
//!
//! A keep from another build of the word extraction (a [`fingerprint`] mismatch), another layout ([`KEEP_V`]), or
//! one that does not open or decode, is ignored and that fold builds from nothing: a damaged keep costs a rebuild,
//! never a refusal and never a stale answer. The index serves nothing until that first refresh has replayed.

use super::*;
use super::folds::{CommitKey, FileMeta, Kept, RoomHeld, TaskDoc, TaskRev, RefStamp, RepoHeld};
use super::words::{WORDS_TABLE, Words};
use super::wordindex::{words_blob_bytes, words_blob_str, row_words, Row as ChatWordRow};
use fleetd_infra::crypto::sha256;
use rusqlite::{params, Connection, MAIN_DB};
use std::time::{Duration, Instant};
use std::fs::File;

/// The layout of a keep file; bump it when a fold's held state or its encoding changes.
const KEEP_V: u64 = 2;
/// A signature this close to the read that took it never stands across a restart (the settings reader's `RACY_S`).
const RACY_NS: i64 = 2_000_000_000;
/// A changed index is written again at most this often (and at once by a process that has not written one yet).
const SAVE_EVERY: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(super) struct KeepState {
    loaded: bool,
    saved_at: Option<Instant>,
    /// Each fold's word-index generation when it was last read back or written.
    saved: HashMap<&'static str, u64>,
}

// ---------------------------------------------------------------- encoding

#[derive(Default)]
pub struct Enc(Vec<u8>);

impl Enc {
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.u64(v.to_bits());
    }
    fn bool(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn opt_str(&mut self, s: Option<&str>) {
        self.bool(s.is_some());
        if let Some(s) = s {
            self.str(s);
        }
    }
    fn sig(&mut self, s: &StatSig) {
        self.u64(s.dev);
        self.u64(s.ino);
        self.u64(s.size);
        self.i64(s.mtime_ns);
        self.i64(s.ctime_ns);
    }
}

pub struct Dec<'a>(&'a [u8]);

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_bits(self.u64()?))
    }
    fn usize(&mut self) -> Option<usize> {
        usize::try_from(self.u64()?).ok()
    }
    fn bool(&mut self) -> Option<bool> {
        match self.take(1)?[0] {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.usize()?;
        self.take(n)
    }
    fn str(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }
    fn opt_str(&mut self) -> Option<Option<String>> {
        if self.bool()? {
            Some(Some(self.str()?))
        } else {
            Some(None)
        }
    }
    fn sig(&mut self) -> Option<StatSig> {
        Some(StatSig {
            dev: self.u64()?,
            ino: self.u64()?,
            size: self.u64()?,
            mtime_ns: self.i64()?,
            ctime_ns: self.i64()?,
        })
    }
    /// A count of items each at least `min` bytes long that the rest of the blob could hold (a damaged count is None).
    fn count(&mut self, min: usize) -> Option<usize> {
        let n = self.usize()?;
        (n.saturating_mul(min.max(1)) <= self.0.len()).then_some(n)
    }
    fn done(&self) -> bool {
        self.0.is_empty()
    }
}

/// One fold's keep reader: the kept connection and held blob to its in-memory fold.
type KeepRead<'a> = dyn Fn(Connection, &[u8]) -> Option<()> + 'a;
/// One fold's keep writer: the keep file's bytes, or the reason they could not be made.
type KeepWrite<'a> = dyn Fn(&Path) -> Result<Vec<u8>, String> + 'a;

/// A word-index key, as a kept index writes it.
#[allow(private_bounds)]
pub trait KeepKey: Sized {
    fn put(&self, e: &mut Enc);
    fn get(d: &mut Dec<'_>) -> Option<Self>;
}

impl KeepKey for String {
    fn put(&self, e: &mut Enc) {
        e.str(self);
    }
    fn get(d: &mut Dec<'_>) -> Option<Self> {
        d.str()
    }
}

impl KeepKey for usize {
    fn put(&self, e: &mut Enc) {
        e.u64(*self as u64);
    }
    fn get(d: &mut Dec<'_>) -> Option<Self> {
        d.usize()
    }
}

impl KeepKey for CommitKey {
    fn put(&self, e: &mut Enc) {
        e.str(&self.name);
        e.str(&self.sha);
        e.i64(self.ts);
        e.str(&self.subject);
        e.str(&self.subject_low);
        e.opt_str(self.project.as_deref());
        e.str(&self.path);
    }
    fn get(d: &mut Dec<'_>) -> Option<Self> {
        Some(CommitKey {
            name: d.str()?,
            sha: d.str()?,
            ts: d.i64()?,
            subject: d.str()?,
            subject_low: d.str()?,
            project: d.opt_str()?,
            path: d.str()?,
        })
    }
}

// ---------------------------------------------------------------- the word index itself

/// A fold's word index as read back: the restored in-memory database and its slots.
pub(super) struct KeptWords<K> {
    conn: Connection,
    keys: Vec<K>,
    alive: Vec<bool>,
}

#[allow(private_bounds)]
impl<K: Clone + Eq + std::hash::Hash + KeepKey> Words<K> {
    fn generation(&self) -> u64 {
        relock(&self.inner).generation
    }

    /// Write this index (published first) to `path` as an SQLite database, and its slots to `e`.
    fn backup_to(&self, path: &Path, e: &mut Enc) -> Result<(), String> {
        let mut guard = relock(&self.inner);
        if guard.pending > 0 {
            if let Some(conn) = guard.conn.as_ref() {
                conn.execute_batch("COMMIT").map_err(|e| format!("sqlite COMMIT failed: {e}"))?;
            }
            guard.pending = 0;
        }
        guard
            .ensure_conn()?
            .backup(MAIN_DB, path, None)
            .map_err(|e| format!("sqlite backup failed: {e}"))?;
        e.u64(guard.keys.len() as u64);
        for (k, a) in guard.keys.iter().zip(&guard.alive) {
            e.bool(*a);
            k.put(e);
        }
        Ok(())
    }

    /// Hold `kept` from here: generation 0, nothing pending.
    fn install(&self, kept: KeptWords<K>) {
        let mut guard = relock(&self.inner);
        guard.live = kept.alive.iter().filter(|a| **a).count();
        guard.conn = Some(kept.conn);
        guard.keys = kept.keys;
        guard.alive = kept.alive;
        guard.pending = 0;
        guard.generation = 0;
    }
}

fn get_slots<K: KeepKey>(d: &mut Dec<'_>) -> Option<(Vec<K>, Vec<bool>)> {
    let n = d.count(9)?;
    let mut keys = Vec::with_capacity(n);
    let mut alive = Vec::with_capacity(n);
    for _ in 0..n {
        alive.push(d.bool()?);
        keys.push(K::get(d)?);
    }
    Some((keys, alive))
}

/// The word extraction this build runs, as bytes: a keep made by a build that extracts other words is not read back.
fn fingerprint() -> &'static [u8; 32] {
    static FP: OnceLock<[u8; 32]> = OnceLock::new();
    FP.get_or_init(|| {
        let mut e = Enc::default();
        e.u64(KEEP_V);
        e.str(WORDS_TABLE);
        e.u64(WORD_CHARS as u64);
        let long = "x".repeat(WORD_CHARS + 7);
        for text in [
            "Zebrafish_9 ./path/to#frag:key@host+tag-x ÜBER naïve 12 a Ω",
            "fleet map --regions; task/22030 \u{1F600} e.g. i.e x.y.z",
            long.as_str(),
        ] {
            e.bytes(&words_blob_str(text));
        }
        e.bytes(&words_blob_bytes(b"\xff\xfe bytes ok \xc3\x28"));
        for row in [
            &br#"{"id":"m1","from":"a","ts":"2026-12-02T00:00:00Z","text":"Hello World/path"}"#[..],
            br#"{"id":"m2","ts":17,"text":["a","b"]}"#,
            br#"{"text":{"k":"v"}}"#,
            b"not json at all",
        ] {
            match row_words(row) {
                ChatWordRow::NotRow => e.u64(0),
                ChatWordRow::Fallback => e.u64(1),
                ChatWordRow::Ok { ts, blob } => {
                    e.u64(2);
                    e.i64(ts.unwrap_or(i64::MIN));
                    e.bytes(&blob);
                }
            }
        }
        sha256(&[&e.0])
    })
}

fn keep_path(dir: &Path, fold: &str) -> PathBuf {
    dir.join(format!("{fold}.sqlite"))
}

/// Write one fold's keep: the backup to a private file, the held state beside it, synced, then renamed over the old one.
fn write_keep(dir: &Path, fold: &str, fill: impl FnOnce(&Path) -> Result<Vec<u8>, String>) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // The keep holds every word the estate's chat, tasks and journals carry: the dir and the file are the owner's alone.
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let tmp = dir.join(format!(".{fold}.sqlite.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let wrote = (|| {
        let held = fill(&tmp)?;
        let conn = Connection::open(&tmp).map_err(|e| format!("sqlite open failed: {e}"))?;
        conn.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE keep_blobs(k TEXT PRIMARY KEY, v BLOB NOT NULL);")
            .map_err(|e| format!("sqlite keep table failed: {e}"))?;
        for (k, v) in [
            ("v", KEEP_V.to_le_bytes().to_vec()),
            ("fingerprint", fingerprint().to_vec()),
            ("fold", fold.as_bytes().to_vec()),
            ("held", held),
        ] {
            conn.execute("INSERT INTO keep_blobs(k, v) VALUES (?1, ?2)", params![k, v])
                .map_err(|e| format!("sqlite keep write failed: {e}"))?;
        }
        drop(conn);
        // fail-open-allow: the keep file's fsync before its rename; a failure fails the keep write, it is not a skipped read
        File::open(&tmp).and_then(|f| f.sync_all()).map_err(|e| format!("sync failed: {e}"))?;
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|e| format!("chmod failed: {e}"))?;
        }
        fs::rename(&tmp, keep_path(dir, fold)).map_err(|e| format!("rename failed: {e}"))?;
        // fail-open-allow: the keep dir's fsync after the rename; a dir that will not open or sync loses only the crash-durability hint
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if wrote.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    wrote
}

/// Read one fold's keep back: the restored database (its keep table dropped) and the held-state blob. None for a keep
/// that is absent, damaged, or from another layout or word extraction.
#[cfg(test)]
pub(super) fn read_keep_for_test(dir: &Path, fold: &str) -> Option<(Connection, Vec<u8>)> {
    read_keep(dir, fold)
}

fn read_keep(dir: &Path, fold: &str) -> Option<(Connection, Vec<u8>)> {
    let path = keep_path(dir, fold);
    // The keep's own entry, never a link's target: a link in its place is no keep.
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
        return None;
    }
    let mut conn = Connection::open_in_memory().ok()?;
    conn.restore(MAIN_DB, &path, None::<fn(rusqlite::backup::Progress)>).ok()?;
    let mut blobs: HashMap<String, Vec<u8>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT k, v FROM keep_blobs").ok()?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))).ok()?;
        for row in rows {
            let (k, v) = row.ok()?;
            blobs.insert(k, v);
        }
    }
    let ours = blobs.get("v").map(Vec::as_slice) == Some(&KEEP_V.to_le_bytes()[..])
        && blobs.get("fingerprint").map(Vec::as_slice) == Some(&fingerprint()[..])
        && blobs.get("fold").map(Vec::as_slice) == Some(fold.as_bytes());
    if !ours {
        return None;
    }
    let held = blobs.remove("held")?;
    conn.execute_batch("DROP TABLE keep_blobs; PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;").ok()?;
    let has_words: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_schema WHERE name = 'words'", [], |r| r.get(0))
        .ok()?;
    (has_words == 1).then_some((conn, held))
}

// ---------------------------------------------------------------- each fold's held state

impl FilesFold {
    fn keep_into(&self, path: &Path) -> Result<Vec<u8>, String> {
        let mut e = Enc::default();
        self.words.backup_to(path, &mut e)?;
        let st = relock(&self.state);
        e.u64(st.docs.len() as u64);
        for (p, m) in &st.docs {
            e.str(p);
            e.sig(&m.sig);
            e.i64(m.seen_ns);
            e.bool(m.sig.racy(m.seen_ns, RACY_NS));
            e.u64(m.slot as u64);
        }
        Ok(e.0)
    }

    fn keep_from(&self, conn: Connection, held: &[u8]) -> Option<()> {
        let mut d = Dec(held);
        let (keys, alive) = get_slots::<String>(&mut d)?;
        let n = d.count(65)?;
        let mut docs = HashMap::with_capacity(n);
        let mut racy = Vec::new();
        for _ in 0..n {
            let path = d.str()?;
            let sig = d.sig()?;
            let seen_ns = d.i64()?;
            let is_racy = d.bool()?;
            let slot = d.usize()?;
            if slot >= keys.len() || !alive[slot] || keys[slot] != path {
                return None;
            }
            if is_racy {
                racy.push(slot);
            } else {
                docs.insert(path, FileMeta { sig, seen_ns, slot });
            }
        }
        if !d.done() {
            return None;
        }
        self.words.install(KeptWords { conn, keys, alive });
        for slot in racy {
            self.words.drop_slot(Some(slot));
        }
        self.words.publish();
        relock(&self.state).docs = docs;
        Some(())
    }
}

impl RoomsFold {
    fn keep_into(&self, path: &Path) -> Result<Vec<u8>, String> {
        let mut e = Enc::default();
        self.words.backup_to(path, &mut e)?;
        let st = relock(&self.state);
        e.u64(st.room_names.len() as u64);
        for n in &st.room_names {
            e.str(n);
        }
        e.u64(st.rooms.len() as u64);
        for (name, h) in &st.rooms {
            e.str(name);
            e.sig(&h.sig);
            e.i64(h.seen_ns);
            // A room still held to its kept proof (not refreshed since it was read back) keeps that proof's standing.
            e.bool(h.kept == Kept::Racy || h.sig.racy(h.seen_ns, RACY_NS));
            e.u64(h.size);
            e.u64(h.rows as u64);
            e.bytes(&h.last);
            e.u64(h.slots.len() as u64);
            for s in &h.slots {
                e.u64(*s as u64);
            }
        }
        e.u64(st.offset.len() as u64);
        for i in 0..st.offset.len() {
            e.u64(st.offset[i]);
            e.u64(u64::from(st.length.get(i).copied().unwrap_or(0)));
            e.f64(st.ts.get(i).copied().unwrap_or(f64::NAN));
        }
        Ok(e.0)
    }

    fn keep_from(&self, conn: Connection, held: &[u8]) -> Option<()> {
        let mut d = Dec(held);
        let (keys, alive) = get_slots::<usize>(&mut d)?;
        let names_n = d.count(8)?;
        let mut room_names = Vec::with_capacity(names_n);
        for _ in 0..names_n {
            room_names.push(d.str()?);
        }
        let ids: HashMap<String, usize> = room_names.iter().enumerate().map(|(i, n)| (n.clone(), i)).collect();
        if ids.len() != room_names.len() {
            return None;
        }
        let rooms_n = d.count(80)?;
        let mut rooms = BTreeMap::new();
        for _ in 0..rooms_n {
            let name = d.str()?;
            let sig = d.sig()?;
            let seen_ns = d.i64()?;
            let racy = d.bool()?;
            let size = d.u64()?;
            let rows = d.usize()?;
            let last = d.bytes()?.to_vec();
            let slots_n = d.count(8)?;
            let mut slots = Vec::with_capacity(slots_n);
            let rid = *ids.get(&name)?;
            for _ in 0..slots_n {
                let s = d.usize()?;
                if s >= keys.len() || keys[s] != rid {
                    return None;
                }
                slots.push(s);
            }
            let kept = if racy { Kept::Racy } else { Kept::Clean };
            rooms.insert(name, RoomHeld { sig, seen_ns, kept, size, rows, last, slots });
        }
        let spans = d.count(24)?;
        if spans > keys.len() {
            return None;
        }
        let (mut offset, mut length, mut ts) = (Vec::with_capacity(spans), Vec::with_capacity(spans), Vec::with_capacity(spans));
        for _ in 0..spans {
            offset.push(d.u64()?);
            length.push(u32::try_from(d.u64()?).ok()?);
            ts.push(d.f64()?);
        }
        if !d.done() {
            return None;
        }
        self.words.install(KeptWords { conn, keys, alive });
        let mut st = relock(&self.state);
        st.rooms = rooms;
        st.ids = ids;
        st.room_names = room_names;
        st.offset = offset;
        st.length = length;
        st.ts = ts;
        Some(())
    }
}

impl TasksFold {
    fn keep_into(&self, path: &Path) -> Result<Vec<u8>, String> {
        let mut e = Enc::default();
        self.words.backup_to(path, &mut e)?;
        let st = relock(&self.state);
        e.u64(st.docs.len() as u64);
        for (rid, doc) in &st.docs {
            e.str(rid);
            e.str(&doc.rev.status);
            e.str(&doc.rev.last_updated);
            e.str(&doc.rev.ts);
            e.u64(doc.slot as u64);
            e.bool(doc.is_open);
            e.bool(doc.stamp.is_some());
            e.f64(doc.stamp.unwrap_or(0.0));
            e.str(&doc.title_low);
            e.opt_str(doc.project.as_deref());
            e.bytes(&doc.text_sha);
        }
        Ok(e.0)
    }

    fn keep_from(&self, conn: Connection, held: &[u8]) -> Option<()> {
        let mut d = Dec(held);
        let (keys, alive) = get_slots::<String>(&mut d)?;
        let n = d.count(90)?;
        let mut docs = HashMap::with_capacity(n);
        for _ in 0..n {
            let rid = d.str()?;
            let rev = TaskRev { status: d.str()?, last_updated: d.str()?, ts: d.str()? };
            let slot = d.usize()?;
            let is_open = d.bool()?;
            let has_stamp = d.bool()?;
            let stamp = d.f64()?;
            let title_low = d.str()?;
            let project = d.opt_str()?;
            let text_sha: [u8; 32] = d.bytes()?.try_into().ok()?;
            if slot >= keys.len() || !alive[slot] || keys[slot] != rid {
                return None;
            }
            let stamp = has_stamp.then_some(stamp);
            docs.insert(rid, TaskDoc { rev, slot, is_open, stamp, title_low, project, text_sha, kept: true });
        }
        if !d.done() {
            return None;
        }
        self.words.install(KeptWords { conn, keys, alive });
        relock(&self.state).docs = docs;
        Some(())
    }
}

impl CommitsFold {
    fn keep_into(&self, path: &Path) -> Result<Vec<u8>, String> {
        let mut e = Enc::default();
        self.words.backup_to(path, &mut e)?;
        let st = relock(&self.state);
        e.u64(st.held.len() as u64);
        for (common, h) in &st.held {
            e.str(common);
            e.str(&h.name);
            e.str(&h.tip);
            e.opt_str(h.project.as_deref());
            e.u64(h.window.0);
            e.u64(h.window.1 as u64);
            e.bool(h.truncated);
            e.u64(h.slots.len() as u64);
            for (ts, slot) in &h.slots {
                e.i64(*ts);
                e.u64(*slot as u64);
            }
        }
        Ok(e.0)
    }

    fn keep_from(&self, conn: Connection, held: &[u8]) -> Option<()> {
        let mut d = Dec(held);
        let (keys, alive) = get_slots::<CommitKey>(&mut d)?;
        let n = d.count(50)?;
        let mut repos = HashMap::with_capacity(n);
        for _ in 0..n {
            let common = d.str()?;
            let name = d.str()?;
            let tip = d.str()?;
            let project = d.opt_str()?;
            let window = (d.u64()?, d.usize()?);
            let truncated = d.bool()?;
            let slots_n = d.count(16)?;
            let mut slots = Vec::with_capacity(slots_n);
            for _ in 0..slots_n {
                let ts = d.i64()?;
                let slot = d.usize()?;
                if slot >= keys.len() || !alive[slot] {
                    return None;
                }
                slots.push((ts, slot));
            }
            // An empty stamp never matches a live one: the first refresh asks git for the tip before it trusts any of it.
            let stamp = RefStamp { entries: Vec::new(), days_bits: window.0, cap: window.1 };
            repos.insert(common, RepoHeld { name, tip, project, stamp, window, slots, truncated });
        }
        if !d.done() {
            return None;
        }
        self.words.install(KeptWords { conn, keys, alive });
        relock(&self.state).held = repos;
        Some(())
    }
}

// ---------------------------------------------------------------- the resident's side

impl MapIndex {
    /// Once per process, before the first refresh: read every fold's keep back. A fold whose keep does not read
    /// back starts empty and builds whole.
    pub(super) fn keep_load(&self) {
        let Some(dir) = self.keep_dir.as_deref() else {
            return;
        };
        let mut ks = relock(&self.keep);
        if std::mem::replace(&mut ks.loaded, true) {
            return;
        }
        let folds: [(&'static str, &KeepRead<'_>); 5] = [
            ("journals", &|c, h| self.journals.keep_from(c, h)),
            ("docs", &|c, h| self.docs.keep_from(c, h)),
            ("chat", &|c, h| self.rooms.keep_from(c, h)),
            ("tasks", &|c, h| self.tasks.keep_from(c, h)),
            ("commits", &|c, h| self.commits.keep_from(c, h)),
        ];
        for (fold, from) in folds {
            if let Some((conn, held)) = read_keep(dir, fold) {
                // Raised before the fold holds anything kept; the refresh that replays it lowers it.
                self.replaying.store(true, Ordering::Release);
                if from(conn, &held).is_some() {
                    ks.saved.insert(fold, self.fold_generation(fold));
                }
            }
        }
    }

    /// After a refresh, under its lock: write each fold whose index moved since it was last written or read back, at
    /// most every [`SAVE_EVERY`] (at once when this process has written none yet). A failed write is said once on
    /// stderr and costs the next restart a rebuild of that fold, nothing else.
    pub(super) fn keep_save(&self) {
        if !relock(&self.keep).saved_at.is_some_and(|t| t.elapsed() < SAVE_EVERY) {
            self.keep_write();
        }
    }

    /// Let the whole index go (some 300 MB on a large estate) once nobody asked it anything for `idle`: every ask of a
    /// stale index refreshes it, so an old refresh is an old ask. What moved since the last write is written first, and the
    /// next ask reads the keep back as a new process does. An index that is kept nowhere, or was not written, stays.
    pub fn rest(&self, idle: Duration) {
        let Some(_refresh) = fleetd_infra::heap::free(&self.refresh_lock) else { return };
        let idle_now = |st: &RefreshState| !st.refreshing && st.refreshed.is_some_and(|t| t.elapsed() >= idle);
        if self.stop.load(Ordering::Relaxed) || !idle_now(&relock(&self.refresh_state)) || !self.keep_write() {
            return;
        }
        {
            let mut st = relock(&self.refresh_state);
            if !idle_now(&st) {
                return;
            }
            // From here an ask waits for a build, and that build for the refresh lock held here.
            st.refreshed = None;
            self.replaying.store(true, Ordering::Release);
        }
        self.journals.let_go();
        self.docs.let_go();
        self.rooms.let_go();
        self.tasks.let_go();
        self.commits.let_go();
        let mut ks = relock(&self.keep);
        ks.loaded = false;
        ks.saved.clear();
    }

    /// Write each fold whose index moved since it was last written or read back; whether every fold now stands on disk.
    fn keep_write(&self) -> bool {
        let Some(dir) = self.keep_dir.as_deref() else {
            return false;
        };
        let mut ks = relock(&self.keep);
        let folds: [(&'static str, &KeepWrite<'_>); 5] = [
            ("journals", &|p| self.journals.keep_into(p)),
            ("docs", &|p| self.docs.keep_into(p)),
            ("chat", &|p| self.rooms.keep_into(p)),
            ("tasks", &|p| self.tasks.keep_into(p)),
            ("commits", &|p| self.commits.keep_into(p)),
        ];
        let (mut wrote, mut all) = (false, true);
        for (fold, into) in folds {
            let generation = self.fold_generation(fold);
            if ks.saved.get(fold) == Some(&generation) {
                continue;
            }
            wrote = true;
            match write_keep(dir, fold, into) {
                Ok(()) => {
                    ks.saved.insert(fold, generation);
                }
                Err(why) => {
                    all = false;
                    eprintln!("fleetd-rs: the map index's {fold} keep was not written: {why}");
                }
            }
        }
        if wrote {
            ks.saved_at = Some(Instant::now());
        }
        all
    }

    fn fold_generation(&self, fold: &str) -> u64 {
        match fold {
            "journals" => self.journals.words.generation(),
            "docs" => self.docs.words.generation(),
            "chat" => self.rooms.words.generation(),
            "tasks" => self.tasks.words.generation(),
            _ => self.commits.words.generation(),
        }
    }
}
