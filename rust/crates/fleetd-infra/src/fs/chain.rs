//! Gen3's causal append chain (fleetd/ledgerfile.py, FLCHAIN2): beside a ledger, `FLCHAIN2` and then one 96-byte record
//! per append, `<4Q32s32s`: the ledger's device and inode, the segment's start and end, the previous seal, and
//! H(previous seal + segment). The first seal's previous is H("FLCHAIN2"). Ledger bytes and seal advance under the same
//! lock, so a reader can prove every byte of the record was appended, never rewritten.
//!
//! The privacy and identity rules are gen3's `_chain_fd`, `_private` and `_seal`: the ledger must be a regular file
//! this user owns, and the chain a private one (one name, this user, no group or other bits); a chain that fails
//! either reads as "not a private readable regular file", never as absent. The seal remembers the chain's (dev, ino)
//! so an append refuses a chain file that was replaced (`_seal`'s chain_key). Verification ends by re-stating both
//! files, as `_verify_once` does, so a change during the hash is "changed during causal verification".

use super::{fadvise_dontneed_range, open_no_follow, wait_lock, LockGuard, COLD_FADVISE_BYTES};
use crate::{
    crypto::{sha256, Sha256Running},
    peer::effective_uid as euid,
};
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// TEST-ONLY seam: a hook run between the entry stat and the restat, so the TOCTOU window gen3 `f3ce351c88` closes
// can be driven deterministically. Without it, no test can prove the restat is CALLED — only that its comparison
// discriminates — and a cure whose call site no test reaches is the vacuous-test class this fleet keeps finding.
//
// The seam is PER TEST (task/13894): thread-local, so a hook belongs to the thread that set it and no other
// thread's `append_bytes` can take it. The earlier process-global `Mutex` + serialising guard (bae45a84a8) only
// serialised the two seam tests against EACH OTHER; every other `append_bytes` call in the suite still ran
// whatever hook was set, and a second seam test overwrote the first's hook mid-flight. A lock that hides the
// race is not a cure. The hook is handed to `append_bytes` at the call site instead of read from a global.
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

/// What a verification proved: the ledger's identity, the end of its sealed bytes and the last seal, the chain's
/// verified size and file identity, and the record a crash left owed (the unsealed suffix, or the whole first root)
/// to write before the next append's.
#[derive(Clone, Debug)]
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
///
/// gen3 `f3ce351c88` (ledgerfile.py `sealed`): the identity captured on entry is compared against a FRESH stat taken
/// after the chain work, so a writer that swapped or truncated the ledger during that window is caught. Split out so
/// the comparison has a tooth of its own: this function must answer FALSE for two different files and for one file
/// that changed size, and TRUE only for the same file unchanged.
fn unchanged_since(entry: &Metadata, after: &Metadata) -> bool {
    identity(entry) == identity(after)
}

pub fn seed() -> [u8; 32] {
    sha256(&[MAGIC])
}

/// Compare both timestamps at full resolution, including in a same-length rewrite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    key: (u64, u64),
    mode: u32,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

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

/// gen3 `_private` for the chain: a regular file, one name, this user, no group or other permission bits.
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

/// Take Gen3's `<ledger>.lock`, on an owned regular file with one name. Callers make the parent and choose the wait.
pub fn lock(path: &Path, deadline: Instant, poll: Duration) -> io::Result<LockGuard> {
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

/// Streaming prefix verifier + tail collector for checkpointed cold opens (gen3 `ledgerfile.PrefixTap`).
///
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
}

impl Sink<'_> {
    fn feed(&mut self, at: u64, chunk: &[u8]) {
        match self {
            Self::None => {}
            Self::All(bytes) => bytes.extend_from_slice(chunk),
            Self::Tap(tap) => tap.feed(at, chunk),
        }
    }
}

/// H(previous + ledger[start..end]), streamed in [`READ_CHUNK`] pieces through [`Sha256Running`]
/// (zero whole-segment allocation). `sink` consumes the raw bytes in order so a cold open can serve
/// either the whole file (`verify_collect`) or a streaming prefix proof + tail (`verify_tap_bounded`,
/// gen3 2f130bd5725e's PrefixTap shape) without reading the ledger a second time. When `evict` is
/// `Some((file_size, advised_to))` and `file_size >= COLD_FADVISE_BYTES`, verified page-cache pages
/// are evicted every [`ADVISE_STRIDE`].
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

/// The chain at `chain_path`, opened without following a link, or None when there is none. A chain that exists but is
/// a link, another file kind, or not private is gen3's "append chain is not a private readable regular file".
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

/// Cold verification (gen3 `_verify_once`): every sealed segment rehashed. A missing chain, or one torn before its
/// first root, is observed cold and owes its root; a chain naming another file, discontinuous or mismatched refuses.
pub fn verify(ledger: &File, ledger_path: &Path, chain_path: &Path) -> Result<Seal, String> {
    verify_inner(ledger, ledger_path, chain_path, Sink::None, None)
}

