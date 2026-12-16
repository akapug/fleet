//! One append-only JSONL ledger as gen3 keeps them (fleetd/ledgerfile.py): every write appends a whole row under the
//! writer lock (`<ledger>.lock`, flock through the base crate), the row is synced, and the append is sealed in gen3's
//! causal chain (`chain`, `<ledger>.chain`). A reader keeps its place, so each read takes only the bytes appended since
//! the last one. Duty 8's task record and the owner's two queues (fleetd-chat owner_cards, fleetd-tasks owner) are folds
//! over this; what a row means is theirs, and this module only moves bytes.

use crate::{
    fs::{
        chain::{self, AppendFault, Seal},
        open_no_follow, LockGuard,
    },
    peer::effective_uid as euid,
};
use serde_json::{Map, Value};
use std::fs::{File, OpenOptions};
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
    /// The bytes this read took from the file itself, past what the cold verification already held (gen3
    /// `Ledger.bytes_read`, the tail past the cursor): the warm-up's line counts them (crate::warmup).
    pub file_bytes: u64,
}

/// The bounds a ledger runs under, each a setting with its named default (fleetd-tasks settings: `ledger.lock_wait_s`,
/// `ledger.lock_poll_ms`, `ledger.max_row_bytes`).
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    pub lock_wait: Duration,
    pub lock_poll: Duration,
    pub max_row_bytes: usize,
}

impl Default for Bounds {
    /// The settings' named defaults: a 30 s writer-lock wait polled every 5 ms, and gen3 ledgerfile.MAX_EVENT_BYTES.
    fn default() -> Bounds {
        Bounds { lock_wait: Duration::from_secs(30), lock_poll: Duration::from_millis(5), max_row_bytes: 64 << 10 }
    }
}

