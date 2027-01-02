//! A fold of a sealed ledger ([`crate::ledger`]), written down beside it, so that a reader that starts goes on from there and
//! reads only what the ledger gained since. The task record keeps its fold here (fleetd-tasks `record`, whose way this was),
//! the routed union its members', and the owner's cards theirs (fleetd-chat `owner_cards`).
//!
//! A kept fold is never the record. It is believed only where all of this holds, else the ledger is read whole: the same
//! program folded it, under the same limits; its place in the ledger proves ([`Stand`]); and its rows are those that were
//! written down with that place ([`Kept::bound`]). The file can be deleted at any time.

use crate::checkpoint::{self, Cursor};
use crate::crypto::{digest_of_each, sha256_hex, Sha256Running};
use crate::fs::{create_private_dirs, LockGuard};
use crate::ledger::{Bounds, Fault, Ledger, Row, Stand, Whole};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The digest of the program text that every kept fold rests on, whatever its rows mean. A fold's own code adds its texts.
pub fn code() -> &'static str {
    static CODE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| digest_of_each([crate::ledger::code(), include_str!("folds.rs")]));
    &CODE
}

/// Where the program that folds by `code` keeps a fold of this stem under the state root `root`. One file for each
/// code: the machine runs programs of several versions at once, and on one shared file each refused the others'
/// fold, read the record whole and wrote over it in turn.
pub fn path(root: &Path, stem: &str, code: &str) -> PathBuf {
    root.join(".state/folds").join(format!("{stem}-{}.ckpt", &code[..12]))
}

/// The name of the folds of one kind of one ledger, whichever program keeps them.
pub fn stem(kind: &str, ledger: &Path) -> String {
    format!("{kind}-{}", &sha256_hex(ledger.to_string_lossy().as_bytes())[..12])
}

/// How long the fold of a program nothing has saved for stays: a version still running saves its own far sooner.
pub const OTHER_FOLD_KEPT: Duration = Duration::from_secs(86_400);

/// Drop only stale versioned folds of this ledger. Never unlink a lock: even a waiter may have its inode open.
pub fn sweep_others(own: &Path, stem: &str) {
    let prefix = format!("{stem}-");
    let Some(entries) = own.parent().and_then(|dir| std::fs::read_dir(dir).ok()) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(code) = path.file_name().and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(&prefix)?.strip_suffix(".ckpt")) else { continue };
        if path == own || code.len() != 12 || !code.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            continue;
        }
        let stale = || std::fs::symlink_metadata(&path).ok().filter(|m| m.is_file())
            .and_then(|m| m.modified().ok()?.elapsed().ok()).is_some_and(|age| age > OTHER_FOLD_KEPT);
        if !stale() { continue; }
        // Nonblocking exclusive on the existing turn only. A save may have replaced the file since the scan.
        let Ok(_turn) = LockGuard::try_existing(&path.with_extension("lock")) else { continue };
        if stale() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The turn to read a ledger whole for `checkpoint`, held across programs, and whether it was waited for (`waits` is told so):
/// no guard where no lock is had within `wait`, and the reader reads anyway. A reader that waited and then finds nothing kept
/// lets the turn go: the one before it could not save (an unread line, a fault), and readers in a queue would each only hold
/// up the next.
pub fn whole_read_turn(checkpoint: &Path, wait: Duration, waits: impl FnOnce()) -> (Option<LockGuard>, bool) {
    if checkpoint.parent().is_none_or(|dir| create_private_dirs(dir).is_err()) { return (None, false); }
    let lock = checkpoint.with_extension("lock");
    match LockGuard::try_exclusive(&lock) {
        Ok(turn) => (Some(turn), false),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            waits();
            let deadline = std::time::Instant::now() + wait;
            (LockGuard::exclusive_until(&lock, deadline, Duration::from_millis(50)).ok(), true)
        }
        Err(_) => (None, false),
    }
}

/// The first line of a kept fold: what it was made under and where it stands in its ledger. The fold follows it.
#[derive(Serialize, Deserialize)]
struct Kept<L> {
    code: String,
    limits: L,
    stand: Stand,
    /// [`bound`] of all of these and the fold: a proven place says nothing about rows that were not written down with it.
    bound: String,
}

/// One digest of a place in a ledger and of the rows folded up to it, taken when both are written down.
fn bound<L: Serialize>(code: &str, limits: &L, stand: &Stand, fold: &[u8]) -> Result<String, String> {
    let text = |bytes: Result<Vec<u8>, crate::json::Error>| bytes.map_err(|e| e.to_string());
    let made = text(crate::json::encode(&(code, limits, stand)))?;
    let words = |bytes| std::str::from_utf8(bytes).map_err(|e| e.to_string());
    Ok(digest_of_each([words(&made)?, words(fold)?]))
}

/// The payload of a kept fold: the place `stand` and what was folded up to it.
pub fn payload<L: Serialize, F: Serialize>(code: &str, limits: L, stand: Stand, fold: &F) -> Result<Vec<u8>, String> {
    let fold = crate::json::encode(fold).map_err(|e| e.to_string())?;
    let bound = bound(code, &limits, &stand, &fold)?;
    let mut bytes = crate::json::encode(&Kept { code: code.into(), limits, stand, bound }).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    bytes.extend_from_slice(&fold);
    Ok(bytes)
}

