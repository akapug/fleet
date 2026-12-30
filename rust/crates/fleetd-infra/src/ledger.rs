
use crate::{
    fs::{
        chain::{self, AppendFault, Seal},
        open_no_follow, LockGuard,
    },
    peer::effective_uid as euid,
};
use serde_json::{Map, Value};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub type Row = Map<String, Value>;

/// Why a ledger read or append did not happen. Each fold words it in its own record's terms.
#[derive(Debug)]
pub enum Fault {
    /// The writer lock was not had within its wait.
    Busy,
    /// The path is a link, a directory, a file with other names, or one this user does not own.
    NotPrivate,
    /// A stat, a read, or the cold verification of the chain failed; the text says which.
    Read(String),
    /// The row's line is longer than the ledger takes.
    TooBig(usize),
    /// The ledger could not be opened for an append.
    Open(String),
    /// The ledger ends inside a row, which recovery must complete before anything is glued to it.
    Torn,
    /// The append itself failed, and was cut back.
    Write(String),
}

/// What one read gained: whether the file was replaced or shortened (the fold starts over), and each complete line
/// appended since, as its row, or None for a line that is no JSON object, with each line's length beside it.
pub struct Tail {
    pub reset: bool,
    pub rows: Vec<Option<Row>>,
    pub sizes: Vec<usize>,
    /// Byte offset of each line in `rows` within the ledger file.
    pub offsets: Vec<u64>,
    /// Each empty line read, as the count of rows read before it: a strict reader's line numbers and refusals.
    pub blanks: Vec<usize>,
    pub file_bytes: u64,
}

/// The bounds a ledger runs under, each a setting with its named default (fleetd-tasks settings: `ledger.lock_wait_s`,
/// `ledger.lock_poll_ms`, `ledger.max_row_bytes`).
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    pub lock_wait: Duration,
    pub lock_poll: Duration,
    pub max_row_bytes: usize,
    /// How long one whole read of a ledger answers for its bytes to a reader that starts again ([`Stand`]).
    pub stand_for: Duration,
}

impl Default for Bounds {
    fn default() -> Bounds {
        Bounds { lock_wait: Duration::from_secs(30), lock_poll: Duration::from_millis(5), max_row_bytes: 64 << 10, stand_for: Duration::from_secs(86_400) }
    }
}

struct Primed {
    dev: u64,
    ino: u64,
    start: u64,
    len: u64,
    bytes: Vec<u8>,
}

/// Where a reader stood in a ledger it had read whole and proved, written down so that the reader that starts after
/// it goes on from there: it trusts what the running reader trusted between two reads, and no more.
///
/// [`Ledger::open_standing`] takes it only from the same program text, in the same boot, within `Bounds::stand_for` of the
/// whole read, and for the very file: its device, inode, size, mode and both times as they were, or grown since by bytes
/// that each carry the append chain on (`chain::extend`, which hashes them), its chain file proved the same way. Anything
/// else is a whole read.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Stand {
    /// The digest of the program text that proves and reads a ledger ([`code`]).
    code: String,
    boot: String,
    whole: Whole,
    /// The file's identity, the end of the bytes read, and the chain's last seal over them.
    seal: Seal,
    digest: crate::crypto::Sha256Running,
}

/// One read of a ledger's every byte against its chain: when it began (epoch seconds) and how long it took.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Whole {
    pub at: u64,
    pub took_s: f64,
}

impl Stand {
    pub fn whole(&self) -> Whole {
        self.whole
    }

    /// How far into the ledger it stands.
    pub fn offset(&self) -> u64 {
        self.seal.end
    }
}

impl Whole {
    fn begun(at: Instant) -> Whole {
        let took = at.elapsed();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        Whole { at: now.saturating_sub(took).as_secs(), took_s: took.as_secs_f64() }
    }

    /// Whether it is younger than `limit`. One from a clock ahead of this one is not.
    pub fn within(&self, limit: Duration) -> bool {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        now.checked_sub(self.at).is_some_and(|age| age < limit.as_secs())
    }
}

/// The text of the code a [`Stand`] rests on, as a digest: a release that changes none of it goes on from the last one's.
fn code() -> &'static str {
    static CODE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        crate::crypto::digest_of_each([include_str!("ledger.rs"), include_str!("fs/chain.rs"), include_str!("crypto.rs"), include_str!("json.rs")])
    });
    &CODE
}

pub struct Ledger {
    path: PathBuf,
    chain: PathBuf,
    bounds: Bounds,
    seal: Option<Seal>,
    primed: Option<Primed>,
    /// A rejected streaming checkpoint discarded its prefix. The cold replay must prove
    /// the bytes it reads against the original seal before committing any rows.
    refold: bool,
    verified: u64,
    /// The last read of the whole file against its chain, this reader's own or the one its [`Stand`] came from.
    whole: Option<Whole>,
    key: Option<(u64, u64)>,
    offset: u64,
    digest: crate::crypto::Sha256Running,
}

