//! The record's check: a notary log's hash chain, its signed heads and its witness's countersignatures, judged the way the notary core judges them, kept across appends and rotations.
//!
//! A status proves the byte targets captured at open, under one total ledger-read budget. A cached prefix can be
//! reused for an unchanged file, or after hashing that prefix again on the same descriptor as the suffix. A tail
//! match is not proof. An audit starts from byte zero, without the status budget, but never reads beyond its targets.
//! Without a writer-backed generation, either check needs stable file metadata and chain membership through its
//! final check; even growth during the read is ambiguous. No verdict adopts a generation observed after the read.
//! The digest's held window uses its own (non-verdict) `Cursor` below.

use fleetd_infra::crypto::{base64_decode, hex_decode_lower, hex_encode, Sha256Run};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::slhdsa::{self, Param};
use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const HEAD_CTX: &[u8] = b"notary-head-v1";
const WITNESS_CTX: &[u8] = b"notary-witness-v1";
const HEAD_KEYS: [&str; 6] = ["k", "log", "box", "seq", "fp", "t"];
const WITNESS_KEYS: [&str; 9] = ["k", "log", "box", "seq", "fp", "t", "box_sig_fp", "seen", "witness"];

/// The core's `fingerprint`: SHAKE256-32 of the row's canonical JSON.
pub fn fingerprint(row: &PyJson) -> [u8; 32] {
    let mut out = [0u8; 32];
    slhdsa::shake256(&[pyjson::dumps_canon(row).as_bytes()], &mut out);
    out
}

/// A whole number as Python compares one: an int, or a float with no fraction.
pub fn int(v: Option<&PyJson>) -> Option<i64> {
    match v? {
        PyJson::Int(d) => d.parse().ok(),
        PyJson::Float(f) if f.fract() == 0.0 && f.is_finite() => Some(*f as i64),
        _ => None,
    }
}

pub fn num(v: Option<&PyJson>) -> Option<f64> {
    match v? {
        PyJson::Int(d) => d.parse().ok(),
        PyJson::Float(f) => Some(*f),
        _ => None,
    }
}

pub fn text<'a>(row: &'a PyJson, key: &str) -> Option<&'a str> {
    row.get(key).and_then(PyJson::as_str)
}

/// `time.strftime(fmt, time.gmtime(t))` with the date and time joined by `sep`.
pub fn utc(t: f64, sep: char) -> String {
    let at = fleetd_infra::time::UtcTimestamp::from_unix_parts(t.floor() as i64, 0);
    at.map_or_else(String::new, |at| at.format_utc_seconds().replacen('T', sep.encode_utf8(&mut [0; 4]), 1))
}

/// Whether a row's signature over `keys` of it holds under `pk`: a row that lacks one of them, or whose signature is no
/// base64, does not hold.
fn holds(p: &Param, pk: &[u8], row: &PyJson, keys: &[&str], sig: &str, ctx: &[u8]) -> bool {
    let Some(pairs) = keys.iter().map(|k| Some((k.to_string(), row.get(k)?.clone()))).collect::<Option<Vec<_>>>() else {
        return false;
    };
    let msg = pyjson::dumps_canon(&PyJson::Object(pairs));
    base64_decode(sig).is_some_and(|s| slhdsa::verify(p, pk, msg.as_bytes(), &s, ctx))
}

/// Verify each item on up to `threads` threads: a cold check of a large log is CPU-bound in its signatures.
fn verify_all<T: Sync>(items: &[T], threads: usize, one: impl Fn(&T) -> bool + Sync) -> Vec<bool> {
    let per = items.len().div_ceil(threads.max(1)).max(1);
    std::thread::scope(|s| {
        let parts: Vec<_> = items.chunks(per).map(|c| s.spawn(|| c.iter().map(&one).collect::<Vec<bool>>())).collect();
        parts.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    })
}

/// What the check says, as the core's `Report`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub stretches: Vec<(i64, i64, String)>,
    pub altered: Vec<String>,
    pub rotated: i64,
    /// Why the fixed target could not be proved.
    pub unknown: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Cursor {
    dev: u64,
    ino: u64,
    pub done: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    tail: String,
}

/// What a cursor finds of its file now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Look {
    /// Every identity field as it was: not written since (a ctime cannot be put back).
    Untouched,
    /// The same file, not cut below the cursor, its bytes before the cursor ending as they did: grown, or written, or
    /// renamed. What it holds past the cursor may be read; what it holds before it is not proven unchanged.
    Moved,
    /// Another file, a shorter one, or one whose bytes before the cursor end otherwise: read it whole.
    Recut,
}

