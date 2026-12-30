
use super::{fadvise_dontneed_range, open_no_follow, wait_lock, LockGuard, COLD_FADVISE_BYTES};
use crate::{
    crypto::{sha256, Sha256Running},
    peer::effective_uid as euid,
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(test)]
thread_local! {
    static BETWEEN_CHECKS: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
}

/// Hold the seam for ONE TEST on THIS thread: the hook is thread-local, so only this thread's `append_bytes`
/// calls take it, and the guard clears it on drop. No lock, no cross-test visibility.
#[cfg(test)]
fn with_seam(hook: fn(&Path)) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BETWEEN_CHECKS.with(|cell| cell.set(None));
        }
    }
    BETWEEN_CHECKS.with(|cell| cell.set(Some(hook)));
    Reset
}

pub const MAGIC: &[u8; 8] = b"FLCHAIN2";
pub const RECORD: usize = 96;
/// The old metadata chain's record size: a chain in that format is no content evidence and is sealed afresh.
const LEGACY_RECORD: u64 = 112;
const READ_CHUNK: usize = 64 << 10;
const ADVISE_STRIDE: u64 = 16 << 20;

/// What a verification proved: the ledger's identity, the end of its sealed bytes and the last seal, the chain's verified size and file identity, and the record a crash left owed (the unsealed suffix, or the whole first root) to write before the next append's.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Seal {
    pub dev: u64,
    pub ino: u64,
    pub end: u64,
    pub mark: [u8; 32],
    chain_size: u64,
    ledger_stamp: Identity,
    chain_stamp: Option<Identity>,
    pending: Vec<u8>,
}

impl Seal {
    /// Whether `meta` still describes the ledger whose bytes this seal witnessed.
    pub fn holds(&self, meta: &Metadata) -> bool {
        self.end == meta.len() && self.ledger_stamp == identity(meta)
    }
}

/// Whether the ledger is the SAME FILE at the SAME SIZE as it was on entry — the restat's operand comparison.
fn unchanged_since(entry: &Metadata, after: &Metadata) -> bool {
    identity(entry) == identity(after)
}

pub fn seed() -> [u8; 32] {
    sha256(&[MAGIC])
}

/// Compare both timestamps at full resolution, including in a same-length rewrite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    key: (u64, u64),
    mode: u32,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

/// own-stamp: holds mode beside the identity, and pairs both times
fn identity(meta: &Metadata) -> Identity {
    Identity {
        key: (meta.dev(), meta.ino()),
        mode: meta.mode(),
        len: meta.len(),
        mtime: (meta.mtime(), meta.mtime_nsec()),
        ctime: (meta.ctime(), meta.ctime_nsec()),
    }
}

fn owned_regular(meta: &Metadata) -> bool {
    meta.is_file() && meta.nlink() == 1 && meta.uid() == euid()
}

fn private_chain(meta: &Metadata) -> bool {
    owned_regular(meta) && meta.mode() & 0o077 == 0
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

pub fn chain_path(path: &Path) -> PathBuf {
    sidecar(path, ".chain")
}

pub fn lock(path: &Path, deadline: Instant, poll: Duration) -> io::Result<LockGuard> {
    lock_bounded(path, deadline, poll, None)
}

/// The lock alone: nothing beside it is read or renumbered.
fn hold(path: &Path, deadline: Instant, poll: Duration) -> io::Result<LockGuard> {
    fn open(path: &Path) -> io::Result<File> {
        let file = open_no_follow(
            path,
            OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600),
            true,
        )?;
        if !owned_regular(&file.metadata()?) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "ledger lock is not an owned private regular file"));
        }
        Ok(file)
    }
    wait_lock(&sidecar(path, ".lock"), open, deadline, poll)
}

/// Like [`lock`], but the first holder's remount proof obeys the same byte limit as the ensuing read.
pub fn lock_bounded(path: &Path, deadline: Instant, poll: Duration, max_bytes: Option<usize>) -> io::Result<LockGuard> {
    let held = hold(path, deadline, poll)?;
    if let Some((file, was)) = renumbered(path) {
        let still = || (Volume::noted(path) == Some(was)).then_some(()).ok_or_else(|| io::Error::other("its volume witness changed"));
        let proof = Remount { device: was.device, inode: was.inode, volume: was.volume, cursor: None };
        renumber_bounded(path, &file, &held, proof, max_bytes, still).map_err(|why| {
            let why = format!("{}: its disk has another device number than its append chain names, and the chain was not renumbered: {why}", path.display());
            io::Error::new(io::ErrorKind::InvalidData, why)
        })?;
        eprintln!("fleetd: ledger {}: verified the same volume, its device was {}", path.display(), was.device);
        note(path, &file);
    }
    Ok(held)
}

/// What tells a ledger from any other once its disk has another device number: `<ledger>.volume`, private, written by the
/// first proof of the chain on a device ([`note`]).
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Volume {
    device: u64,
    inode: u64,
    volume: u64,
}

impl Volume {
    fn of(file: &File) -> Option<Volume> {
        let meta = file.metadata().ok()?;
        Some(Volume { device: meta.dev(), inode: meta.ino(), volume: volume_id(file)? })
    }

    /// One that is absent, linked, another user's or torn proves nothing.
    fn noted(path: &Path) -> Option<Volume> {
        let (file, _) = open_chain(&sidecar(path, ".volume")).ok()??;
        let mut text = Vec::new();
        file.take(256).read_to_end(&mut text).ok()?;
        crate::json::decode(&text).ok()
    }
}

/// The ledger and its witness, where its chain still names the device its volume had before. A new number changes nothing
/// about what is accepted: [`renumber`] proves what an open under the old one would, and only the witness is needed besides.
/// A chain without one whole record names no device, and opens as it always did. A ledger with a custody cursor keeps its witness there (fleetd-tasks `fence`).
pub(crate) fn renumbered(path: &Path) -> Option<(File, Volume)> {
    let was = Volume::noted(path)?;
    if fs::symlink_metadata(path).is_ok_and(|m| m.dev() == was.device) { return None; }
    let mut head = [0u8; MAGIC.len() + RECORD];
    open_chain(&chain_path(path)).ok()??.0.read_exact_at(&mut head, 0).ok()?;
    // fail-open-allow: a ledger that does not read is not renumbered, and the open that follows says why
    let file = open_no_follow(path, OpenOptions::new().read(true), true).ok()?;
    let now = Volume::of(&file)?;
    let same = now.device != was.device && now == (Volume { device: now.device, ..was });
    (same && head.strip_prefix(MAGIC)?.starts_with(&was.device.to_le_bytes()) && !fenced(path)).then_some((file, was))
}