/// The bytes the cold verification already read, kept so the fold's first `read` serves them instead of reading the
/// file a second time (gen3 2f130bd5725e's single-read cure; `chain::verify_collect` / `chain::verify_tap_bounded`).
/// `dev`/`ino`/`start`/`len` are the verified file's identity and byte span: `bytes` is `ledger[start..len]`
/// exactly as the seal proved them (`start == 0` on a whole open, `start == offset` on a resumed tail-only open).
struct Primed {
    dev: u64,
    ino: u64,
    start: u64,
    len: u64,
    bytes: Vec<u8>,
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
    /// The bytes the cold verification read at `open` (gen3 `Ledger.verified_bytes`).
    verified: u64,
    key: Option<(u64, u64)>,
    offset: u64,
    /// The running sha256 of `ledger[0..offset]` — gen3 `Fold.digest`. Fed only the complete bytes
    /// `read` commits, so it always covers exactly the cursor a checkpoint would name.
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
            key: None,
            offset: 0,
            digest: crate::crypto::Sha256Running::new(),
        }
    }

    /// The ledger at `path`, its chain verified cold when the file exists, as gen3 opens one. A chain that does not
    /// verify is an unreadable ledger, never an empty one. The verification's own read is kept (`primed`), so the
    /// first `read` folds those bytes instead of reading the file again.
    pub fn open(path: PathBuf, bounds: Bounds) -> Result<Ledger, Fault> {
        Self::open_bounded(path, bounds, None)
    }

    /// Open with a ceiling on the whole ledger, checked on the descriptor that cold verification uses.
    pub fn open_bounded(path: PathBuf, bounds: Bounds, max_bytes: Option<usize>) -> Result<Ledger, Fault> {
        let mut ledger = Self::empty(path, bounds);
        if let Some(file) = ledger.file()? {
            let (seal, bytes) = chain::verify_collect_bounded(&file, &ledger.path, &ledger.chain, max_bytes)
                .map_err(Fault::Read)?;
            ledger.verified = bytes.len() as u64;
            ledger.primed = Some(Primed { dev: seal.dev, ino: seal.ino, start: 0, len: seal.end, bytes });
            ledger.seal = Some(seal);
        }
        Ok(ledger)
    }

    /// Open the ledger at `path` while streaming a checkpoint prefix proof through cold verification
    /// (gen3 `ledgerfile.PrefixTap`): bytes `< offset` hash directly into the running digest without
    /// buffering `0..offset` on the heap, and only the uncheckpointed tail `[offset..size)` is kept
    /// in `primed` for the first [`Self::read`].
    ///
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
        let mut ledger = Self::empty(path, bounds);
        let Some(file) = ledger.file()? else {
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
        Ok((ledger, resumed))
    }

    #[cfg(test)]
    fn primed_bytes(&self) -> usize {
        self.primed.as_ref().map_or(0, |p| p.bytes.len())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The bytes the cold verification read when this ledger was opened (gen3 `Ledger.verified_bytes`).
    pub fn verified_bytes(&self) -> u64 {
        self.verified
    }

    /// Run on under `bounds` from here on (the settings as they read at this call); the file and its seal stay as opened.
    pub fn set_bounds(&mut self, bounds: Bounds) {
        self.bounds = bounds;
    }

    fn file(&self) -> Result<Option<File>, Fault> {
        match std::fs::symlink_metadata(&self.path) {
            // gen3 `_verify_once` and `append_rows_unlocked`: an owned regular file with one name.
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

    /// gen3 `ledgerfile.sealed` for a reader: whether every byte the file holds past what this ledger proved is sealed by
    /// the append protocol (crate::chain::extend), so its proven prefix was appended to, never rewritten. A ledger that was
    /// never proved, or is gone, is not.
    pub fn witness(&mut self) -> Result<bool, Fault> {
        let (Some(file), Some(seal)) = (self.file()?, self.seal.as_mut()) else {
            return Ok(false);
        };
        let size = file.metadata().map_err(|e| Fault::Read(format!("ledger stat: {e}")))?.len();
        chain::extend(seal, &file, &self.chain, size).map_err(Fault::Read)
    }

    /// gen3 `Fold.resume` + foldcheckpoint's prefix proof, on the bytes the cold verification
    /// already read: install a checkpoint's cursor — folded to `offset` of THIS file (device and
    /// inode `dev`/`ino`) whose first `offset` bytes hash to `prefix_sha256`. Only before the
    /// first read; -> whether it took. The proof reads no file byte: `primed` holds the verified
    /// file, so the resumed prefix is hashed in memory and the fold's first `read` takes only the
    /// tail — the ledger is read once, by the verification (gen3 2f130bd5725e's single-read
    /// property). A file whose device or inode moved, or whose prefix reads other bytes, refuses
    /// and the fold reads whole.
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

    /// The writer lock every writer of this ledger takes, held until the guard drops.
    pub fn lock(&self) -> Result<LockGuard, Fault> {
        let deadline = Instant::now() + self.bounds.lock_wait;
        chain::lock(&self.path, deadline, self.bounds.lock_poll).map_err(|_| Fault::Busy)
    }

    /// Append one whole row under the held lock (gen3 `append_rows_unlocked`): within the line cap, written, synced and
    /// sealed. The caller reads it back into its fold.
    pub fn append(&mut self, row: &Row) -> Result<(), Fault> {
        let line = self.line(row)?;
        self.append_line(&line)
    }

    /// The line `row` appends as (gen3's compact JSON and a newline), within the line cap.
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

    #[test]
    fn open_resuming_streams_prefix_and_retains_only_tail() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let dir = std::env::temp_dir().join(format!("g5ledger-tap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tasks.jsonl");

        // Build a 16+ MiB prefix ledger.
        let pad = "x".repeat(4000);
        {
            let mut f = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&path).unwrap();
            let mut w = std::io::BufWriter::new(&mut f);
            for i in 0..4200u64 {
                let line = format!("{{\"id\":\"task/{}\",\"rev\":{i},\"pad\":\"{pad}\"}}\n", i % 4);
                w.write_all(line.as_bytes()).unwrap();
            }
            w.flush().unwrap();
        }
        let meta = std::fs::metadata(&path).unwrap();
        let (dev, ino, prefix_len) = (meta.dev(), meta.ino(), meta.len());
        assert!(prefix_len >= (16 << 20), "prefix must exceed 16 MiB: {prefix_len}");
        let prefix_sha = crate::crypto::sha256_file(&path).unwrap();

        // Append a small sealed tail (writes FLCHAIN2 root + tail seals).
        {
            let mut appender = Ledger::open(path.clone(), Bounds::default()).unwrap();
            let _held = appender.lock().unwrap();
            for (id, st) in [("task/tail-1", "open"), ("task/tail-2", "done")] {
                let mut row = Row::new();
                row.insert("id".into(), Value::String(id.into()));
                row.insert("status".into(), Value::String(st.into()));
                appender.append(&row).unwrap();
            }
        }
        let full_len = std::fs::metadata(&path).unwrap().len();
        let tail_len = full_len - prefix_len;
        assert!(tail_len > 0 && tail_len < 4096, "expected tiny tail: {tail_len}");
        let full_sha = crate::crypto::sha256_file(&path).unwrap();

        // Resumed open streams 0..prefix_len without buffering it; primed holds strictly tail_len.
        let (opened, open_peak) = crate::teeth::peak(|| {
            Ledger::open_resuming(path.clone(), Bounds::default(), prefix_len, &prefix_sha, dev, ino)
        });
        let (mut ledger, resumed) = opened.unwrap();
        assert!(resumed, "matching checkpoint must resume");
        assert_eq!(ledger.primed_bytes(), tail_len as usize, "primed must hold strictly tail bytes");
        assert!(
            open_peak < (1 << 20),
            "open_resuming allocated {open_peak} B peak for a {prefix_len} B prefix + {tail_len} B tail"
        );
        assert_eq!(ledger.verified_bytes(), full_len);

        // First read serves primed tail with zero file I/O and advances running digest to full_sha.
        let tail = ledger.read().unwrap();
        assert!(!tail.reset);
        assert_eq!(tail.file_bytes, 0, "tail came from PrefixTap without re-reading disk");
        assert_eq!(tail.rows.len(), 2);
        assert_eq!(ledger.primed_bytes(), 0, "primed dropped after tail consumed");
        assert_eq!(ledger.offset(), full_len);
        assert_eq!(ledger.digest_hex(), full_sha);

        // Resuming at EOF (zero tail) retains 0 primed bytes and < 1 MiB peak heap.
        let (eof_open, eof_peak) = crate::teeth::peak(|| {
            Ledger::open_resuming(path.clone(), Bounds::default(), full_len, &full_sha, dev, ino)
        });
        let (mut eof_ledger, eof_resumed) = eof_open.unwrap();
        assert!(eof_resumed);
        assert_eq!(eof_ledger.primed_bytes(), 0);
        assert!(eof_peak < (1 << 20), "EOF open_resuming peaked at {eof_peak} B");
        let empty_tail = eof_ledger.read().unwrap();
        assert!(!empty_tail.reset);
        assert!(empty_tail.rows.is_empty());
        assert_eq!(empty_tail.file_bytes, 0);

        // Fail closed on wrong digest, wrong inode, and offset > size (primed_bytes == 0, offset == 0).
        for (off, sha, d, i) in [
            (prefix_len, "0".repeat(64), dev, ino),
            (prefix_len, prefix_sha.clone(), dev, ino.wrapping_add(1)),
            (full_len + 1, full_sha.clone(), dev, ino),
        ] {
            let (bad_ledger, bad_resumed) =
                Ledger::open_resuming(path.clone(), Bounds::default(), off, &sha, d, i).unwrap();
            assert!(!bad_resumed, "invalid checkpoint must not resume");
            assert_eq!(bad_ledger.primed_bytes(), 0);
            assert_eq!(bad_ledger.offset(), 0);
        }

        // Legacy open + resume (single-pass SHA-256) on a small file still matches full_sha after tail read.
        let small = dir.join("small.jsonl");
        std::fs::write(&small, b"{\"id\":\"a\"}\n{\"id\":\"b\"}\n").unwrap();
        let smeta = std::fs::metadata(&small).unwrap();
        let first_line = b"{\"id\":\"a\"}\n";
        let first_sha = crate::crypto::sha256_hex(first_line);
        let mut legacy = Ledger::open(small.clone(), Bounds::default()).unwrap();
        assert!(legacy.resume(first_line.len() as u64, &first_sha, smeta.dev(), smeta.ino()));
        let t = legacy.read().unwrap();
        assert_eq!(t.rows.len(), 1);
        assert_eq!(legacy.digest_hex(), crate::crypto::sha256_file(&small).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