fn times(m: &Metadata) -> (i64, i64) {
    (
        m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()),
        m.ctime().saturating_mul(1_000_000_000).saturating_add(m.ctime_nsec()),
    )
}

impl Cursor {
    /// The sha256 of the `span` bytes before `at`.
    fn tail_of(fh: &mut File, at: u64, span: u64) -> io::Result<String> {
        let from = at.saturating_sub(span);
        let mut buf = vec![0u8; (at - from) as usize];
        fh.seek(SeekFrom::Start(from))?;
        fh.read_exact(&mut buf)?;
        Ok(hex_encode(&fleetd_infra::crypto::sha256(&[&buf])))
    }

    /// The cursor at `done` in `fh`, its identity read from the descriptor now.
    pub fn at(fh: &mut File, done: u64, span: u64) -> io::Result<Cursor> {
        let m = fh.metadata()?;
        let (mtime_ns, ctime_ns) = times(&m);
        Ok(Cursor { dev: m.dev(), ino: m.ino(), done, size: m.size(), mtime_ns, ctime_ns, tail: Cursor::tail_of(fh, done, span)? })
    }

    /// The file as `m` (a stat of the path) says, every field as it was: nothing to open.
    pub fn untouched(&self, m: &Metadata) -> bool {
        (m.dev(), m.ino(), m.size()) == (self.dev, self.ino, self.size) && times(m) == (self.mtime_ns, self.ctime_ns)
    }

    /// The file behind `fh` against this cursor, reading at most `span` bytes.
    pub fn look(&self, fh: &mut File, span: u64) -> io::Result<Look> {
        let m = fh.metadata()?;
        Ok(if (m.dev(), m.ino()) != (self.dev, self.ino) || m.size() < self.done || Cursor::tail_of(fh, self.done, span)? != self.tail {
            Look::Recut
        } else if self.untouched(&m) {
            Look::Untouched
        } else {
            Look::Moved
        })
    }
}

/// One proven prefix, with the metadata captured before its bytes were read (never after EOF).
struct Fed {
    stamp: Metadata,
    done: u64,
    run: Sha256Run,
    closed: bool,
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

fn same_stamp(a: &Metadata, b: &Metadata) -> bool {
    same_file(a, b) && a.len() == b.len() && times(a) == times(b)
}

#[derive(Debug)]
enum Unproved {
    Moved,
    Budget,
}

impl std::fmt::Display for Unproved {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Moved => "the log changed while it was read; retry when it is stable",
            Self::Budget => "the log could not be proved within the status byte budget (notary.prefix_hash_bytes); use --audit",
        })
    }
}

impl std::error::Error for Unproved {}

pub(super) fn unknown(err: &io::Error) -> Option<Report> {
    err.get_ref().filter(|e| e.is::<Unproved>()).map(|e| Report { unknown: Some(format!("UNKNOWN: {e}")), ..Report::default() })
}

struct Target {
    path: PathBuf,
    file: File,
    stamp: Metadata,
}

/// A single request's descriptors, lengths and meter. Even the genesis probe and a rebuild use this meter.
pub(super) struct Snapshot {
    path: PathBuf,
    files: Vec<Target>,
    left: u64,
    read: u64,
}

impl Snapshot {
    pub(super) fn open(path: &Path, budget: Option<u64>) -> io::Result<Self> {
        let files = chain_files(path)?.into_iter().map(|(path, listed)| {
            let file = open(&path).map_err(moved_if_missing)?;
            let stamp = file.metadata()?;
            if !same_file(&listed, &stamp) {
                return Err(io::Error::other(Unproved::Moved));
            }
            Ok(Target { path, file, stamp })
        }).collect::<io::Result<_>>()?;
        Ok(Self { path: path.to_path_buf(), files, left: budget.unwrap_or(u64::MAX), read: 0 })
    }

    /// A change of any kind is ambiguous. A larger file is not evidence that old bytes stayed unchanged.
    pub(super) fn stable(&self) -> io::Result<()> {
        let now = chain_files(&self.path).map_err(moved_if_missing)?;
        if now.len() != self.files.len() || now.iter().zip(&self.files).any(|((path, stamp), target)| path != &target.path || !same_stamp(stamp, &target.stamp)) {
            return Err(io::Error::other(Unproved::Moved));
        }
        Ok(())
    }