fn fenced(path: &Path) -> bool {
    fs::symlink_metadata(sidecar(path, ".custody.json")).is_ok()
}

/// Keep the witness of a ledger just proved on this device, once: it is for a later start, so one that cannot be written
/// closes no ledger that reads.
fn note(path: &Path, file: &File) {
    static SAID: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let Some(now) = Volume::of(file).filter(|now| Volume::noted(path) != Some(*now) && !fenced(path)) else { return };
    let kept = crate::json::encode(&now).map_err(|e| e.to_string())
        .and_then(|text| super::replace_atomic(&sidecar(path, ".volume"), &text, super::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string()));
    if let Err(why) = kept {
        if SAID.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_owned()) {
            eprintln!("fleetd: ledger {}: its volume was not noted ({why})", path.display());
        }
    }
}

/// [`lock`], a refusal in words: `held` when another writer kept it, else what is wrong with the lock file and the act.
pub fn lock_said(path: &Path, deadline: Instant, poll: Duration, held: &str) -> Result<LockGuard, String> {
    lock(path, deadline, poll).map_err(|e| lock_error(path, &e, held))
}

/// Describe a writer lock failure against the ledger's lock sidecar.
pub fn lock_error(path: &Path, error: &io::Error, held: &str) -> String {
    super::lock_refusal(&sidecar(path, ".lock"), error, held)
}

/// Non-blocking probe for whether a writer currently holds `<ledger>.lock` ([`lock`]).
/// Opens the existing lock file read-only without `O_CREAT` (emitting no `IN_CLOSE_WRITE`),
/// tests `LOCK_SH | LOCK_NB`, and answers `false` when the lock file is absent or uncontended.
pub fn lock_held(path: &Path) -> bool {
    flock_held(&sidecar(path, ".lock"))
}