impl Ledger {
    fn empty(path: PathBuf, bounds: Bounds) -> Self {
        Self {
            chain: chain::chain_path(&path),
            path,
            bounds,
            seal: None,
            primed: None,
            refold: false,
            verified: 0,
            whole: None,
            key: None,
            offset: 0,
            digest: crate::crypto::Sha256Running::new(),
        }
    }

    pub fn open(path: PathBuf, bounds: Bounds) -> Result<Ledger, Fault> {
        Self::open_bounded(path, bounds, None)
    }

    /// Open with a ceiling on the whole ledger, checked on the descriptor that cold verification uses.
    pub fn open_bounded(path: PathBuf, bounds: Bounds, max_bytes: Option<usize>) -> Result<Ledger, Fault> {
        let began = Instant::now();
        let mut ledger = Self::empty(path, bounds);
        if let Some(file) = ledger.mounted(max_bytes)? {
            let (seal, bytes) = chain::verify_collect_bounded(&file, &ledger.path, &ledger.chain, max_bytes)
                .map_err(Fault::Read)?;
            ledger.verified = bytes.len() as u64;
            ledger.primed = Some(Primed { dev: seal.dev, ino: seal.ino, start: 0, len: seal.end, bytes });
            ledger.seal = Some(seal);
        }
        ledger.whole = Some(Whole::begun(began));
        Ok(ledger)
    }

    /// The ledger at `path` where `stand` stood in it, its bytes unread but for what was appended since; or why it does not
    /// stand. The next [`Self::read`] takes the rows past it.
    pub fn open_standing(path: PathBuf, bounds: Bounds, stand: Stand) -> Result<Ledger, String> {
        let mut ledger = Self::empty(path, bounds);
        let Stand { code: by, boot, whole, mut seal, digest } = stand;
        if by != code() { return Err("another program text wrote it".into()); }
        if crate::proc::host_boot_id().is_none_or(|now| now != boot) { return Err("the machine started again since".into()); }
        if !whole.within(bounds.stand_for) { return Err("its last whole read is too old".into()); }
        if digest.fed() != seal.end { return Err("it does not add up".into()); }
        let said = |e: std::io::Error| format!("the ledger does not read: {e}");
        let file = ledger.file().map_err(|f| format!("{f:?}"))?.ok_or("the ledger is gone")?;
        let meta = file.metadata().map_err(said)?;
        let (offset, size) = (seal.end, meta.len());
        let same = (seal.dev, seal.ino) == (meta.dev(), meta.ino());
        if !same || !chain::unmoved(&seal, &meta, &ledger.chain)? && !chain::extend(&mut seal, &file, &ledger.chain, size)? {
            return Err("the ledger is another file, or was written past its chain".into());
        }
        (ledger.key, ledger.offset, ledger.verified) = (Some((seal.dev, seal.ino)), offset, size - offset);
        (ledger.digest, ledger.seal, ledger.whole) = (digest, Some(seal), Some(whole));
        Ok(ledger)
    }

    /// Where this reader stands, for the one that starts after it. None where the bytes it read are not all proved: the
    /// file ends in a torn line, or gained something between the proof and the read.
    pub fn stand(&mut self) -> Option<Stand> {
        if self.refold { return None; }
        if self.seal.as_ref()?.end < self.offset && !self.witness().ok()? { return None; }
        let seal = self.seal.clone().filter(|s| s.end == self.offset && Some((s.dev, s.ino)) == self.key)?;
        Some(Stand { code: code().into(), boot: crate::proc::host_boot_id()?, whole: self.whole?, seal, digest: self.digest.clone() })
    }

    /// The last read of the whole file against its chain.
    pub fn whole(&self) -> Option<Whole> {
        self.whole
    }

    /// Read the whole file against its chain again, on a handle of its own, for the reader that stood at `offset` with
    /// `digest` over it: the read's own time, None when the file there is another, holds other bytes than were read,
    /// or its chain does not prove it. `Err` is a file that would not hold still for a read of it.
    pub fn prove_again(path: &Path, bounds: Bounds, offset: u64, digest: &str, key: (u64, u64)) -> Result<Option<Whole>, Fault> {
        let chain = chain::chain_path(path);
        let still = || [path, &chain].map(|p| {
            std::fs::symlink_metadata(p).ok().map(|m| (m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()))
        });
        let mut tries = 3;
        loop {
            let before = still();
            match Self::open_resuming(path.to_path_buf(), bounds, offset, digest, key.0, key.1) {
                Ok((ledger, same)) => return Ok(ledger.whole.filter(|_| same)),
                Err(_) if still() == before => return Ok(None),
                Err(why) if tries == 1 => return Err(why),
                Err(_) => tries -= 1,
            }
        }
    }