/// The fold kept at `checkpoint` by the program that folds by `code` under `limits`, with the place it stands at; or why it is
/// not gone on from. The caller proves the place ([`Ledger::open_standing`]) and folds what the ledger gained since.
pub fn load<L: DeserializeOwned + Serialize + PartialEq, F: DeserializeOwned>(checkpoint: &Path, code: &str, limits: &L) -> Result<(Stand, F), String> {
    let kept = checkpoint::load(checkpoint)?;
    let shape = |e: crate::json::Error| format!("another shape: {e}");
    let end = kept.payload.iter().position(|b| *b == b'\n').ok_or("another shape: no fold in it")?;
    let (head, fold) = (&kept.payload[..end], &kept.payload[end + 1..]);
    let head: Kept<L> = crate::json::decode(head).map_err(shape)?;
    if head.code != code { return Err("another program folded it".into()); }
    if head.limits != *limits { return Err("the bounds it was folded under changed".into()); }
    if bound(code, limits, &head.stand, fold)? != head.bound { return Err("its rows are not those that were kept with its place".into()); }
    Ok((head.stand, crate::json::decode(fold).map_err(shape)?))
}

/// A fold with its place, encoded under the lock of its reader and written outside it.
pub struct Keep {
    pub path: PathBuf,
    stem: String,
    writer: &'static str,
    cursor: Cursor,
    pub payload: Vec<u8>,
    /// The end of the bytes it covers, and when the ledger was last read whole.
    pub at: (u64, u64),
}

impl Keep {
    /// `fold` of `ledger` as it stands now, for the file `path` of `stem`. None where no proof covers what was read.
    pub fn of<L: Serialize, F: Serialize>(ledger: &mut Ledger, writer: &'static str, path: PathBuf, stem: String, code: &str, limits: L, fold: &F) -> Option<Keep> {
        let stand = ledger.stand()?;
        let (dev, ino) = ledger.key()?;
        let cursor = Cursor {
            path: ledger.path().to_string_lossy().into_owned(), identity: vec![dev as i64, ino as i64],
            offset: stand.offset(), sha256: Some(ledger.digest_hex()),
        };
        let at = (stand.offset(), stand.whole().at);
        Some(Keep { path, stem, writer, cursor, payload: payload(code, limits, stand, fold).ok()?, at })
    }

    /// An independent save never waits for a reader or sweep. On contention leave the offset due for retry.
    pub fn write(&self) -> Result<usize, String> {
        let turn = LockGuard::try_exclusive(&self.path.with_extension("lock")).map_err(|e| format!("checkpoint turn: {e}"))?;
        self.write_in_turn(&turn)
    }

    pub fn write_in_turn(&self, _turn: &LockGuard) -> Result<usize, String> {
        let written = checkpoint::save(&self.path, self.writer, std::slice::from_ref(&self.cursor), &self.payload)?;
        sweep_others(&self.path, &self.stem);
        Ok(written)
    }
}

/// One ledger to read and fold whole again beside its reader: where it is, and how far and over which bytes that reader stood.
/// The fold is what finds one another program made: no list of the texts a fold rests on is ever whole.
pub struct Proof {
    pub path: PathBuf,
    pub offset: u64,
    pub digest: String,
    pub key: (u64, u64),
}

impl Proof {
    pub fn of(ledger: &Ledger, limit: Duration) -> Option<Proof> {
        let key = ledger.key().filter(|_| ledger.whole().is_some_and(|w| !w.within(limit)))?;
        Some(Proof { path: ledger.path().to_path_buf(), offset: ledger.offset(), digest: ledger.digest_hex(), key })
    }

    /// Both reads, with no lock held: the ledger against its chain, then its rows into `take`. None: it is to be let go, and
    /// why. `Err` is a file that moved meanwhile, for the next round to ask again.
    pub fn again(&self, bounds: Bounds, take: impl FnMut(Option<Row>, u64, usize)) -> Result<Option<(Whole, Sha256Running)>, String> {
        let Some(whole) = Ledger::prove_again(&self.path, bounds, self.offset, &self.digest, self.key).map_err(|f| fault(&self.path, f))? else {
            self.say("does not prove the bytes that were read from it");
            return Ok(None);
        };
        let mut run = Sha256Running::new();
        Ledger::each_row(&self.path, 0, self.offset, &mut run, take).map_err(|f| fault(&self.path, f))?;
        if run.hexdigest() != self.digest { return Err(format!("{} moved while it was folded", self.path.display())); }
        Ok(Some((whole, run)))
    }

    /// Whether `ledger` still reads this file, with the rows it took since in `take` too: then the two folds must be one.
    pub fn caught_up(&self, ledger: &Ledger, run: &mut Sha256Running, take: impl FnMut(Option<Row>, u64, usize)) -> bool {
        ledger.key() == Some(self.key)
            && Ledger::each_row(&self.path, self.offset, ledger.offset(), run, take).is_ok()
            && run.hexdigest() == ledger.digest_hex()
    }

    pub fn say(&self, why: &str) {
        eprintln!("fleetd: {} {why}; it is read whole again", self.path.display());
    }
}

/// What the folds of a ledger that another program's kept fold differs from are told by.
pub const OTHER_FOLD: &str = "folds to other rows than the fold that was kept of it";

/// Why a ledger that a fold rests on does not read, in the words of its readers.
pub fn fault(path: &Path, f: Fault) -> String {
    match f {
        Fault::NotPrivate => format!("ledger is not an owned private regular file: {}", path.display()),
        Fault::Read(why) => format!("ledger unreadable: {}: {why}", path.display()),
        other => format!("ledger unreadable: {}: {other:?}", path.display()),
    }
}