/// [`lock_held`] for a lock file named as it stands, such as one another program's flock(2) takes.
pub fn flock_held(lock_path: &Path) -> bool {
    // fail-open-allow: a missing or unreadable sidecar lock means no proven writer hold, so callers fail open
    let Ok(file) = open_no_follow(lock_path, OpenOptions::new().read(true), true) else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

/// How a record begins: the ledger's device and inode.
fn place((dev, ino): (u64, u64)) -> [u8; 16] {
    (u128::from(ino) << 64 | u128::from(dev)).to_le_bytes()
}

fn pack(
    dev: u64,
    ino: u64,
    start: u64,
    end: u64,
    previous: &[u8; 32],
    seal: &[u8; 32],
) -> [u8; RECORD] {
    let mut out = [0u8; RECORD];
    for (i, word) in [dev, ino, start, end].into_iter().enumerate() {
        out[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    out[32..64].copy_from_slice(previous);
    out[64..96].copy_from_slice(seal);
    out
}

/// While [`verify_tap_bounded`] streams the ledger in 64 KiB chunks, bytes `< offset` feed `prefix_hasher`
/// directly in L1 cache (never buffered on the heap) and only bytes `>= offset` append into `tail`.
/// When `(dev, ino)` does not match `(expected_dev, expected_ino)` or `offset > size`, `matched_identity`
/// stays `false` and neither `prefix_hasher` nor `tail` accumulates bytes.
pub(crate) struct PrefixTap {
    expected_dev: u64,
    expected_ino: u64,
    offset: u64,
    pub(crate) matched_identity: bool,
    pub(crate) prefix_hasher: Sha256Running,
    pub(crate) tail: Vec<u8>,
}

impl PrefixTap {
    pub(crate) fn new(expected_dev: u64, expected_ino: u64, offset: u64) -> Self {
        Self {
            expected_dev,
            expected_ino,
            offset,
            matched_identity: false,
            prefix_hasher: Sha256Running::new(),
            tail: Vec::new(),
        }
    }

    fn prepare(&mut self, dev: u64, ino: u64, size: u64) {
        if dev == self.expected_dev && ino == self.expected_ino && self.offset <= size {
            self.matched_identity = true;
            let tail_len = (size - self.offset) as usize;
            if tail_len > 0 {
                self.tail.reserve_exact(tail_len);
            }
        }
    }

    fn feed(&mut self, at: u64, chunk: &[u8]) {
        if !self.matched_identity || chunk.is_empty() {
            return;
        }
        if at < self.offset {
            let prefix_len = (self.offset - at).min(chunk.len() as u64) as usize;
            self.prefix_hasher.update(&chunk[..prefix_len]);
            if prefix_len < chunk.len() {
                self.tail.extend_from_slice(&chunk[prefix_len..]);
            }
        } else {
            self.tail.extend_from_slice(chunk);
        }
    }
}

enum Sink<'a> {
    None,
    All(&'a mut Vec<u8>),
    Tap(&'a mut PrefixTap),
    Remount { previous: (u64, u64), digest: Option<&'a mut Sha256Running>, records: &'a mut Vec<u8> },
}

impl Sink<'_> {
    fn feed(&mut self, at: u64, chunk: &[u8]) {
        match self {
            Self::None => {}
            Self::All(bytes) => bytes.extend_from_slice(chunk),
            Self::Tap(tap) => tap.feed(at, chunk),
            Self::Remount { digest, .. } => if let Some(digest) = digest { digest.update(chunk) },
        }
    }
}

/// H(previous + ledger[start..end]), streamed in [`READ_CHUNK`] pieces through [`Sha256Running`] (zero whole-segment allocation).
fn segment(
    ledger: &File,
    start: u64,
    end: u64,
    previous: &[u8; 32],
    sink: &mut Sink<'_>,
    buf: &mut [u8],
    mut evict: Option<(u64, &mut u64)>,
) -> Result<[u8; 32], String> {
    let mut hasher = Sha256Running::new();
    hasher.update(previous);
    let mut at = start;
    while at < end {
        let want = ((end - at) as usize).min(buf.len());
        let n = ledger
            .read_at(&mut buf[..want], at)
            .map_err(|e| format!("causal verification read: {e}"))?;
        if n == 0 {
            return Err("ledger shortened during causal verification".into());
        }
        let chunk = &buf[..n];
        hasher.update(chunk);
        sink.feed(at, chunk);
        at += n as u64;
        if let Some((file_size, advised_to)) = evict.as_mut() {
            if *file_size >= COLD_FADVISE_BYTES && at.saturating_sub(**advised_to) >= ADVISE_STRIDE {
                fadvise_dontneed_range(ledger, **advised_to, at - **advised_to);
                **advised_to = at;
            }
        }
    }
    Ok(hasher.finalize_bytes())
}

/// The chain at `chain_path`, opened without following a link, or None when there is none.
fn open_chain(chain_path: &Path) -> Result<Option<(File, std::fs::Metadata)>, String> {
    let file = match open_no_follow(chain_path, OpenOptions::new().read(true), true) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err("append chain is not a private readable regular file".into());
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("append chain stat: {e}"))?;
    if !private_chain(&meta) {
        return Err("append chain is not a private readable regular file".into());
    }
    Ok(Some((file, meta)))
}

pub fn verify(ledger: &File, ledger_path: &Path, chain_path: &Path) -> Result<Seal, String> {
    verify_inner(ledger, ledger_path, chain_path, Sink::None, None)
}

/// `verify` that also hands back every ledger byte it hashed, in order: the file is covered end to end exactly once (the chain's records are checked contiguous from 0 and the unsealed suffix is hashed too), and the closing compares prove nothing moved while they were read, so the collected bytes ARE the verified file.
pub(crate) fn verify_collect_bounded(
    ledger: &File,
    ledger_path: &Path,
    chain_path: &Path,
    max_bytes: Option<usize>,
) -> Result<(Seal, Vec<u8>), String> {
    let mut bytes = Vec::new();
    let seal = verify_inner(ledger, ledger_path, chain_path, Sink::All(&mut bytes), max_bytes)?;
    Ok((seal, bytes))
}

/// Cold verification streaming verified bytes through a [`PrefixTap`]: bytes `< tap.offset` feed the prefix
/// SHA-256 directly (never buffered on the heap) and only bytes `>= tap.offset` append into `tap.tail`.
pub(crate) fn verify_tap_bounded(
    ledger: &File,
    ledger_path: &Path,
    chain_path: &Path,
    tap: &mut PrefixTap,
    max_bytes: Option<usize>,
) -> Result<Seal, String> {
    verify_inner(ledger, ledger_path, chain_path, Sink::Tap(tap), max_bytes)
}

pub(crate) fn check_size(size: u64, max_bytes: Option<usize>) -> Result<(), String> {
    if let Some(max_bytes) = max_bytes.filter(|limit| size > *limit as u64) {
        return Err(format!("ledger exceeds {max_bytes} byte limit"));
    }
    Ok(())
}

fn verify_inner(
    ledger: &File,
    ledger_path: &Path,
    chain_path: &Path,
    mut sink: Sink<'_>,
    max_bytes: Option<usize>,
) -> Result<Seal, String> {
    let meta = ledger.metadata().map_err(|e| format!("ledger stat: {e}"))?;
    if !owned_regular(&meta) {
        return Err("ledger is not an owned private regular file".into());
    }
    let ledger_stamp = identity(&meta);
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    check_size(size, max_bytes)?;
    // Size the sink once upfront (never grown by doubling): whole-file for `All`, tail-only for `Tap`.
    match &mut sink {
        Sink::None | Sink::Remount { .. } => {}
        Sink::All(bytes) => bytes.reserve_exact(size as usize),
        Sink::Tap(tap) => tap.prepare(dev, ino, size),
    }
    let opened = open_chain(chain_path)?;
    let (chain, chain_stamp) = match &opened {
        Some((file, meta)) => {
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            let mut file = file;
            file.read_to_end(&mut bytes)
                .map_err(|e| format!("append chain read: {e}"))?;
            (bytes, Some(identity(meta)))
        }
        None => (Vec::new(), None),
    };
    // A remount moves whole records of one identity, never a legacy root. A custody cursor (`digest`) knows a complete chain
    // too; without one an unsealed suffix or a torn last record is left to the ordinary open. The current number is possible only if the chain rename already completed before a crash.
    let remount = matches!(sink, Sink::Remount { .. });
    let recorded = if let Sink::Remount { previous, digest, .. } = &sink {
        let records = chain.strip_prefix(MAGIC).ok_or("no retained append chain")?;
        if records.len() < RECORD || digest.is_some() && !records.len().is_multiple_of(RECORD) {
            return Err(format!("incomplete retained append chain (record {} is torn)", records.len() / RECORD + 1));
        }
        if records.starts_with(&place(*previous)) { *previous } else { (dev, ino) }
    } else { (dev, ino) };
    let mut buf = vec![0u8; READ_CHUNK];
    let mut advised_to = 0u64;
    let (chain_size, mark, pending) = if chain.starts_with(MAGIC) && chain.len() >= MAGIC.len() + RECORD {
        let records = &chain[MAGIC.len()..];
        let count = records.len() / RECORD;
        let (mut end, mut mark) = (0u64, seed());
        for (i, raw) in records.as_chunks::<RECORD>().0.iter().enumerate() {
            let word =
                |k: usize| u64::from_le_bytes(raw[k * 8..k * 8 + 8].try_into().expect("8 bytes"));
            let (start, stop) = (word(2), word(3));
            let bad = |why: &str| if remount { format!("{why} (record {} of {count}, bytes {start} to {stop} of {size})", i + 1) } else { why.into() };
            if (word(0), word(1)) != recorded || stop > size {
                return Err(bad("causal chain ledger identity changed or truncated"));
            }
            if start != end || stop < start || (i > 0 && stop == start) || raw[32..64] != mark {
                return Err(bad("causal chain is discontinuous"));
            }
            let seal = segment(ledger, start, stop, &mark, &mut sink, &mut buf, Some((size, &mut advised_to)))?;
            if raw[64..96] != seal {
                return Err(bad("causal chain content mismatch"));
            }
            (end, mark) = (stop, seal);
        }
        let mut pending = Vec::new();
        if end < size {
            let seal = segment(ledger, end, size, &mark, &mut sink, &mut buf, Some((size, &mut advised_to)))?;
            pending.extend_from_slice(&pack(dev, ino, end, size, &mark, &seal));
            mark = seal;
        }
        ((MAGIC.len() + count * RECORD) as u64, mark, pending)
    } else {
        let partial_root = MAGIC.starts_with(&chain[..chain.len().min(MAGIC.len())]);
        if !partial_root
            && (chain.starts_with(b"FLCHAIN") || !(chain.len() as u64).is_multiple_of(LEGACY_RECORD))
        {
            return Err("unknown or torn legacy append chain".into());
        }
        let mark = segment(ledger, 0, size, &seed(), &mut sink, &mut buf, Some((size, &mut advised_to)))?;
        let mut pending = MAGIC.to_vec();
        pending.extend_from_slice(&pack(dev, ino, 0, size, &seed(), &mark));
        (0, mark, pending)
    };
    if size >= COLD_FADVISE_BYTES && size > advised_to {
        fadvise_dontneed_range(ledger, advised_to, size - advised_to);
    }
    if identity(&ledger.metadata().map_err(|e| format!("ledger stat: {e}"))?) != ledger_stamp
        || fs::symlink_metadata(ledger_path)
            .map(|m| identity(&m))
            .map_err(|e| format!("ledger stat: {e}"))?
            != ledger_stamp
    {
        return Err("ledger changed during causal verification".into());
    }
    if let (Some((file, _)), Some(was)) = (&opened, chain_stamp) {
        if !chain_unchanged(file, chain_path, was)? {
            return Err("causal chain changed during verification".into());
        }
    }
    if let Sink::Remount { records, digest, .. } = sink {
        if digest.is_some() && !pending.is_empty() { return Err("unsealed suffix at remount: the last row has no seal".into()); }
        if recorded != (dev, ino) {
            *records = chain;
            records.truncate(chain_size as usize);
            for row in records[MAGIC.len()..].as_chunks_mut::<RECORD>().0 {
                row[..16].copy_from_slice(&place((dev, ino)));
            }
        }
    } else if chain_size > 0 {
        note(ledger_path, ledger);
    }
    Ok(Seal {
        dev,
        ino,
        end: size,
        mark,
        chain_size,
        ledger_stamp,
        chain_stamp,
        pending,
    })
}

/// Opaque nonzero volume witness, sampled on the ledger descriptor, never on a second path lookup.
/// A device-derived id that changes at remount cannot establish continuity.
pub fn volume_id(file: &File) -> Option<u64> {
    #[cfg(target_os = "linux")]
    #[allow(unsafe_code)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: fstatfs fills the supplied statfs on success. Linux fsid_t is two contiguous
        // 32-bit integers; libc keeps the words private. Read only those eight bytes, not padding.
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        let id = unsafe {
            if libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) != 0 { return None; }
            std::mem::transmute::<libc::fsid_t, u64>(stat.assume_init().f_fsid)
        };
        (id != 0).then_some(id)
    }
    #[cfg(not(target_os = "linux"))]
    { let _ = file; None }
}