    fn reader(&mut self, i: usize, start: u64, end: u64) -> io::Result<LedgerRead<'_>> {
        let file = &mut self.files[i].file;
        file.seek(SeekFrom::Start(start))?;
        Ok(LedgerRead { file, remaining: end - start, left: &mut self.left, read: &mut self.read })
    }

    pub(super) fn first_line(&mut self) -> io::Result<Vec<u8>> {
        let (i, target) = self.files.iter().enumerate().next_back().filter(|(_, t)| t.path == self.path)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let mut line = Vec::new();
        let result = BufReader::new(self.reader(i, 0, target.stamp.len())?).read_until(b'\n', &mut line);
        self.stable()?;
        result.map(|_| line)
    }

    pub(super) fn count_entries(&mut self, chunk: usize) -> io::Result<u64> {
        let mut entries = 0;
        let result = (0..self.files.len()).try_for_each(|i| {
            let closed = self.closed(i);
            let mut reader = self.reader(i, 0, self.files[i].stamp.len())?;
            let chunk = reader.chunk(chunk);
            each_line(&mut reader, chunk, closed, None, |line| {
                entries += u64::from(text(&row(line)?, "k") == Some("e"));
                Ok(())
            }).map(|_| ())
        });
        self.stable()?;
        result.map(|()| entries)
    }

    pub(super) fn find_entry(&mut self, seq: i64, chunk: usize) -> io::Result<Option<serde_json::Value>> {
        let mut found: Option<serde_json::Value> = None;
        let result = (0..self.files.len()).try_for_each(|i| {
            if found.is_some() {
                return Ok(());
            }
            let closed = self.closed(i);
            let mut reader = self.reader(i, 0, self.files[i].stamp.len())?;
            let chunk = reader.chunk(chunk);
            each_line(&mut reader, chunk, closed, None, |line| {
                if found.is_some() {
                    return Ok(());
                }
                let parsed = row(line)?;
                let matches_seq = int(parsed.get("seq")) == Some(seq)
                    || (seq == 0 && text(&parsed, "k") == Some("g"));
                if matches_seq {
                    let doc: serde_json::Value = serde_json::from_slice(line)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    found = Some(doc);
                }
                Ok(())
            })
            .map(|_| ())
        });
        self.stable()?;
        result.map(|()| found)
    }

    fn closed(&self, i: usize) -> bool {
        // Keep the core's handling of the last listed file, even when the open log is absent.
        i + 1 < self.files.len()
    }
}

fn moved_if_missing(err: io::Error) -> io::Error {
    if err.kind() == io::ErrorKind::NotFound { io::Error::other(Unproved::Moved) } else { err }
}

struct LedgerRead<'a> {
    file: &'a mut File,
    remaining: u64,
    left: &'a mut u64,
    read: &'a mut u64,
}

impl LedgerRead<'_> {
    fn chunk(&self, chunk: usize) -> usize {
        self.remaining.min(*self.left).min(chunk as u64) as usize
    }
}

impl Read for LedgerRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = self.chunk(buf.len());
        if want == 0 {
            return Err(io::Error::other(Unproved::Budget));
        }
        let n = self.file.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::other(Unproved::Moved));
        }
        self.remaining -= n as u64;
        *self.left -= n as u64;
        *self.read += n as u64;
        Ok(n)
    }
}

#[derive(Clone, Debug)]
struct Head {
    seq: i64,
    fp: Option<Vec<u8>>,
    t: f64,
    log: Option<String>,
    ok: bool,
}

/// A judged witness row: (log, seq, fp, seen, wsig holds).
type Judged = (Option<String>, i64, Option<Vec<u8>>, f64, bool);

/// The core's Checker, with the cursor the module doc describes.
pub struct Checker {
    path: PathBuf,
    param: Param,
    threads: usize,
    budget: u64,
    box_pk: Option<Vec<u8>>,
    witness_pk: Option<Vec<u8>>,
    fed: Vec<Fed>,
    rows_fed: u64,
    genesis: Option<PyJson>,
    fps: HashMap<i64, [u8; 32]>,
    prev: Option<[u8; 32]>,
    expect: Option<i64>,
    chain_msg: Option<String>,
    broken: bool,
    rotated: i64,
    last: i64,
    /// Entry rows fed, the status's count of entries recorded.
    pub entries: u64,
    heads: Vec<Head>,
    /// Head rows fed but not yet verified: verified together, on `threads` threads, once a feed ends.
    pending: Vec<PyJson>,
    wrows: HashMap<String, Judged>,
    given: Option<Vec<String>>,
    report: Option<Report>,
    /// Times the state was rebuilt from the log's first byte after a first read (the status JSON's `cold_checks`).
    pub cold: u64,
    /// Signatures verified, heads and witness rows: what a refresh cost.
    pub verified: u64,
    /// Bytes read from the log's files, every read: what a refresh cost in I/O.
    pub read_bytes: u64,
    /// Called once a file's descriptor is open and judged, before what it holds is read: a test's seam for a swap.
    #[doc(hidden)]
    pub between: Option<Box<dyn FnMut() + Send>>,
}