/// `verify` that also hands back every ledger byte it hashed, in order: the file is covered end to end exactly once
/// (the chain's records are checked contiguous from 0 and the unsealed suffix is hashed too), and the closing
/// compares prove nothing moved while they were read, so the collected bytes ARE the verified file. A fold that
/// would otherwise read the same bytes a second time takes them from here (gen3 2f130bd5725e).
pub fn verify_collect(
    ledger: &File,
    ledger_path: &Path,
    chain_path: &Path,
) -> Result<(Seal, Vec<u8>), String> {
    verify_collect_bounded(ledger, ledger_path, chain_path, None)
}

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
    // gen3 `_verify_once`: the ledger is an owned regular file with one name.
    if !owned_regular(&meta) {
        return Err("ledger is not an owned private regular file".into());
    }
    let ledger_stamp = identity(&meta);
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    check_size(size, max_bytes)?;
    // Size the sink once upfront (never grown by doubling): whole-file for `All`, tail-only for `Tap`.
    match &mut sink {
        Sink::None => {}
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
            if (word(0), word(1)) != (dev, ino) || stop > size {
                return Err("causal chain ledger identity changed or truncated".into());
            }
            if start != end || stop < start || (i > 0 && stop == start) || raw[32..64] != mark {
                return Err("causal chain is discontinuous".into());
            }
            let seal = segment(ledger, start, stop, &mark, &mut sink, &mut buf, Some((size, &mut advised_to)))?;
            if raw[64..96] != seal {
                return Err("causal chain content mismatch".into());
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
    // gen3 `_verify_once`'s closing compares: nothing moved while the segments hashed.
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

/// gen3 `ledgerfile.sealed`, the hot append-protocol witness for a reader that already proved the ledger cold: the chain
/// records written since `seal` must continue it (this ledger's identity, each segment starting where the last ended,
/// each carrying the previous seal) and each must hash the bytes it names. Ok(true) when they carry the seal to `size`,
/// every byte past the proven prefix sealed by the protocol, so the prefix was appended to and never rewritten; Ok(false)
/// when they do not (no chain, a replaced chain, a record owed at open, an unsealed suffix), and the reader proves the
/// ledger cold again. Each record's segment is hashed: the work is the change, never the prefix.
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
    // gen3 `_seal`: the chain must still be the private file verification saw, never a replaced one.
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
    if let Ok(after) = file.metadata() {
        if after.len() == start + bytes.len() as u64
            && append(&chain_path(path), &mut state, after.len(), bytes).is_ok()
        {
            state.ledger_stamp = identity(&after);
            *seal = Some(state);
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
    // THE RESTAT (gen3 f3ce351c88, ledgerfile.py `sealed`): the identity read on entry is compared against a FRESH
    // stat taken AFTER the chain work above. `extend`/`verify` read the sidecar and can take real time; a writer that
    // swapped or truncated the ledger in that window would otherwise be sealed against, because the only check so
    // far compared the entry stat to the stored stamp. gen3's cure: `seal_identity(os.stat(path, ...)) == current`,
    // i.e. the operand is the identity captured at entry, restatted at the end.
    #[cfg(test)]
    {
        let hook = BETWEEN_CHECKS.with(|cell| cell.take());
        if let Some(hook) = hook {
            hook(path);
        }
    }
    // BOTH HALVES of gen3 f3ce351c88's restat, as `chain_unchanged` does for the chain's own file:
    //  - the OPEN DESCRIPTOR still describes the ledger we statted on entry (a truncate or grow in place), and
    //  - the PATH still names that same file (a different file renamed onto the path — invisible to a descriptor
    //    check, which is the half my first cure missed until Codex read it).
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
    ///
    /// This is the tooth the fix needs and gen3 never wrote. Without the `BETWEEN_CHECKS` seam no test can interleave
    /// the window, and removing the restat call entirely left every other test green — the comparison was tested, the
    /// call that uses it was not.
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

    /// RED tooth for task/13894: the seam must be PER TEST, not process-global. A plain append on another thread
    /// while a seam test holds its hook must NOT run that hook: the hook belongs to the test that set it.
    ///
    /// On the process-global seam this fails: `append_bytes` on any thread takes whatever hook is set, and the
    /// shrink hook fires on a ledger that is not the seam test's (its refusal names the wrong thing, and the
    /// bystander's own append is corrupted by a stranger's hook). The serialising mutex bae45a84a8 added cannot
    /// see this race at all — it only serialises the two seam tests against EACH OTHER, not every other
    /// `append_bytes` call in the suite. A lock that hides the race is not a cure; the seam must be per test.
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

    /// gen3 `f3ce351c88`: the restat compares the ENTRY identity against a FRESH one, so it must answer FALSE when the
    /// thing it is comparing is not the same file, or the same file at a different size. This is the comparison the
    /// cure's correctness rests on; the TOCTOU window it guards is a timing race that no test can drive without a seam
    /// in `append_bytes`, and gen3 shipped this fix with no test at all.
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

    #[test]
    fn verify_streams_large_segment_without_allocating_whole_segment() {
        let scratch = Scratch::new();
        let ledger = scratch.0.join("big.jsonl");
        let chain = scratch.0.join("big.jsonl.chain");
        {
            let mut f = File::create(&ledger).unwrap();
            let block = vec![b'a'; 64 << 10];
            for _ in 0..256 {
                f.write_all(&block).unwrap();
            }
            f.flush().unwrap();
        }
        let file = File::open(&ledger).unwrap();
        let (res, peak) = crate::teeth::peak(|| verify(&file, &ledger, &chain));
        let seal = res.unwrap();
        assert_eq!(seal.end, 16 << 20);
        assert!(
            peak < (1 << 20),
            "chain::verify allocated {peak} B peak for a 16 MiB segment (segment() must stream)"
        );
    }
}