/// The witness's checks, all recorded before the device number changed.
pub struct Remount<'a> {
    pub device: u64,
    pub inode: u64,
    pub volume: u64,
    /// A committed fence's own: the ledger's size, its digest and the chain's head.
    pub cursor: Option<(u64, &'a str, &'a str)>,
}

/// Only for a cold, exclusively locked ledger. Recheck the caller's fence immediately before
/// publishing; never change the file, boundaries, links or seals. Retrying after the first rename
/// proves the complete chain again, without rewriting it. The caller publishes its fence last.
pub fn renumber(path: &Path, file: &File, lock: &LockGuard, was: Remount<'_>, check: impl FnMut() -> io::Result<()>) -> Result<(), String> {
    renumber_bounded(path, file, lock, was, None, check)
}

fn renumber_bounded(
    path: &Path, file: &File, lock: &LockGuard, was: Remount<'_>, max_bytes: Option<usize>, mut check: impl FnMut() -> io::Result<()>,
) -> Result<(), String> {
    let chain = chain_path(path);
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if was.device == meta.dev() || was.inode != meta.ino() || was.cursor.is_some_and(|(size, ..)| size != meta.len()) || volume_id(file) != Some(was.volume) {
        return Err("no proof of volume continuity".into());
    }
    let mut digest = Sha256Running::new();
    let mut records = Vec::new();
    let sink = Sink::Remount { previous: (was.device, was.inode), digest: was.cursor.is_some().then_some(&mut digest), records: &mut records };
    let seal = verify_inner(file, path, &chain, sink, max_bytes)?;
    let agrees = |(_, bytes, head)| digest.hexdigest() == bytes && crate::crypto::hex_encode(&seal.mark) == head;
    if !seal.holds(&meta) || !was.cursor.is_none_or(agrees) {
        return Err("retained ledger or chain head changed".into());
    }
    publish(path, lock, &seal, &records, &mut check)
}

/// Put a proved chain's `records` in its place, where nothing has moved since the proof.
fn publish(path: &Path, lock: &LockGuard, seal: &Seal, records: &[u8], check: &mut dyn FnMut() -> io::Result<()>) -> Result<(), String> {
    let chain = chain_path(path);
    let mut validate = || {
        if !lock.names(&sidecar(path, ".lock"))? || !unmoved(seal, &fs::symlink_metadata(path)?, &chain).map_err(io::Error::other)? {
            return Err(io::Error::other("ledger, lock or chain changed at remount"));
        }
        check()
    };
    if records.is_empty() { return validate().map_err(|e| e.to_string()); }
    super::replace_atomic_checked(&chain, records, super::ReplaceOptions { mode: 0o600 }, validate).map_err(|e| e.to_string())
}