    /// The complete lines of `path[from..to]`, handed to `take` one at a time as [`Self::read`] reads them (the row, None for
    /// a line that is none; where it starts; its length) and carried into `run`: the caller judges by it that these are the
    /// bytes it means, and nothing of a ledger's size is held.
    pub fn each_row(path: &Path, from: u64, to: u64, run: &mut crate::crypto::Sha256Running, mut take: impl FnMut(Option<Row>, u64, usize)) -> Result<(), Fault> {
        let said = |e: std::io::Error| Fault::Read(format!("{}: {e}", path.display()));
        // fail-open-allow: every failure is the caller's Err
        let mut file = crate::fs::open_no_follow(path, OpenOptions::new().read(true), true).map_err(said)?;
        file.seek(SeekFrom::Start(from)).map_err(said)?;
        let mut lines = BufReader::with_capacity(1 << 20, file.take(to.saturating_sub(from)));
        let (mut at, mut raw) = (from, Vec::new());
        while lines.read_until(b'\n', &mut raw).map_err(said)? > 0 {
            run.update(&raw);
            let line = raw.strip_suffix(b"\n").unwrap_or(&raw);
            if !line.is_empty() { take(crate::json::decode::<Row>(line).ok(), at, line.len()); }
            at += raw.len() as u64;
            raw.clear();
        }
        Ok(())
    }

    /// Take [`Self::prove_again`]'s answer over the file this reader reads; the time a whole read and fold took stays.
    pub fn proved_again(&mut self, key: (u64, u64), whole: Whole) {
        if self.key == Some(key) {
            self.whole = self.whole.map(|was| Whole { at: was.at.max(whole.at), took_s: was.took_s });
        }
    }

    /// The file this reader reads (device, inode), once it read one.
    pub fn key(&self) -> Option<(u64, u64)> {
        self.key
    }

    /// Returns `(ledger, true)` when the file exists, matches `(dev, ino)` with `offset <= size`, and
    /// its verified prefix hashes to `prefix_sha256`; returns `(ledger, false)` otherwise with no
    /// primed prefix buffered so the caller's first [`Self::read`] refolds the ledger whole from 0.
    pub fn open_resuming(
        path: PathBuf,
        bounds: Bounds,
        offset: u64,
        prefix_sha256: &str,
        dev: u64,
        ino: u64,
    ) -> Result<(Ledger, bool), Fault> {
        let began = Instant::now();
        let mut ledger = Self::empty(path, bounds);
        let Some(file) = ledger.mounted(None)? else {
            return Ok((ledger, false));
        };
        let mut tap = chain::PrefixTap::new(dev, ino, offset);
        let seal = chain::verify_tap_bounded(&file, &ledger.path, &ledger.chain, &mut tap, None)
            .map_err(Fault::Read)?;
        ledger.verified = seal.end;
        let resumed = tap.matched_identity && tap.prefix_hasher.hexdigest() == prefix_sha256;
        if resumed {
            ledger.offset = offset;
            ledger.digest = tap.prefix_hasher;
            ledger.key = Some((seal.dev, seal.ino));
            if !tap.tail.is_empty() {
                ledger.primed = Some(Primed {
                    dev: seal.dev,
                    ino: seal.ino,
                    start: offset,
                    len: seal.end,
                    bytes: tap.tail,
                });
            }
        }
        ledger.refold = !resumed;
        ledger.seal = Some(seal);
        ledger.whole = Some(Whole::begun(began));
        Ok((ledger, resumed))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn verified_bytes(&self) -> u64 {
        self.verified
    }

    /// Run on under `bounds` from here on (the settings as they read at this call); the file and its seal stay as opened.
    pub fn set_bounds(&mut self, bounds: Bounds) {
        self.bounds = bounds;
    }

    /// [`Self::file`] for a cold open: whoever has the writer lock first renumbers a chain whose disk has a new number.
    fn mounted(&self, max_bytes: Option<usize>) -> Result<Option<File>, Fault> {
        if chain::renumbered(&self.path).is_some() { drop(self.lock_bounded(max_bytes)?); }
        self.file()
    }

    fn file(&self) -> Result<Option<File>, Fault> {
        match std::fs::symlink_metadata(&self.path) {
            Ok(m) if m.is_file() && m.nlink() == 1 && m.uid() == euid() => {}
            Ok(_) => return Err(Fault::NotPrivate),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Fault::Read(format!("{}: {e}", self.path.display()))),
        }
        let file = open_no_follow(&self.path, OpenOptions::new().read(true), true)
            .map_err(|e| Fault::Read(format!("{}: {e}", self.path.display())))?;
        let meta = file
            .metadata()
            .map_err(|e| Fault::Read(format!("{}: {e}", self.path.display())))?;
        if !(meta.is_file() && meta.nlink() == 1 && meta.uid() == euid()) {
            return Err(Fault::NotPrivate);
        }
        Ok(Some(file))
    }