impl Checker {
    pub fn new(path: &Path, param: Param, threads: usize) -> Checker {
        Checker {
            path: path.to_path_buf(),
            param,
            threads,
            budget: 256 << 20,
            box_pk: None,
            witness_pk: None,
            fed: Vec::new(),
            rows_fed: 0,
            genesis: None,
            fps: HashMap::new(),
            prev: None,
            expect: None,
            chain_msg: None,
            broken: false,
            rotated: 0,
            last: 0,
            entries: 0,
            heads: Vec::new(),
            pending: Vec::new(),
            wrows: HashMap::new(),
            given: None,
            report: None,
            cold: 0,
            verified: 0,
            read_bytes: 0,
            between: None,
        }
    }

    /// The total ledger bytes a status may read (notary.prefix_hash_bytes).
    pub fn with_budget(mut self, budget: u64) -> Checker {
        self.budget = budget;
        self
    }

    fn reset(&mut self) {
        let (cold, verified, read) = (self.cold + u64::from(!self.fed.is_empty()), self.verified, self.read_bytes);
        let (box_pk, witness_pk, between) = (self.box_pk.take(), self.witness_pk.take(), self.between.take());
        *self = Checker::new(&self.path, self.param, self.threads).with_budget(self.budget);
        (self.cold, self.verified, self.read_bytes, self.box_pk, self.witness_pk, self.between) = (cold, verified, read, box_pk, witness_pk, between);
    }

    /// What the state holds in memory, for the checker cache's budget.
    pub fn bytes(&self) -> u64 {
        (self.fps.len() * 56 + self.heads.len() * 96 + self.wrows.len() * 160 + self.fed.len() * 512) as u64 + 512
    }

    /// A bounded status, against the supplied witness rows and keys.
    pub fn refresh(&mut self, witness_rows: Option<&[PyJson]>, box_pk: &[u8], witness_pk: Option<&[u8]>, chunk: usize) -> io::Result<Report> {
        self.check(witness_rows, box_pk, witness_pk, chunk, Some(self.budget))
    }

    fn check(&mut self, rows: Option<&[PyJson]>, box_pk: &[u8], witness_pk: Option<&[u8]>, chunk: usize, budget: Option<u64>) -> io::Result<Report> {
        match Snapshot::open(&self.path, budget) {
            Ok(mut target) => self.refresh_target(&mut target, rows, box_pk, witness_pk, chunk),
            Err(err) => unknown(&err).ok_or(err),
        }
    }

    pub(super) fn refresh_target(&mut self, target: &mut Snapshot, rows: Option<&[PyJson]>, box_pk: &[u8], witness_pk: Option<&[u8]>, chunk: usize) -> io::Result<Report> {
        let mut mutated = false;
        let result = self.refresh_rows(target, rows, box_pk, witness_pk, chunk, &mut mutated);
        self.read_bytes += target.read;
        // Check even on a failed feed: a short or unparsable read during a change is not a verdict.
        match target.stable().and(result) {
            Ok(report) => Ok(report),
            Err(err) => {
                if mutated {
                    self.reset(); // a failed feed may have applied rows without advancing a cursor
                }
                unknown(&err).ok_or(err)
            }
        }
    }

    fn refresh_rows(&mut self, target: &mut Snapshot, witness_rows: Option<&[PyJson]>, box_pk: &[u8], witness_pk: Option<&[u8]>, chunk: usize, mutated: &mut bool) -> io::Result<Report> {
        if self.box_pk.as_deref().is_some_and(|k| k != box_pk) {
            self.reset();
        } else if self.witness_pk.as_deref() != witness_pk && self.box_pk.is_some() {
            self.wrows.clear();
            self.report = None;
        }
        self.box_pk = Some(box_pk.to_vec());
        self.witness_pk = witness_pk.map(<[u8]>::to_vec);
        let moved = self.feed(target, chunk, mutated)?;
        let given: Option<Vec<String>> = witness_rows.map(|ws| ws.iter().map(pyjson::dumps_canon).collect());
        if moved || self.report.is_none() || given != self.given {
            self.judge(witness_rows, given.as_deref());
            self.report = Some(self.finish(witness_rows.is_some(), given.as_deref()));
            self.given = given;
        }
        Ok(self.report.clone().unwrap_or_default())
    }