/// A ledger that was carried to another place, every record of it proved and its writer lock held: what the named act of
/// moving a folder in (fleetd-tasks `movein`) settles once each of the folder's ledgers is proved. No open asks for this.
pub struct Carried {
    path: PathBuf,
    lock: LockGuard,
    seal: Seal,
    records: Vec<u8>,
    /// The device and inode its records name, and those it has here.
    pub was: (u64, u64),
    pub meta: Metadata,
    pub volume: Option<u64>,
    pub digest: String,
    pub head: String,
    pub count: u64,
}

/// Prove the ledger at `path` whole: each record's content and order, one identity in all of them, and no byte that no
/// record seals. It writes nothing beside the lock.
pub fn carried(path: &Path, deadline: Instant, poll: Duration) -> Result<Carried, String> {
    let lock = hold(path, deadline, poll).map_err(|e| lock_error(path, &e, "another writer holds its lock"))?;
    let file = open_no_follow(path, OpenOptions::new().read(true), true).map_err(|e| format!("ledger open: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("ledger stat: {e}"))?;
    let chain = chain_path(path);
    let mut first = [0u8; MAGIC.len() + 16];
    let (records, _) = open_chain(&chain)?.ok_or("its append chain is missing")?;
    records.read_exact_at(&mut first, 0).map_err(|_| "incomplete retained append chain (record 1 is torn)")?;
    let word = |at: usize| u64::from_le_bytes(first[at..at + 8].try_into().expect("8 bytes"));
    let was = (word(MAGIC.len()), word(MAGIC.len() + 8));
    let (mut digest, mut records) = (Sha256Running::new(), Vec::new());
    let sink = Sink::Remount { previous: was, digest: Some(&mut digest), records: &mut records };
    let seal = verify_inner(&file, path, &chain, sink, None)?;
    if !seal.holds(&meta) { return Err("ledger changed during causal verification".into()); }
    let (head, count) = (crate::crypto::hex_encode(&seal.mark), (seal.chain_size - MAGIC.len() as u64) / RECORD as u64);
    Ok(Carried { path: path.to_owned(), lock, seal, records, was, meta, volume: volume_id(&file), digest: digest.hexdigest(), head, count })
}

impl Carried {
    /// Whether its records name another file than the one that stands here.
    pub fn elsewhere(&self) -> bool { !self.records.is_empty() }

    /// The chain of a copy whose words were blanked: the proved records with their bounds and the file they name, each sealed
    /// anew over `bytes`, which are as long as the proved ones. Also its last seal.
    pub fn resealed(&self, bytes: &[u8]) -> Result<(Vec<u8>, String), String> {
        let records = self.records.strip_prefix(MAGIC).ok_or("it stands where it was written; only a copy is blanked")?;
        if bytes.len() as u64 != self.meta.len() { return Err("the blanked copy has another length".into()); }
        let (mut chain, mut mark) = (MAGIC.to_vec(), seed());
        for raw in records.as_chunks::<RECORD>().0 {
            let word = |k: usize| u64::from_le_bytes(raw[k * 8..k * 8 + 8].try_into().expect("8 bytes"));
            let seal = sha256(&[&mark, &bytes[word(2) as usize..word(3) as usize]]);
            chain.extend_from_slice(&pack(self.was.0, self.was.1, word(2), word(3), &mark, &seal));
            mark = seal;
        }
        Ok((chain, crate::crypto::hex_encode(&mark)))
    }

    /// Bind the proved records to the file that stands here, atomically.
    pub fn settle(&self, mut check: impl FnMut() -> io::Result<()>) -> Result<(), String> {
        publish(&self.path, &self.lock, &self.seal, &self.records, &mut check)
    }
}

/// Whether nothing moved since `seal`: the ledger is the file it witnessed, and its chain the one it read, or none still.
pub fn unmoved(seal: &Seal, ledger: &Metadata, chain_path: &Path) -> Result<bool, String> {
    Ok(open_chain(chain_path)?.map(|(_, meta)| identity(&meta)) == seal.chain_stamp && seal.holds(ledger))
}

pub fn extend(seal: &mut Seal, ledger: &File, chain_path: &Path, size: u64) -> Result<bool, String> {
    let ledger_meta = ledger.metadata().map_err(|e| format!("ledger stat: {e}"))?;
    let ledger_stamp = identity(&ledger_meta);
    if !owned_regular(&ledger_meta)
        || ledger_stamp.key != (seal.dev, seal.ino)
        || ledger_stamp.len != size
        || !seal.pending.is_empty()
    {
        return Ok(false);
    }
    let Some((chain, meta)) = open_chain(chain_path)? else {
        return Ok(false);
    };
    let chain_stamp = identity(&meta);
    if seal.chain_stamp.is_none_or(|stamp| stamp.key != chain_stamp.key)
        || meta.len() < seal.chain_size
        || !(meta.len() - seal.chain_size).is_multiple_of(RECORD as u64)
    {
        return Ok(false);
    }
    if size <= seal.end {
        return Ok(seal.holds(&ledger_meta) && seal.chain_stamp == Some(chain_stamp));
    }
    let (mut end, mut mark, mut at) = (seal.end, seal.mark, seal.chain_size);
    let mut raw = [0u8; RECORD];
    let mut buf = vec![0u8; READ_CHUNK];
    while at < meta.len() {
        chain.read_exact_at(&mut raw, at).map_err(|e| format!("append chain read: {e}"))?;
        let word = |k: usize| u64::from_le_bytes(raw[k * 8..k * 8 + 8].try_into().expect("8 bytes"));
        let (start, stop) = (word(2), word(3));
        if (word(0), word(1)) != (seal.dev, seal.ino) || start != end || stop <= start || stop > size || raw[32..64] != mark {
            return Ok(false);
        }
        let next = segment(ledger, start, stop, &mark, &mut Sink::None, &mut buf, None)?;
        if raw[64..96] != next {
            return Ok(false);
        }
        (end, mark) = (stop, next);
        at += RECORD as u64;
    }
    if end != size
        || identity(&ledger.metadata().map_err(|e| format!("ledger stat: {e}"))?) != ledger_stamp
        || !chain_unchanged(&chain, chain_path, chain_stamp)?
    {
        return Ok(false);
    }
    (seal.end, seal.mark, seal.chain_size) = (end, mark, at);
    (seal.ledger_stamp, seal.chain_stamp) = (ledger_stamp, Some(chain_stamp));
    Ok(true)
}

fn chain_unchanged(file: &File, path: &Path, was: Identity) -> Result<bool, String> {
    let now = file.metadata().map_err(|e| format!("append chain stat: {e}"))?;
    Ok(identity(&now) == was && fs::symlink_metadata(path).is_ok_and(|m| identity(&m) == was))
}

/// Seal `ledger[seal.end..new_end]`, whose bytes are `segment`, after any record the seal owes. The caller holds the
/// ledger's writer lock and has just appended those bytes.
pub fn append(
    chain_path: &Path,
    seal: &mut Seal,
    new_end: u64,
    bytes: &[u8],
) -> Result<(), String> {
    let next = sha256(&[&seal.mark, bytes]);
    let mut out = Vec::with_capacity(seal.pending.len() + RECORD);
    out.extend_from_slice(&seal.pending);
    out.extend_from_slice(&pack(
        seal.dev, seal.ino, seal.end, new_end, &seal.mark, &next,
    ));
    let file = match open_no_follow(
        chain_path,
        OpenOptions::new()
            .write(true)
            .create_new(seal.chain_stamp.is_none())
            .truncate(false)
            .mode(0o600),
        true,
    ) {
        Ok(file) => file,
        Err(e) => return Err(format!("append chain open: {e}")),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("append chain stat: {e}"))?;
    if !private_chain(&meta) {
        return Err("append chain is not a private regular file".into());
    }
    if seal.chain_stamp.is_some_and(|was| was != identity(&meta)) {
        return Err("append chain replaced during append".into());
    }
    let written = (|| {
        file.set_len(seal.chain_size)?;
        file.write_all_at(&out, seal.chain_size)?;
        file.sync_data()
    })();
    written.map_err(|e| format!("append chain write: {e}"))?;
    seal.pending.clear();
    seal.chain_stamp = Some(identity(&file.metadata().map_err(|e| format!("append chain stat: {e}"))?));
    seal.chain_size += out.len() as u64;
    seal.end = new_end;
    seal.mark = next;
    Ok(())
}

#[derive(Debug)]
pub enum AppendFault {
    NotPrivate,
    Open(io::Error),
    Read(String),
    Torn,
    Write(io::Error),
}

impl fmt::Display for AppendFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPrivate => f.write_str("ledger is not an owned private regular file"),
            Self::Open(e) => write!(f, "ledger open: {e}"),
            Self::Read(e) => f.write_str(e),
            Self::Torn => f.write_str("the log's last line is torn; refusing to append past it"),
            Self::Write(e) => write!(f, "ledger write: {e}"),
        }
    }
}