    /// The complete lines appended since the last read. A replaced or shortened file is read again from its start.
    /// The bytes the cold verification collected (`primed`) answer for `ledger[0..primed.len]` while the file still
    /// is the verified one — same device and inode, not shorter — so the first read after `open` takes only what was
    /// appended since, never a second pass over the prefix the verify already read.
    pub fn read(&mut self) -> Result<Tail, Fault> {
        self.read_inner(None)
    }

    /// A bounded JSONL read: malformed complete lines fail without advancing the cursor. Blank lines, valid
    /// non-objects and an incomplete tail do not become rows.
    pub fn read_bounded_jsonl(&mut self, max_bytes: usize) -> Result<Tail, Fault> {
        self.read_inner(Some(max_bytes))
    }

    fn read_inner(&mut self, max_bytes: Option<usize>) -> Result<Tail, Fault> {
        let (began, first) = (Instant::now(), self.key.is_none());
        let got = self.read_tail(max_bytes)?;
        // The first read of a cold open parses every row: a part of what a whole read takes.
        if let Some(whole) = self.whole.as_mut().filter(|_| first) { whole.took_s += began.elapsed().as_secs_f64(); }
        Ok(got)
    }

    fn read_tail(&mut self, max_bytes: Option<usize>) -> Result<Tail, Fault> {
        let moved = || Fault::Read("ledger changed before checkpoint refold; reopen it".into());
        let Some(file) = self.file()? else {
            if self.refold { return Err(moved()); }
            let reset = self.key.is_some() || self.offset > 0;
            (self.key, self.offset, self.primed) = (None, 0, None);
            self.digest = crate::crypto::Sha256Running::new();
            return Ok(Tail {
                reset,
                rows: Vec::new(),
                sizes: Vec::new(),
                offsets: Vec::new(),
                blanks: Vec::new(),
                file_bytes: 0,
            });
        };
        let meta = file
            .metadata()
            .map_err(|e| Fault::Read(format!("ledger stat: {e}")))?;
        chain::check_size(meta.len(), max_bytes).map_err(Fault::Read)?;
        let key = (meta.dev(), meta.ino());
        let reset = self.key != Some(key) || meta.len() < self.offset;
        let offset = if reset { 0 } else { self.offset };
        let primed = self.primed.as_ref().filter(|p| {
            (p.dev, p.ino) == key && meta.len() >= p.len && offset >= p.start
        });
        let (mut rows, mut sizes, mut offsets, mut blanks) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        // A rejected tap leaves no primed bytes. Use the normal collecting verifier for the
        // required second pass, not a raw read. Even a same-inode, same-size rewrite within
        // one timestamp tick must agree with the original chain mark. A fault leaves the
        // caller at byte zero; the union discards the member and reopens on its next read.
        let mut bytes = if self.refold {
            let original = self.seal.as_ref().filter(|s| s.holds(&meta)).ok_or_else(moved)?;
            let (current, bytes) = chain::verify_collect_bounded(&file, &self.path, &self.chain, max_bytes)
                .map_err(Fault::Read)?;
            if !current.holds(&meta) || current.mark != original.mark {
                return Err(moved());
            }
            bytes
        } else {
            Vec::with_capacity((meta.len() - offset) as usize)
        };
        if meta.len() == offset {
            self.refold = false;
            if reset {
                self.key = Some(key);
                self.offset = 0;
                self.digest = crate::crypto::Sha256Running::new();
            }
            self.release_primed(primed.is_some());
            return Ok(Tail { reset, rows, sizes, offsets, blanks, file_bytes: 0 });
        }
        let mut file_bytes = bytes.len() as u64;
        let mut at = offset + file_bytes;
        if let Some(p) = primed {
            let upto = meta.len().min(p.len);
            if at < upto {
                bytes.extend_from_slice(&p.bytes[(at - p.start) as usize..(upto - p.start) as usize]);
                at = upto;
            }
        }
        if at < meta.len() {
            let mut rest = vec![0u8; (meta.len() - at) as usize];
            let mut got = 0;
            while got < rest.len() {
                let n = file
                    .read_at(&mut rest[got..], at + got as u64)
                    .map_err(|e| Fault::Read(format!("ledger read: {e}")))?;
                if n == 0 {
                    break;
                }
                got += n;
            }
            rest.truncate(got);
            file_bytes = got as u64;
            bytes.extend_from_slice(&rest);
        }
        let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let mut line_at = offset;
        for raw in bytes[..complete].split_inclusive(|b| *b == b'\n') {
            let line = &raw[..raw.len() - 1];
            if line.is_empty() || max_bytes.is_some() && line.iter().all(u8::is_ascii_whitespace) {
                blanks.push(rows.len());
            } else {
                let row = if max_bytes.is_some() {
                    match crate::json::decode::<Value>(line) {
                        Ok(Value::Object(row)) => Some(row),
                        Ok(_) => None,
                        Err(e) => return Err(Fault::Read(format!("invalid JSON at byte {line_at}: {e}"))),
                    }
                } else {
                    crate::json::decode::<Row>(line).ok()
                };
                rows.push(row);
                sizes.push(line.len());
                offsets.push(line_at);
            }
            line_at += raw.len() as u64;
        }
        // Publish the cursor only if the entire complete batch was accepted.
        self.refold = false;
        if reset {
            self.key = Some(key);
            self.digest = crate::crypto::Sha256Running::new();
        }
        self.offset = offset + complete as u64;
        self.digest.update(&bytes[..complete]);
        self.release_primed(primed.is_some());
        Ok(Tail { reset, rows, sizes, offsets, blanks, file_bytes })
    }