    /// Before reusing parsed rows, prove each changed prefix or rebuild in the same target and remaining budget.
    fn feed(&mut self, target: &mut Snapshot, chunk: usize, mutated: &mut bool) -> io::Result<bool> {
        if let Some(seam) = self.between.as_mut() {
            seam();
        }
        let n = self.fed.len();
        let mut recut = n > target.files.len();
        for (i, (old, file)) in self.fed.iter().zip(&target.files).enumerate() {
            recut |= !same_file(&old.stamp, &file.stamp) || old.done > file.stamp.len()
                || (i + 1 < n && old.stamp.len() != file.stamp.len()) || (old.closed && !target.closed(i));
        }
        let need = if recut {
            target.files.iter().fold(0u64, |acc, f| acc.saturating_add(f.stamp.len()))
        } else {
            target.files.iter().enumerate().fold(0u64, |acc, (i, file)| {
                let bytes = match self.fed.get(i) {
                    Some(old) if old.closed == target.closed(i) && same_stamp(&old.stamp, &file.stamp) => 0,
                    Some(old) if same_stamp(&old.stamp, &file.stamp) => file.stamp.len().saturating_sub(old.done),
                    _ => file.stamp.len(),
                };
                acc.saturating_add(bytes)
            })
        };
        if need > target.left {
            return Err(io::Error::other(Unproved::Budget));
        }
        if !recut {
            for (i, old) in self.fed.iter().enumerate() {
                if !same_stamp(&old.stamp, &target.files[i].stamp) {
                    let mut reader = target.reader(i, 0, old.done)?;
                    let mut run = Sha256Run::default();
                    let mut buf = [0; 64 << 10];
                    loop {
                        let n = reader.read(&mut buf)?;
                        if n == 0 { break; }
                        run.update(&buf[..n]);
                    }
                    if run.hex() != old.run.hex() {
                        recut = true;
                        break;
                    }
                }
            }
        }
        if recut {
            self.reset();
            let rebuild_need = target.files.iter().fold(0u64, |acc, f| acc.saturating_add(f.stamp.len()));
            if rebuild_need > target.left {
                return Err(io::Error::other(Unproved::Budget));
            }
        }
        let mut moved = false;
        for i in 0..target.files.len() {
            let stamp = target.files[i].stamp.clone();
            let closed = target.closed(i);
            let old = self.fed.get(i);
            if old.is_some_and(|f| f.closed == closed && same_stamp(&f.stamp, &stamp)) {
                continue;
            }
            let (from, mut run) = old.map_or_else(|| (0, Sha256Run::default()), |f| (f.done, f.run.clone()));
            let mut reader = target.reader(i, from, stamp.len())?;
            let chunk = reader.chunk(chunk);
            let done = from + each_line(&mut reader, chunk, closed, Some(&mut run), |line| {
                let parsed = row(line)?;
                *mutated = true;
                self.feed_row(parsed);
                Ok(())
            })?;
            let fed = Fed { stamp, done, run, closed };
            moved |= done > from || i == self.fed.len();
            if let Some(old) = self.fed.get_mut(i) {
                *old = fed;
            } else {
                self.fed.push(fed);
            }
            *mutated = true;
        }
        if moved {
            self.verify_new_heads();
        }
        Ok(moved)
    }