/// Append complete, newline-terminated bytes under the caller's held [`lock`], then sync the log and its FLCHAIN2 seal.
/// The caller owns row encoding and caps. Retain `seal` per active ledger to avoid verifying the old prefix again.
/// A failure to seal *after* the log sync drops the cache, not the durable append; retrying would duplicate the row.
pub fn append_bytes(path: &Path, seal: &mut Option<Seal>, bytes: &[u8]) -> Result<(), AppendFault> {
    match append_held(path, seal, bytes, |write| { write(); Ok::<(), std::convert::Infallible>(()) }, File::sync_data) {
        Ok(done) => done,
        Err(never) => match never {},
    }
}

/// [`append_bytes`] with the one write run inside `hold`, which takes what must not move until the bytes are in (an
/// identity store's mutex) and calls the write it is given, or refuses and calls nothing. Everything that can wait on the
/// disk stays outside it: the checks and the seal's read come before, the sync and the seal after. The caller's [`lock`] is
/// held throughout, so a write that did not sync is still cut back. `Err` is `hold`'s refusal, with nothing appended.
pub fn append_bytes_under<E>(
    path: &Path, seal: &mut Option<Seal>, bytes: &[u8], hold: impl FnOnce(&mut dyn FnMut()) -> Result<(), E>,
) -> Result<Result<(), AppendFault>, E> {
    append_held(path, seal, bytes, hold, File::sync_data)
}

fn append_held<E>(
    path: &Path, seal: &mut Option<Seal>, bytes: &[u8], hold: impl FnOnce(&mut dyn FnMut()) -> Result<(), E>,
    sync: impl FnOnce(&File) -> io::Result<()>,
) -> Result<Result<(), AppendFault>, E> {
    let (mut file, start, mut state) = match ready(path, seal, bytes) {
        Ok(ready) => ready,
        Err(fault) => return Ok(Err(fault)),
    };
    let mut wrote = None;
    let held = hold(&mut || wrote = Some(file.write_all(bytes)));
    if let Err(refused) = held {
        if wrote.is_some() {
            let _ = file.set_len(start);
        } else {
            *seal = Some(state);
        }
        return Err(refused);
    }
    let wrote = wrote.unwrap_or_else(|| Err(io::Error::other("the write was never run")));
    if let Err(e) = wrote.and_then(|()| sync(&file)) {
        let _ = file.set_len(start);
        return Ok(Err(AppendFault::Write(e)));
    }
    let first = state.chain_size == 0;
    if let Ok(after) = file.metadata() {
        if after.len() == start + bytes.len() as u64
            && append(&chain_path(path), &mut state, after.len(), bytes).is_ok()
        {
            state.ledger_stamp = identity(&after);
            *seal = Some(state);
            if first { note(path, &file); }
        }
    }
    Ok(Ok(()))
}