    /// Drop the cold verification's bytes once the fold stands at or past their end (or the file moved): they answer
    /// only the first read. Every return of `read_inner` and `resume` comes through here so an idle resumed ledger
    /// never keeps its whole file in memory until its next append.
    fn release_primed(&mut self, matched: bool) {
        if !matched || self.primed.as_ref().is_some_and(|p| self.offset >= p.len) {
            self.primed = None;
        }
    }

    pub fn witness(&mut self) -> Result<bool, Fault> {
        let (Some(file), Some(seal)) = (self.file()?, self.seal.as_mut()) else {
            return Ok(false);
        };
        let size = file.metadata().map_err(|e| Fault::Read(format!("ledger stat: {e}")))?.len();
        chain::extend(seal, &file, &self.chain, size).map_err(Fault::Read)
    }

    pub fn resume(&mut self, offset: u64, prefix_sha256: &str, dev: u64, ino: u64) -> bool {
        if self.offset != 0 || self.key.is_some() {
            return false;
        }
        let Some(p) = self.primed.as_ref() else {
            return false;
        };
        if p.dev != dev || p.ino != ino || p.start != 0 || offset > p.len {
            return false;
        }
        let mut running = crate::crypto::Sha256Running::new();
        running.update(&p.bytes[..offset as usize]);
        if running.hexdigest() != prefix_sha256 {
            return false;
        }
        self.digest = running;
        self.offset = offset;
        self.key = Some((dev, ino));
        self.release_primed(true);
        true
    }

    /// The last seal for this exact file. A later device change must still prove every segment.
    pub fn chain_head(&self, meta: &std::fs::Metadata) -> Option<String> {
        let seal = self.seal.as_ref()?;
        seal.holds(meta).then(|| crate::crypto::hex_encode(&seal.mark))
    }

    /// The byte offset folded to — the cursor a checkpoint names.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// sha256 hex of `ledger[0..offset]`, the running digest a checkpoint cursor carries.
    pub fn digest_hex(&self) -> String {
        self.digest.hexdigest()
    }

    /// The running digest of `ledger[0..offset]`, which a fenced append carries past its line (crate::fence::past).
    pub fn digest(&self) -> &crate::crypto::Sha256Running {
        &self.digest
    }

    /// The writer lock every writer of this ledger takes, held until the guard drops. [`Fault::Busy`] is another writer;
    /// a lock file no wait can get is [`Fault::Open`], in words.
    pub fn lock(&self) -> Result<LockGuard, Fault> {
        self.lock_bounded(None)
    }

    fn lock_bounded(&self, max_bytes: Option<usize>) -> Result<LockGuard, Fault> {
        let deadline = Instant::now() + self.bounds.lock_wait;
        chain::lock_bounded(&self.path, deadline, self.bounds.lock_poll, max_bytes).map_err(|e| {
            let why = chain::lock_error(&self.path, &e, "");
            if why.is_empty() { Fault::Busy }
            else if max_bytes.is_some() && e.kind() == std::io::ErrorKind::InvalidData { Fault::Read(why) }
            else { Fault::Open(why) }
        })
    }

    pub fn append(&mut self, row: &Row) -> Result<(), Fault> {
        let line = self.line(row)?;
        self.append_line(&line)
    }

    pub fn line(&self, row: &impl serde::Serialize) -> Result<Vec<u8>, Fault> {
        let mut line = crate::json::encode(row)
            .map_err(|e| Fault::Write(format!("row encode: {e}")))?;
        line.push(b'\n');
        if line.len() > self.bounds.max_row_bytes {
            return Err(Fault::TooBig(self.bounds.max_row_bytes));
        }
        Ok(line)
    }

    /// Append a line `line` made, under the held lock: written, synced and sealed.
    pub fn append_line(&mut self, line: &[u8]) -> Result<(), Fault> {
        chain::append_bytes(&self.path, &mut self.seal, line).map_err(append_fault)
    }