    /// The core's `_feed`: the chain half of check()'s first pass and its heads pass, one row in file order.
    fn feed_row(&mut self, row: PyJson) {
        let k = text(&row, "k").map(str::to_owned);
        if k.as_deref() == Some("e") {
            self.entries += 1;
        }
        self.rows_fed += 1;
        if self.rows_fed == 1 {
            if k.as_deref() == Some("g") {
                let fp = fingerprint(&row);
                self.fps.insert(0, fp);
                self.prev = Some(fp);
                self.genesis = Some(row);
            }
            return;
        }
        let Some(genesis) = &self.genesis else { return };
        let chained_from = genesis.get("prev").is_some_and(|p| *p != PyJson::Null);
        match k.as_deref() {
            Some("h") => self.heads.push(Head {
                seq: int(row.get("seq")).unwrap_or(-1),
                fp: text(&row, "fp").and_then(hex_decode_lower),
                t: num(row.get("t")).unwrap_or(0.0),
                log: text(&row, "log").map(str::to_owned),
                ok: false,
            }),
            Some("g") if !self.broken => {
                if text(&row, "prev").and_then(hex_decode_lower).as_deref() != self.prev.as_ref().map(|p| &p[..]) {
                    self.broken = true;
                    self.chain_msg = Some("a rotated segment does not follow the log before it (changed, deleted or reordered)".into());
                } else {
                    self.prev = Some(fingerprint(&row));
                }
            }
            Some("e") if !self.broken => {
                let seq = int(row.get("seq"));
                let expect = match self.expect {
                    Some(e) => e,
                    None => {
                        let e = if chained_from { seq.unwrap_or(1) } else { 1 };
                        let rot = if chained_from { e.checked_sub(1) } else { Some(0) };
                        let Some(rot) = rot else {
                            self.broken = true;
                            self.chain_msg = Some("entry sequence number out of range".into());
                            return;
                        };
                        self.rotated = rot;
                        e
                    }
                };
                let prev = text(&row, "prev").and_then(hex_decode_lower);
                if seq != Some(expect) || prev.as_deref() != self.prev.as_ref().map(|p| &p[..]) {
                    self.broken = true;
                    self.chain_msg = Some(format!("entry {expect} does not follow the one before it (changed, deleted, inserted or reordered)"));
                    self.expect = Some(expect);
                } else {
                    let Some(next) = expect.checked_add(1) else {
                        self.broken = true;
                        self.chain_msg = Some("entry sequence number out of range".into());
                        return;
                    };
                    let fp = fingerprint(&row);
                    self.fps.insert(expect, fp);
                    self.prev = Some(fp);
                    self.expect = Some(next);
                    self.last = expect;
                }
            }
            _ => {}
        }
        if k.as_deref() == Some("h") {
            self.pending.push(row);
        }
    }

    fn verify_new_heads(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        let (p, pk) = (self.param, self.box_pk.clone().unwrap_or_default());
        let oks = verify_all(&pending, self.threads, |row| {
            text(row, "sig").is_some_and(|sig| holds(&p, &pk, row, &HEAD_KEYS, sig, HEAD_CTX))
        });
        self.verified += pending.len() as u64;
        let from = self.heads.len() - pending.len();
        for (head, ok) in self.heads[from..].iter_mut().zip(oks) {
            head.ok = ok;
        }
    }

    fn judge(&mut self, rows: Option<&[PyJson]>, keys: Option<&[String]>) {
        let (Some(rows), Some(keys)) = (rows, keys) else {
            self.wrows.clear();
            return;
        };
        let mut judged = std::mem::take(&mut self.wrows);
        let fresh: Vec<(&String, &PyJson)> = keys.iter().zip(rows).filter(|(k, _)| !judged.contains_key(*k)).collect();
        let (p, pk) = (self.param, self.witness_pk.clone());
        let oks = verify_all(&fresh, self.threads, |(_, w)| {
            pk.as_deref().zip(text(w, "wsig")).is_some_and(|(pk, sig)| holds(&p, pk, w, &WITNESS_KEYS, sig, WITNESS_CTX))
        });
        self.verified += fresh.len() as u64;
        for ((key, w), ok) in fresh.into_iter().zip(oks) {
            let one = (text(w, "log").map(str::to_owned), int(w.get("seq")).unwrap_or(-1), text(w, "fp").and_then(hex_decode_lower), num(w.get("seen")).unwrap_or(0.0), ok);
            judged.insert(key.clone(), one);
        }
        self.wrows = keys.iter().filter_map(|k| judged.remove_entry(k)).collect();
    }