/// The ledger open for one append: its file, its length and its verified seal.
fn ready(path: &Path, seal: &mut Option<Seal>, bytes: &[u8]) -> Result<(File, u64, Seal), AppendFault> {
    if bytes.last() != Some(&b'\n') {
        return Err(AppendFault::Torn);
    }
    match fs::symlink_metadata(path) {
        Ok(m) if !owned_regular(&m) => return Err(AppendFault::NotPrivate),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(AppendFault::Open(e)),
        _ => {}
    }
    let file = open_no_follow(
        path,
        OpenOptions::new().append(true).read(true).create(true).mode(0o600),
        true,
    )
    .map_err(AppendFault::Open)?;
    let meta = file.metadata().map_err(|e| AppendFault::Read(format!("ledger stat: {e}")))?;
    if !owned_regular(&meta) {
        return Err(AppendFault::NotPrivate);
    }
    let start = meta.len();
    if start > 0 {
        let mut last = [0u8; 1];
        file.read_exact_at(&mut last, start - 1)
            .map_err(|e| AppendFault::Read(format!("ledger read: {e}")))?;
        if last[0] != b'\n' {
            return Err(AppendFault::Torn);
        }
    }
    let chain_path = chain_path(path);
    let mut state = seal.take();
    let current = match state.as_mut() {
        Some(state) => extend(state, &file, &chain_path, start).map_err(AppendFault::Read)?,
        None => false,
    };
    let state = if current {
        state.expect("extended the retained seal")
    } else {
        verify(&file, path, &chain_path).map_err(AppendFault::Read)?
    };
    if state.ledger_stamp != identity(&meta) {
        return Err(AppendFault::Read("ledger changed before append".into()));
    }
    #[cfg(test)]
    {
        let hook = BETWEEN_CHECKS.with(|cell| cell.take());
        if let Some(hook) = hook {
            hook(path);
        }
    }
    match file.metadata() {
        Ok(after_checks)
            if unchanged_since(&meta, &after_checks)
                && fs::symlink_metadata(path).is_ok_and(|m| unchanged_since(&meta, &m)) => {}
        _ => return Err(AppendFault::Read("ledger changed during the seal check".into())),
    }
    Ok((file, start, state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// THE CALL SITE, proven: a ledger truncated between the entry stat and the restat is REFUSED.
    #[test]
    fn a_ledger_truncated_during_the_seal_work_is_refused() {
        let dir = std::env::temp_dir().join(format!("chain-restat-call-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ledger = dir.join("ledger.jsonl");
        std::fs::write(&ledger, b"one\n").expect("seed");
        /// What another writer does inside the window: shrink the ledger under the appender.
        fn shrink(path: &Path) {
            let _ = std::fs::write(path, b"");
        }
        let _seam = with_seam(shrink);
        let mut seal: Option<Seal> = None;
        let got = append_bytes(&ledger, &mut seal, b"two\n");
        let why = got.expect_err("a ledger changed inside the window is not sealed against");
        assert!(
            matches!(why, AppendFault::Read(ref m) if m.contains("changed")),
            "the refusal names the change: {why:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// THE PATHNAME HALF (Codex's read of my first cure): a DIFFERENT file renamed onto the ledger path is refused.
    ///
    /// The open descriptor still describes the old inode, so a descriptor-only restat cannot see this. `chain_unchanged`
    /// already checks both halves for the chain's own file; the ledger path now does the same.
    #[test]
    fn a_different_file_renamed_onto_the_ledger_path_is_refused() {
        let dir = std::env::temp_dir().join(format!("chain-restat-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ledger = dir.join("ledger.jsonl");
        let other = dir.join("other.jsonl");
        std::fs::write(&ledger, b"one\n").expect("seed");
        std::fs::write(&other, b"one\n").expect("seed other so the SIZE matches");
        /// What another writer does inside the window: swap the path to a different inode of the same size.
        fn swap(path: &Path) {
            let dir = path.parent().expect("parent");
            let other = dir.join("other.jsonl");
            let _ = std::fs::rename(&other, path);
        }
        let _seam = with_seam(swap);
        let mut seal: Option<Seal> = None;
        let got = append_bytes(&ledger, &mut seal, b"two\n");
        let why = got.expect_err("a different file at the path is not the ledger we statted");
        assert!(
            matches!(why, AppendFault::Read(ref m) if m.contains("changed")),
            "the refusal names the change: {why:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only the write runs inside the hold: the disk is asked to sync after it, and a sync that fails cuts the row back. A
    /// hold that refuses appends nothing, and the next append goes on from the same seal.
    #[test]
    fn the_hold_covers_the_write_alone() {
        use std::cell::Cell;
        let dir = std::env::temp_dir().join(format!("chain-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let ledger = dir.join("ledger.jsonl");
        std::fs::write(&ledger, b"one\n").expect("seed");
        let read = || std::fs::read_to_string(&ledger).expect("ledger");
        let (inside, synced) = (Cell::new(false), Cell::new(0));
        let mut seal: Option<Seal> = None;
        let hold = |write: &mut dyn FnMut()| {
            inside.set(true);
            write();
            assert_eq!((read().as_str(), synced.get()), ("one\ntwo\n", 0), "written, and the disk not yet asked");
            inside.set(false);
            Ok::<(), &str>(())
        };
        let sync = |_: &File| {
            assert!(!inside.get(), "a sync may wait for as long as the disk does");
            synced.set(synced.get() + 1);
            Ok(())
        };
        append_held(&ledger, &mut seal, b"two\n", hold, sync).expect("admitted").expect("appended");
        assert_eq!(synced.get(), 1);
        assert_eq!(append_bytes_under(&ledger, &mut seal, b"three\n", |_| Err("refused")).expect_err("refused"), "refused");
        assert!(seal.is_some(), "a refusal costs no reread");
        let failed = append_held(&ledger, &mut seal, b"three\n", |write| { write(); Ok::<(), &str>(()) }, |_| Err(io::Error::other("no disk")));
        assert!(matches!(failed, Ok(Err(AppendFault::Write(_)))), "{failed:?}");
        assert_eq!(read(), "one\ntwo\n", "neither left a row");
        append_bytes(&ledger, &mut seal, b"three\n").expect("the ledger still takes rows");
        assert_eq!(read(), "one\ntwo\nthree\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_seam_is_per_test_not_process_global() {
        let dir = std::env::temp_dir().join(format!("chain-seam-per-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let held = dir.join("held.jsonl");
        std::fs::write(&held, b"one\n").expect("seed");
        /// The seam test's hook: shrink the ledger it belongs to.
        fn shrink(path: &Path) {
            let _ = std::fs::write(path, b"");
        }
        let _seam = with_seam(shrink);
        // A bystander on another thread appends to its OWN ledger while the seam test holds its hook.
        let bystander_ledger = dir.join("bystander.jsonl");
        let bystander_path = bystander_ledger.clone();
        let bystander = std::thread::spawn(move || {
            let mut seal: Option<Seal> = None;
            append_bytes(&bystander_path, &mut seal, b"two\n")
        });
        let got = bystander.join().expect("bystander thread");
        drop(_seam);
        assert!(
            got.is_ok(),
            "a bystander's append ran the seam test's hook and failed: {got:?}"
        );
        let after = std::fs::read(&bystander_ledger).expect("read bystander ledger");
        assert_eq!(
            after, b"two\n",
            "the bystander's append was corrupted by the seam test's hook: {after:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_restat_operands_differ_for_a_different_file_and_for_a_changed_size() {
        let dir = std::env::temp_dir().join(format!("chain-restat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::write(&a, b"one\n").expect("a");
        std::fs::write(&b, b"two\n").expect("b");
        let ma = std::fs::metadata(&a).expect("stat a");
        let mb = std::fs::metadata(&b).expect("stat b");
        assert!(unchanged_since(&ma, &std::fs::metadata(&a).expect("restat a")), "same file, same size: unchanged");
        assert!(!unchanged_since(&ma, &mb), "two different files are not the same ledger");
        std::fs::write(&a, b"one\ntwo\n").expect("grow a");
        assert!(!unchanged_since(&ma, &std::fs::metadata(&a).expect("restat a")), "a grown ledger is not unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "g5chain-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A ledger of `bytes` and its verified seal; `append` seals `tail` after them.
    fn sealed_ledger(dir: &Path) -> (PathBuf, PathBuf, Seal) {
        let ledger_path = dir.join("ledger.jsonl");
        let chain_path = dir.join("ledger.jsonl.chain");
        std::fs::write(&ledger_path, b"{\"a\":1}\n{\"b\":2}\n").unwrap();
        let file = File::open(&ledger_path).unwrap();
        let mut seal = verify(&file, &ledger_path, &chain_path).unwrap();
        let end = seal.end + 3;
        append(&chain_path, &mut seal, end, b"{}\n").unwrap();
        std::fs::write(&ledger_path, b"{\"a\":1}\n{\"b\":2}\n{}\n").unwrap();
        drop(file);
        let file = File::open(&ledger_path).unwrap();
        let seal = verify(&file, &ledger_path, &chain_path).unwrap();
        (ledger_path, chain_path, seal)
    }

    #[test]
    fn a_private_chain_verifies_and_appends() {
        let dir = scratch();
        let (ledger_path, chain_path, mut seal) = sealed_ledger(&dir);
        let bytes = b"{\"c\":3}\n";
        let end = seal.end + bytes.len() as u64;
        append(&chain_path, &mut seal, end, bytes).unwrap();
        // The ledger takes the same bytes the seal covers, then cold verification passes again.
        use std::io::Write;
        OpenOptions::new()
            .append(true)
            .open(&ledger_path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        let file = File::open(&ledger_path).unwrap();
        verify(&file, &ledger_path, &chain_path).unwrap();
    }

    #[test]
    fn a_chain_with_group_or_other_bits_refuses() {
        let dir = scratch();
        let (ledger_path, chain_path, _) = sealed_ledger(&dir);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&chain_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let file = File::open(&ledger_path).unwrap();
        assert_eq!(
            verify(&file, &ledger_path, &chain_path).unwrap_err(),
            "append chain is not a private readable regular file"
        );
    }

    #[test]
    fn a_chain_with_a_second_name_refuses() {
        let dir = scratch();
        let (ledger_path, chain_path, _) = sealed_ledger(&dir);
        std::fs::hard_link(&chain_path, dir.join("alias")).unwrap();
        let file = File::open(&ledger_path).unwrap();
        assert_eq!(
            verify(&file, &ledger_path, &chain_path).unwrap_err(),
            "append chain is not a private readable regular file"
        );
    }

    #[test]
    fn a_replaced_chain_refuses_the_append() {
        let dir = scratch();
        let (_, chain_path, mut seal) = sealed_ledger(&dir);
        // Another file takes the chain's name: same privacy, different inode.
        std::fs::remove_file(&chain_path).unwrap();
        std::fs::write(&chain_path, b"").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&chain_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let end = seal.end + 3;
        assert_eq!(
            append(&chain_path, &mut seal, end, b"{}\n").unwrap_err(),
            "append chain replaced during append"
        );
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let suffix = hex_encode(&random_bytes::<16>().unwrap());
            let dir = std::env::temp_dir().join(format!("fleet-infra-w3-chain-{suffix}"));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn failed_append_preserves_pending_root_for_retry() {
        let scratch = Scratch::new();
        let ledger = scratch.0.join("ledger.jsonl");
        let chain = scratch.0.join("ledger.jsonl.chain");
        fs::write(&ledger, b"one\n").unwrap();
        let file = File::open(&ledger).unwrap();
        let mut seal = verify(&file, &ledger, &chain).unwrap();
        assert!(!seal.pending.is_empty());

        // Block initial create_new with a foreign-mode file at chain_path.
        fs::write(&chain, b"blocker").unwrap();
        fs::set_permissions(&chain, fs::Permissions::from_mode(0o644)).unwrap();
        let next_end = seal.end + 4;
        assert!(append(&chain, &mut seal, next_end, b"two\n").is_err());
        assert!(
            !seal.pending.is_empty(),
            "failed append must not discard seal.pending"
        );

        // Once the blocker is cleared, retrying append must write a valid FLCHAIN2 chain.
        fs::remove_file(&chain).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&ledger)
            .unwrap()
            .write_all(b"two\n")
            .unwrap();
        append(&chain, &mut seal, next_end, b"two\n").unwrap();
        drop(file);
        let reopened = File::open(&ledger).unwrap();
        verify(&reopened, &ledger, &chain).unwrap();
    }

}