    /// [`Ledger::append_line`] with its one write run inside `hold` ([`chain::append_bytes_under`]): no disk wait in there.
    pub fn append_line_under<E>(
        &mut self, line: &[u8], hold: impl FnOnce(&mut dyn FnMut()) -> Result<(), E>,
    ) -> Result<Result<(), Fault>, E> {
        Ok(chain::append_bytes_under(&self.path, &mut self.seal, line, hold)?.map_err(append_fault))
    }
}

fn append_fault(fault: AppendFault) -> Fault {
    match fault {
        AppendFault::NotPrivate => Fault::NotPrivate,
        AppendFault::Open(e) => Fault::Open(e.to_string()),
        AppendFault::Read(e) => Fault::Read(e),
        AppendFault::Torn => Fault::Torn,
        AppendFault::Write(e) => Fault::Write(e.to_string()),
    }
}

/// Read the lines at `(offset, len)` from `path` (no symlink follow), verifying each ends with `\n`, decodes as a JSON
/// object, and names `id`. Any short, missing, rewritten or wrong-id slot is an error: never a short or wrong history.
pub fn rows_at(path: &Path, spans: &[(u64, u32)], id: &str) -> Result<Vec<Row>, String> {
    if spans.is_empty() {
        return Ok(Vec::new());
    }
    let file = open_no_follow(path, OpenOptions::new().read(true), true)
        .map_err(|e| format!("ledger {} no longer reads: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("ledger {} no longer reads: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("ledger {} is not a regular file", path.display()));
    }
    let file_len = meta.len();
    let mut out = Vec::with_capacity(spans.len());
    for &(start, len) in spans {
        let moved = || format!("ledger {} holds no line of {id} at byte {start}: it was rewritten under its fold", path.display());
        let need = u64::from(len) + 1;
        if start.checked_add(need).is_none_or(|end| end > file_len) {
            return Err(moved());
        }
        let buf_len = usize::try_from(need).map_err(|_| moved())?;
        let mut bytes = vec![0u8; buf_len];
        file.read_exact_at(&mut bytes, start).map_err(|_| moved())?;
        if bytes.pop() != Some(b'\n') {
            return Err(moved());
        }
        let row: Row = crate::json::decode(&bytes).map_err(|_| moved())?;
        let named = match row.get("id") {
            Some(Value::String(s)) => s == id,
            Some(Value::Number(n)) => n.to_string() == id,
            _ => false,
        };
        if !named {
            return Err(moved());
        }
        out.push(row);
    }
    Ok(out)
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("g5ledger-hard-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rows_at_rejects_non_regular_files_and_does_not_preallocate_past_eof() {
        let dir = Scratch::new();
        let path = dir.0.join("ledger.jsonl");
        std::fs::write(&path, b"{\"id\":\"a\"}\n").unwrap();

        let (res, peak) = crate::teeth::peak(|| rows_at(&path, &[(0, 32 << 20)], "a"));
        assert!(res.is_err());
        assert!(
            peak < (1 << 20),
            "rows_at past EOF preallocated {peak} bytes"
        );

        let (ovf, ovf_peak) = crate::teeth::peak(|| rows_at(&path, &[(u64::MAX, 32 << 20)], "a"));
        assert!(ovf.is_err());
        assert!(
            ovf_peak < (1 << 20),
            "rows_at overflowing offset preallocated {ovf_peak} bytes"
        );

        let dir_err = rows_at(&dir.0, &[(0, 1)], "a").unwrap_err();
        assert!(
            dir_err.contains("not a regular file"),
            "expected non-regular file rejection, got: {dir_err}"
        );

        let ok = rows_at(&path, &[(0, 10)], "a").unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].get("id").and_then(Value::as_str), Some("a"));
    }

    #[test]
    fn resumed_prefix_covers_chunk_edges_and_the_last_partial_chunk() {
        let dir = std::env::temp_dir().join(format!("g5ledger-prefix-edges-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl");
        const CHUNK: usize = 64 << 10;
        let bytes = format!("{{\"id\":\"a\",\"pad\":\"{}\"}}\n", "a".repeat(2 * CHUNK + 37)).into_bytes();
        std::fs::write(&path, &bytes).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let digest = crate::crypto::sha256_hex(&bytes);
        let open = |sha: &str| Ledger::open_resuming(path.clone(), Bounds::default(), meta.len(), sha, meta.dev(), meta.ino());
        {
            let mut writer = Ledger::open(path.clone(), Bounds::default()).unwrap();
            let _lock = writer.lock().unwrap();
            writer.append_line(b"{\"id\":\"tail\"}\n").unwrap();
        }
        let original = std::fs::read(&path).unwrap();
        assert!(open(&digest).unwrap().1);
        for i in [0, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK - 1, 2 * CHUNK, bytes.len() - 1] {
            let mut changed = original.clone();
            changed[i] ^= 1;
            std::fs::write(&path, changed).unwrap();
            assert!(matches!(open(&digest), Err(Fault::Read(ref why)) if why.contains("chain content mismatch")), "at {i}");
            std::fs::write(&path, &original).unwrap();
            assert!(open(&digest).unwrap().1);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejected_checkpoint_refolds_only_the_verified_generation() {
        let dir = std::env::temp_dir().join(format!("g5ledger-refold-generation-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("events.jsonl");
        std::fs::write(&path, b"{\"id\":\"first\"}\n").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let open = || Ledger::open_resuming(path.clone(), Bounds::default(), meta.len(), "stale", meta.dev(), meta.ino()).unwrap();
        let (mut stable, accepted) = open();
        assert!(!accepted);
        let tail = stable.read().unwrap();
        assert_eq!((tail.rows.len(), tail.file_bytes), (1, meta.len()));
        assert_eq!(stable.read().unwrap().file_bytes, 0);
        // Legacy open + resume folds its verified snapshot. A streaming fallback can instead
        // refuse a changed generation, but must never publish its replacement as the original.
        let mut legacy = Ledger::open(path.clone(), Bounds::default()).unwrap();
        assert!(!legacy.resume(meta.len(), "stale", meta.dev(), meta.ino()));
        let (mut rewritten, accepted) = open();
        assert!(!accepted);
        std::fs::write(&path, b"{\"id\":\"other\"}\n").unwrap();
        assert_eq!(legacy.read().unwrap().rows[0].as_ref().unwrap()["id"], "first");
        match rewritten.read() {
            Ok(t) => assert_eq!(t.rows[0].as_ref().unwrap()["id"], "first"),
            Err(Fault::Read(_)) => assert_eq!(rewritten.offset(), 0),
            Err(e) => panic!("unexpected fault: {e:?}"),
        }
        let (mut rotating, accepted) = open();
        assert!(!accepted);
        let replacement = dir.join("next.jsonl");
        std::fs::write(&replacement, b"{\"id\":\"second\"}\n").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(matches!(rotating.read(), Err(Fault::Read(_))), "the reader must reopen after rotation");
        assert_eq!(rotating.offset(), 0);
        let (mut fresh, accepted) = open();
        assert!(!accepted);
        assert_eq!(fresh.read().unwrap().rows[0].as_ref().unwrap()["id"], "second");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_chain_follows_its_disk_to_a_new_number_only_by_its_volume_witness() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("g5ledger-volume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cards.jsonl");
        let (chain, note, copy) = (chain::chain_path(&path), dir.join("cards.jsonl.volume"), dir.join("copy"));
        let bounds = Bounds { lock_wait: Duration::from_secs(20), ..Bounds::default() };
        for n in 0..3 {
            let mut writer = Ledger::open(path.clone(), bounds).unwrap();
            let _held = writer.lock().unwrap();
            writer.append_line(format!("{{\"id\":\"{n}\"}}\n").as_bytes()).unwrap();
        }
        let file = File::open(&path).unwrap();
        let meta = file.metadata().unwrap();
        let (dev, ino, volume) = (meta.dev(), meta.ino(), chain::volume_id(&file).expect("a volume id in this fixture"));
        let words = |device: u64, inode: u64, volume: u64| serde_json::json!({"device": device, "inode": inode, "volume": volume}).to_string().into_bytes();
        let put = |at: &Path, bytes: &[u8]| {
            let _ = std::fs::remove_file(at);
            std::fs::write(at, bytes).unwrap();
            std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        let (rows, now, here, was) = (std::fs::read(&path).unwrap(), std::fs::read(&chain).unwrap(), words(dev, ino, volume), words(dev ^ 1, ino, volume));
        let mut old = now.clone();
        for record in old[chain::MAGIC.len()..].as_chunks_mut::<{ chain::RECORD }>().0 {
            record[..8].copy_from_slice(&(dev ^ 1).to_le_bytes());
        }
        // A bounded cold read must refuse before either sidecar moves, even when the web fold locks first.
        let cap = Some(rows.len() - 1);
        for locked in [false, true] {
            put(&chain, &old);
            put(&note, &was);
            if locked {
                assert!(matches!(chain::lock_bounded(&path, Instant::now(), bounds.lock_poll, cap),
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidData && e.to_string().contains("byte limit")));
            } else {
                assert!(matches!(Ledger::open_bounded(path.clone(), bounds, cap), Err(Fault::Read(why)) if why.contains("byte limit")));
            }
            assert_eq!(std::fs::read(&chain).unwrap(), old);
            assert_eq!(std::fs::read(&note).unwrap(), was);
        }
        assert_eq!(Ledger::open(path.clone(), bounds).unwrap().read().unwrap().rows.len(), 3);
        // Six open it at once, half of them under the lock, as the cards and the dispatch record do.
        for _ in 0..20 {
            put(&chain, &old);
            put(&note, &was);
            std::thread::scope(|s| for n in 0..6 {
                let path = &path;
                s.spawn(move || {
                    let _held = (n % 2 == 0).then(|| chain::lock(path, Instant::now() + bounds.lock_wait, bounds.lock_poll).unwrap());
                    assert_eq!(Ledger::open(path.clone(), bounds).unwrap().read().unwrap().rows.len(), 3);
                });
            });
            assert_eq!((std::fs::read(&chain).unwrap(), std::fs::read(&note).unwrap()), (now.clone(), here.clone()));
        }
        // It stopped between the chain and its witness; and a witness that was never there, or is another file's, is learned.
        for before in [&was[..], b"", &words(dev, ino ^ 1, volume)] {
            put(&note, before);
            Ledger::open(path.clone(), bounds).unwrap();
            assert_eq!(std::fs::read(&note).unwrap(), here);
        }
        let flip = |bytes: &[u8], at: usize| { let mut bytes = bytes.to_vec(); bytes[at] ^= 1; bytes };
        let (last, one) = (old.len(), chain::RECORD);
        // A new number changes nothing about what is accepted: each damage is judged under both, with and without the lock.
        let row = |more: &str| [&rows[..], more.as_bytes()].concat();
        for (name, records, rows, opens) in [
            ("one record less", last - one, rows.clone(), true), ("one byte less", last - 1, rows.clone(), true),
            ("no whole record", 8 + one - 1, rows.clone(), true), ("an unsealed row", last, row("{}\n"), true), ("half a row", last, row("{\"i"), true),
            ("another byte", last, flip(&rows, 7), false), ("rows cut", last, rows[..rows.len() / 3].to_vec(), false),
        ] {
            for (records, note_of) in [(&now[..records], &here), (&old[..records], &was)] {
                for locked in [false, true] {
                    put(&chain, records);
                    put(&note, note_of);
                    std::fs::write(&path, &rows).unwrap();
                    let held = locked.then(|| chain::lock(&path, Instant::now(), bounds.lock_poll));
                    let opened = !matches!(held, Some(Err(_))) && Ledger::open(path.clone(), bounds).is_ok();
                    assert_eq!(opened, opens, "{name}, {}, locked {locked}", if note_of == &was { "a new number" } else { "the same number" });
                    assert_eq!(std::fs::read(&path).unwrap(), rows, "{name}");
                    if !opens { assert_eq!(std::fs::read(&chain).unwrap(), records, "{name}"); }
                    drop(held);
                    if opens && rows.ends_with(b"\n") {
                        let mut writer = Ledger::open(path.clone(), bounds).unwrap();
                        let _held = writer.lock().unwrap();
                        writer.append_line(b"{\"id\":\"next\"}\n").unwrap();
                        Ledger::open(path.clone(), bounds).unwrap();
                        assert_eq!(std::fs::read(&note).unwrap(), here, "{name}");
                    }
                }
            }
        }
        let refused = |name: &str, records: &[u8], rows: &[u8]| {
            put(&chain, records);
            std::fs::write(&path, rows).unwrap();
            // Busy would be an opener that waited for the lock its own caller holds.
            let open = |held: &str| assert!(matches!(Ledger::open(path.clone(), bounds), Err(Fault::Read(_) | Fault::Open(_))), "{name}{held}");
            open("");
            if let Ok(_held) = chain::lock(&path, Instant::now(), bounds.lock_poll) { open(", under the lock"); }
            assert_eq!((std::fs::read(&chain).unwrap(), std::fs::read(&path).unwrap()), (records.to_vec(), rows.to_vec()), "{name}");
        };
        for (name, witness) in [
            ("no witness", None), ("torn", Some(was[..was.len() - 1].to_vec())), ("this device", Some(here.clone())), ("a third device", Some(words(dev ^ 2, ino, volume))),
            ("another inode", Some(words(dev ^ 1, ino ^ 1, volume))), ("no volume", Some(words(dev ^ 1, ino, 0))), ("another volume", Some(words(dev ^ 1, ino, volume ^ 2))),
        ] {
            let _ = std::fs::remove_file(&note);
            if let Some(bytes) = &witness { put(&note, bytes); }
            refused(name, &old, &rows);
            assert_eq!(std::fs::read(&note).ok(), witness, "{name}");
        }
        put(&note, &was);
        refused("another seal", &flip(&old, last - 1), &rows);
        refused("one record of this device", &[&old[..last - one], &now[last - one..]].concat(), &rows);
        std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o644)).unwrap();
        refused("a witness others read", &old, &rows);
        put(&note, &was);
        std::fs::hard_link(&note, &copy).unwrap();
        refused("a witness of two names", &old, &rows);
        std::fs::remove_file(&note).unwrap();
        std::os::unix::fs::symlink(&copy, &note).unwrap();
        refused("a linked witness", &old, &rows);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