    /// The core's `_finish`: chain, then heads in file order, then witness rows in store order, then the stretches.
    fn finish(&self, witness_given: bool, keys: Option<&[String]>) -> Report {
        let mut rep = Report::default();
        let Some(g) = &self.genesis else {
            rep.altered.push("the log does not open with its first entry".into());
            return rep;
        };
        if text(g, "pk") != Some(hex_encode(self.box_pk.as_deref().unwrap_or_default()).as_str()) {
            rep.altered.push("the log names another box key than the one given".into());
            return rep;
        }
        rep.rotated = self.rotated;
        let glog = text(g, "log");
        let (mut msgs, mut signed) = (Vec::new(), 0);
        for h in &self.heads {
            if !(h.ok && h.log.as_deref() == glog) {
                msgs.push(format!("the box's head over entry {} does not hold under the box's key", h.seq));
            } else if self.fps.get(&h.seq).map(|f| &f[..]) != h.fp.as_deref() {
                msgs.push(format!("entries up to {} differ from what the box signed at {}", h.seq, utc(h.t, 'T')));
            } else {
                signed = signed.max(h.seq);
            }
        }
        let mut witnessed = Vec::new();
        for (log, seq, fp, seen, ok) in keys.unwrap_or_default().iter().filter_map(|k| self.wrows.get(k)) {
            if log.as_deref() != glog || (rep.rotated != 0 && *seq <= rep.rotated) {
                continue;
            }
            if !ok {
                msgs.push(format!("a witness row for entry {seq} does not hold under the witness's key"));
            } else if *seq > self.last {
                msgs.push(format!("the witness held entry {seq} at {}; the log ends at {}", utc(*seen, 'T'), self.last));
            } else if self.fps.get(seq).map(|f| &f[..]) != fp.as_deref() {
                msgs.push(format!("entries up to {seq} differ from what the witness held at {}", utc(*seen, 'T')));
            } else {
                witnessed.push((*seq, *seen));
            }
        }
        rep.altered = self.chain_msg.iter().cloned().chain(msgs).collect();
        if !rep.altered.is_empty() {
            return rep;
        }
        witnessed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let mut start = rep.rotated.saturating_add(1);
        if !witness_given {
            rep.stretches.push((start, signed, "self-signed only: the box's owner could have rewritten this (no witness given)".into()));
        } else {
            let from_start = witnessed.first().is_some_and(|w| w.0 == 0);
            for (seq, seen) in witnessed {
                if seq < start {
                    continue;
                }
                rep.stretches.push(if start == 1 && !from_start {
                    (1, seq, format!("self-signed only: written before anyone else held a piece of this log; the box's owner could have rewritten it until {}", utc(seen, 'T')))
                } else {
                    (start, seq, format!("unaltered since witnessed at {}", utc(seen, 'T')))
                });
                let Some(next) = seq.checked_add(1) else {
                    return rep;
                };
                start = next;
            }
            rep.stretches.push((start, signed, "self-signed only: the box's owner could have rewritten this".into()));
            start = start.max(signed.saturating_add(1));
        }
        if let Some(next_signed) = signed.checked_add(1) {
            rep.stretches.push((start.max(next_signed), self.last, "unsigned: anyone who can write the file could have changed this".into()));
        }
        rep
    }
}

/// The core's `segments` then the open file: a rotated log's closed segments `<log>.<first>-<last>`, oldest first, and
/// the log itself when it is there, each with its stat.
pub fn chain_files(path: &Path) -> io::Result<Vec<(PathBuf, std::fs::Metadata)>> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut segs = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let name = item?.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix(&base).and_then(|r| r.strip_prefix('.')) else { continue };
        let mut parts = rest.split('-');
        if let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) {
            if let (Ok(a), Ok(b)) = (a.trim().parse::<i64>(), b.trim().parse::<i64>()) {
                segs.push((a, b, dir.join(&name)));
            }
        }
    }
    segs.sort();
    let mut out = Vec::new();
    for (_, _, p) in segs {
        let meta = std::fs::metadata(&p)?;
        check_target_meta(&meta)?;
        out.push((p, meta));
    }
    match std::fs::metadata(path) {
        Ok(meta) => {
            check_target_meta(&meta)?;
            out.push((path.to_path_buf(), meta));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound && !out.is_empty() => {}
        Err(e) => return Err(e),
    }
    Ok(out)
}

fn check_target_meta(meta: &Metadata) -> io::Result<()> {
    if meta.is_dir() {
        return Err(io::Error::from(io::ErrorKind::IsADirectory));
    }
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(())
}

/// Open a notary log file to read.
pub fn open(path: &Path) -> io::Result<File> {
    File::open(path) // fail-open-allow: every caller carries the error out with `?` (a log that cannot be read says so)
}

/// One log line as its row; a line that is no JSON is the core's ValueError.
pub fn row(line: &[u8]) -> io::Result<PyJson> {
    std::str::from_utf8(line).ok().and_then(pyjson::loads).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "ValueError"))
}

/// Each non-blank whole line of `fh` from where it stands, read `chunk` bytes at a time; a last line with no newline
/// counts when `tail` (a closed segment); `run` is fed every byte consumed. -> the bytes consumed: the offset a cursor
/// stands at after them.
pub fn each_line(fh: &mut impl Read, chunk: usize, tail: bool, mut run: Option<&mut Sha256Run>, mut f: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<u64> {
    let (mut used, mut held, mut buf) = (0u64, Vec::new(), vec![0u8; chunk.max(1)]);
    loop {
        let got = fh.read(&mut buf)?;
        held.extend_from_slice(&buf[..got]);
        let end = if got == 0 && tail { held.len() } else { held.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1) };
        for line in held[..end].split(|b| *b == b'\n').filter(|l| !l.iter().all(u8::is_ascii_whitespace)) {
            f(line)?;
        }
        if let Some(run) = run.as_deref_mut() {
            run.update(&held[..end]);
        }
        held.drain(..end);
        used += end as u64;
        if got == 0 {
            return Ok(used);
        }
    }
}

/// notaryread `report_words`: (words, altered_at) in plain words.
pub fn report_words(rep: &Report) -> (String, Option<i64>) {
    if let (None, Some(unknown)) = (rep.altered.first(), &rep.unknown) {
        return (unknown.clone(), None);
    }
    if let Some(first) = rep.altered.first() {
        let re = fleetd_infra::regex::Regex::new(r"\b(?:entry|entries up to|held entry) (\d+)").expect("a fixed pattern");
        let at = rep.altered.iter().flat_map(|a| re.captures_iter(a).filter_map(|c| c[1].parse::<i64>().ok()).collect::<Vec<_>>()).min();
        let shown = at.map_or("?".to_string(), |n| n.to_string());
        return (format!("ALTERED at or before entry {shown}: {first}"), at);
    }
    let parts: Vec<(&str, i64, i64, &str)> = rep
        .stretches
        .iter()
        .filter(|(a, b, _)| b >= a)
        .map(|(a, b, what)| {
            let kind = if what.starts_with("unaltered since witnessed") {
                "unaltered"
            } else if what.starts_with("self-signed only") {
                "self"
            } else {
                "unsigned"
            };
            (kind, *a, *b, what.as_str())
        })
        .collect();
    if parts.is_empty() {
        return ("nothing recorded yet".into(), None);
    }
    let last = parts.iter().filter(|p| p.0 == "unaltered").fold(None, |best: Option<&(&str, i64, i64, &str)>, p| match best {
        Some(b) if b.2 >= p.2 => Some(b),
        _ => Some(p),
    });
    let mut words = Vec::new();
    if let Some(lw) = last {
        words.push(format!("entries {}-{} {}", parts[0].1, lw.2, lw.3));
    }
    for (kind, a, b, _) in &parts {
        match (*kind, last) {
            ("self", None) => words.push(format!("entries {a}-{b} self-signed only")),
            ("self", Some(lw)) if *a > lw.2 => words.push(format!("entries {a}-{b} self-signed only")),
            ("self", Some(lw)) if *a == 1 => words[0] = format!("entries {a}-{} self-signed only until first witnessed, then {}", lw.2, lw.3),
            ("unsigned", _) => words.push(format!("entries {a}-{b} unsigned yet")),
            _ => {}
        }
    }
    (words.join("; "), None)
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn checker_does_not_panic_on_extreme_entry_seq() {
        let base = std::env::temp_dir().join(format!("g5notaryseq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let param = slhdsa::param("128s").unwrap();
        let genesis = serde_json::json!({"k": "g", "log": "l1", "pk": "00", "prev": "aa"}).to_string();
        let g_row = pyjson::loads(&genesis).unwrap();
        let prev = hex_encode(&fingerprint(&g_row));

        for (tag, seq) in [("min", i64::MIN), ("max", i64::MAX)] {
            let log = base.join(format!("notary-{tag}.jsonl"));
            let entry = serde_json::json!({"k": "e", "seq": seq, "t": 1.0, "prev": prev}).to_string();
            std::fs::write(&log, format!("{genesis}\n{entry}\n")).unwrap();
            let mut checker = Checker::new(&log, param, 1);
            let rep = checker
                .refresh(None, &[0u8], None, 65536)
                .expect("extreme seq must not error or panic");
            assert!(
                !rep.altered.is_empty(),
                "out-of-range entry seq {seq} must fail closed as altered: {rep:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn chain_files_rejects_fifo_without_blocking() {
        let base = std::env::temp_dir().join(format!("g5notaryfifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let fifo = base.join("notary.fifo");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed");

        let res = chain_files(&fifo);
        let _ = std::fs::remove_dir_all(&base);
        assert!(res.is_err(), "FIFO path must be rejected before open(): {res:?}");
    }
}
