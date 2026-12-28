//! The record's check: a notary log's hash chain, its signed heads and its witness's countersignatures, judged the way the notary core judges them, kept across appends and rotations.
//!
//! A status proves the byte targets captured at open, under one total ledger-read budget. A cached prefix can be
//! reused for an unchanged file, when the in-process writer (`fleetd_infra::notary_chain`) proves an unbroken
//! append-only generation on that exact inode with zero intervening external writes, or after hashing that prefix
//! again on the same descriptor as the suffix. A tail match is not proof. An audit starts from byte zero, without
//! the status budget or writer proof, and never reads beyond its targets.
//! Without a writer-backed generation, either check needs stable file metadata and chain membership through its
//! final check, except append-only growth at the end of the open log, which keeps the checked prefix and verdict
//! only after proving that same file's checked prefix bytes still hash unchanged under the same budget (or via the
//! unbroken in-process writer generation). Any other move stays UNKNOWN, and no verdict adopts bytes appended after open.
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
    writer_gen: Option<u64>,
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

pub(super) fn moved_error() -> io::Error {
    io::Error::other(Unproved::Moved)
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

#[derive(Clone, Debug)]
enum Stability {
    Exact,
    TailGrew(Metadata),
}

impl Snapshot {
    pub(super) fn remaining_budget(&self) -> u64 {
        self.left
    }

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

    /// Classify whether the on-disk chain matches this snapshot exactly, grew only at the end of
    /// the open log file (same inode, strictly longer, all closed segments unchanged), or moved
    /// for any other reason (`Unproved::Moved`).
    fn stability(&self) -> io::Result<Stability> {
        let now = chain_files(&self.path).map_err(moved_if_missing)?;
        if now.len() != self.files.len() {
            return Err(io::Error::other(Unproved::Moved));
        }
        let mut tail_grew: Option<Metadata> = None;
        for (i, ((path, stamp), target)) in now.iter().zip(&self.files).enumerate() {
            if path != &target.path {
                return Err(io::Error::other(Unproved::Moved));
            }
            if same_stamp(stamp, &target.stamp) {
                continue;
            }
            let is_open_tail = i + 1 == self.files.len() && target.path == self.path;
            if is_open_tail && same_file(stamp, &target.stamp) && stamp.len() > target.stamp.len() {
                tail_grew = Some(stamp.clone());
            } else {
                return Err(io::Error::other(Unproved::Moved));
            }
        }
        Ok(match tail_grew {
            Some(meta) => Stability::TailGrew(meta),
            None => Stability::Exact,
        })
    }

    /// A change of any kind is ambiguous without a prefix proof.
    pub(super) fn stable(&self) -> io::Result<()> {
        match self.stability()? {
            Stability::Exact => Ok(()),
            Stability::TailGrew(_) => Err(io::Error::other(Unproved::Moved)),
        }
    }

    /// Stream bytes `0..done` of file `i` through `Sha256Run` under this snapshot's byte budget.
    fn hash_prefix(&mut self, i: usize, done: u64) -> io::Result<Sha256Run> {
        let mut reader = self.reader(i, 0, done)?;
        let mut run = Sha256Run::default();
        let mut buf = [0u8; 64 << 10];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            run.update(&buf[..n]);
        }
        Ok(run)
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
            found = self.find_entry_in_file(i, seq, chunk)?;
            Ok(())
        });
        self.stable()?;
        result.map(|()| found)
    }

    /// Locate the first row matching `seq` in file `i`. For monotonic logs larger than
    /// `FIND_ENTRY_LINEAR_WINDOW`, binary-searches to the lower bound of `seq` using small
    /// probes (~16 KiB) so single-entry lookups read O(log N) bytes instead of scanning a
    /// multi-100 MiB ledger from byte 0 to EOF. Falls back to an early-exit linear scan on
    /// small or non-monotonic files, preserving exact first-match-in-file-order semantics.
    fn find_entry_in_file(&mut self, i: usize, seq: i64, chunk: usize) -> io::Result<Option<serde_json::Value>> {
        let file_len = self.files[i].stamp.len();
        if file_len == 0 {
            return Ok(None);
        }
        let closed = self.closed(i);
        let probe_chunk = chunk.clamp(1, FIND_ENTRY_PROBE_CHUNK);
        let linear_chunk = chunk.clamp(1, FIND_ENTRY_LINEAR_WINDOW as usize);
        if file_len <= FIND_ENTRY_LINEAR_WINDOW {
            return match self.scan_entry_from(i, 0, seq, closed, None, linear_chunk)? {
                ScanOutcome::Found(doc) => Ok(Some(doc)),
                ScanOutcome::NotFound | ScanOutcome::NonMonotonic => Ok(None),
            };
        }

        let Some(first) = self.probe_line_at_or_after(i, 0, closed, probe_chunk)? else {
            return Ok(None);
        };
        if first.matches(seq) {
            let doc: serde_json::Value = serde_json::from_slice(&first.raw)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(Some(doc));
        }

        let hi_seq = match self.probe_last_seq(i, closed, probe_chunk)? {
            TailProbe::NonMonotonic => return self.find_entry_linear(i, seq, closed, linear_chunk),
            TailProbe::Last(last) if last < first.seq => {
                return self.find_entry_linear(i, seq, closed, linear_chunk);
            }
            TailProbe::Last(last) if seq > last => return Ok(None),
            TailProbe::Last(last) => Some(last),
            TailProbe::Unknown => None,
        };
        if seq < first.seq {
            return Ok(None);
        }

        let (mut lo, mut hi) = (first.line_end, file_len);
        let (mut lo_seq, mut hi_seq) = (first.seq, hi_seq);
        while hi.saturating_sub(lo) > FIND_ENTRY_LINEAR_WINDOW {
            let mid = lo + (hi - lo) / 2;
            let Some(probed) = self.probe_line_at_or_after(i, mid, closed, probe_chunk)? else {
                break;
            };
            if probed.seq < lo_seq || hi_seq.is_some_and(|hs| probed.seq > hs) {
                return self.find_entry_linear(i, seq, closed, linear_chunk);
            }
            if probed.line_start >= hi {
                break;
            }
            if probed.seq < seq {
                lo = probed.line_end;
                lo_seq = probed.seq;
            } else {
                hi = mid;
                hi_seq = Some(probed.seq);
            }
        }

        match self.scan_entry_from(i, lo, seq, closed, Some(lo_seq), probe_chunk)? {
            ScanOutcome::Found(doc) => Ok(Some(doc)),
            ScanOutcome::NotFound => Ok(None),
            ScanOutcome::NonMonotonic => self.find_entry_linear(i, seq, closed, linear_chunk),
        }
    }

    fn find_entry_linear(&mut self, i: usize, seq: i64, closed: bool, chunk: usize) -> io::Result<Option<serde_json::Value>> {
        match self.scan_entry_from(i, 0, seq, closed, None, chunk)? {
            ScanOutcome::Found(doc) => Ok(Some(doc)),
            ScanOutcome::NotFound | ScanOutcome::NonMonotonic => Ok(None),
        }
    }

    /// Return the first complete non-blank line carrying a `seq` (or genesis `"k":"g"`) that starts
    /// at or after `offset` (when `offset > 0`, skips the partial line up through the first `\n`).
    fn probe_line_at_or_after(&mut self, i: usize, offset: u64, closed: bool, probe_chunk: usize) -> io::Result<Option<ProbedLine>> {
        let file_len = self.files[i].stamp.len();
        if offset >= file_len {
            return Ok(None);
        }
        let mut reader = self.reader(i, offset, file_len)?;
        let step = probe_chunk.max(1);
        let mut buf = vec![0u8; step];
        let mut held = Vec::new();
        let mut held_start = offset;
        let mut skipped_partial = offset == 0;
        loop {
            let got = reader.read(&mut buf)?;
            if got > 0 {
                held.extend_from_slice(&buf[..got]);
            }
            if !skipped_partial {
                if let Some(nl) = held.iter().position(|&b| b == b'\n') {
                    let drop_n = nl + 1;
                    held.drain(..drop_n);
                    held_start += drop_n as u64;
                    skipped_partial = true;
                } else if got == 0 {
                    return Ok(None);
                } else {
                    held_start += held.len() as u64;
                    held.clear();
                    continue;
                }
            }
            while let Some((line_len, consume)) = next_complete_line(&held, got == 0 && closed) {
                let line = &held[..line_len];
                let line_start = held_start;
                let line_end = held_start + consume as u64;
                if !line.iter().all(u8::is_ascii_whitespace) {
                    let parsed = row(line)?;
                    if let Some(seq) = entry_seq(&parsed) {
                        return Ok(Some(ProbedLine {
                            line_start,
                            line_end,
                            seq,
                            is_genesis: text(&parsed, "k") == Some("g"),
                            raw: line.to_vec(),
                        }));
                    }
                }
                held.drain(..consume);
                held_start = line_end;
            }
            if got == 0 {
                return Ok(None);
            }
        }
    }

    /// Inspect the last `FIND_ENTRY_TAIL_PROBE` bytes of file `i` to determine the tail `seq`
    /// (for O(1) rotated-segment skipping) and detect tail non-monotonicity.
    fn probe_last_seq(&mut self, i: usize, closed: bool, probe_chunk: usize) -> io::Result<TailProbe> {
        let file_len = self.files[i].stamp.len();
        let start = file_len.saturating_sub(FIND_ENTRY_TAIL_PROBE);
        let mut reader = self.reader(i, start, file_len)?;
        let step = probe_chunk.max(1);
        let mut buf = vec![0u8; step];
        let mut tail = Vec::with_capacity((file_len - start) as usize);
        loop {
            let got = reader.read(&mut buf)?;
            if got == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..got]);
        }
        let body = if start > 0 {
            let Some(nl) = tail.iter().position(|&b| b == b'\n') else {
                return Ok(TailProbe::Unknown);
            };
            &tail[nl + 1..]
        } else {
            &tail[..]
        };
        let complete = if closed {
            body
        } else {
            let Some(last_nl) = body.iter().rposition(|&b| b == b'\n') else {
                return Ok(TailProbe::Unknown);
            };
            &body[..last_nl]
        };
        let mut last_seq: Option<i64> = None;
        for line in complete.split(|&b| b == b'\n').filter(|l| !l.iter().all(u8::is_ascii_whitespace)) {
            let parsed = row(line)?;
            if let Some(seq) = entry_seq(&parsed) {
                if last_seq.is_some_and(|prev| seq < prev) {
                    return Ok(TailProbe::NonMonotonic);
                }
                last_seq = Some(seq);
            }
        }
        Ok(last_seq.map_or(TailProbe::Unknown, TailProbe::Last))
    }

    /// Scan complete lines starting at line boundary `start`, returning on the first match.
    /// When `monotonic_floor` is `Some(floor)`, stops early once `entry_seq > seq`, or reports
    /// `ScanOutcome::NonMonotonic` if a decreasing `seq` is encountered so the caller can fall back.
    fn scan_entry_from(
        &mut self,
        i: usize,
        start: u64,
        seq: i64,
        closed: bool,
        monotonic_floor: Option<i64>,
        chunk: usize,
    ) -> io::Result<ScanOutcome> {
        let file_len = self.files[i].stamp.len();
        let mut reader = self.reader(i, start, file_len)?;
        let step = chunk.max(1);
        let mut buf = vec![0u8; step];
        let mut held = Vec::new();
        let mut prev_seq = monotonic_floor;
        loop {
            let got = reader.read(&mut buf)?;
            if got > 0 {
                held.extend_from_slice(&buf[..got]);
            }
            let end = if got == 0 && closed {
                held.len()
            } else {
                held.iter().rposition(|&b| b == b'\n').map_or(0, |idx| idx + 1)
            };
            for line in held[..end].split(|&b| b == b'\n').filter(|l| !l.iter().all(u8::is_ascii_whitespace)) {
                let parsed = row(line)?;
                if entry_matches(&parsed, seq) {
                    let doc: serde_json::Value = serde_json::from_slice(line)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    return Ok(ScanOutcome::Found(doc));
                }
                if monotonic_floor.is_some() {
                    if let Some(row_seq) = entry_seq(&parsed) {
                        if prev_seq.is_some_and(|p| row_seq < p) {
                            return Ok(ScanOutcome::NonMonotonic);
                        }
                        prev_seq = Some(row_seq);
                        if row_seq > seq {
                            return Ok(ScanOutcome::NotFound);
                        }
                    }
                }
            }
            held.drain(..end);
            if got == 0 {
                return Ok(ScanOutcome::NotFound);
            }
        }
    }

    fn closed(&self, i: usize) -> bool {
        // Keep the core's handling of the last listed file, even when the open log is absent.
        i + 1 < self.files.len()
    }
}

const FIND_ENTRY_PROBE_CHUNK: usize = 16 << 10;
const FIND_ENTRY_LINEAR_WINDOW: u64 = 64 << 10;
const FIND_ENTRY_TAIL_PROBE: u64 = 32 << 10;

struct ProbedLine {
    line_start: u64,
    line_end: u64,
    seq: i64,
    is_genesis: bool,
    raw: Vec<u8>,
}

impl ProbedLine {
    fn matches(&self, target: i64) -> bool {
        self.seq == target || (target == 0 && self.is_genesis)
    }
}

enum TailProbe {
    Last(i64),
    Unknown,
    NonMonotonic,
}

enum ScanOutcome {
    Found(serde_json::Value),
    NotFound,
    NonMonotonic,
}

fn entry_seq(parsed: &PyJson) -> Option<i64> {
    int(parsed.get("seq")).or_else(|| (text(parsed, "k") == Some("g")).then_some(0))
}

fn entry_matches(parsed: &PyJson, seq: i64) -> bool {
    int(parsed.get("seq")) == Some(seq) || (seq == 0 && text(parsed, "k") == Some("g"))
}

fn next_complete_line(held: &[u8], at_closed_eof: bool) -> Option<(usize, usize)> {
    if let Some(nl) = held.iter().position(|&b| b == b'\n') {
        Some((nl, nl + 1))
    } else if at_closed_eof && !held.is_empty() {
        Some((held.len(), held.len()))
    } else {
        None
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
    use_writer_proof: bool,
    box_pk: Option<Vec<u8>>,
    witness_pk: Option<Vec<u8>>,
    fed: Vec<Fed>,
    rows_fed: u64,
    genesis: Option<PyJson>,
    genesis_fp: Option<[u8; 32]>,
    entry_fps: Vec<[u8; 32]>,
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
            use_writer_proof: true,
            box_pk: None,
            witness_pk: None,
            fed: Vec::new(),
            rows_fed: 0,
            genesis: None,
            genesis_fp: None,
            entry_fps: Vec::new(),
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

    /// Disable in-process writer-backed append proofs (`status --audit` verifies strictly from disk).
    pub(super) fn without_writer_proof(mut self) -> Checker {
        self.use_writer_proof = false;
        self
    }

    fn reset(&mut self) {
        let (cold, verified, read) = (self.cold + u64::from(!self.fed.is_empty()), self.verified, self.read_bytes);
        let use_writer_proof = self.use_writer_proof;
        let (box_pk, witness_pk, between) = (self.box_pk.take(), self.witness_pk.take(), self.between.take());
        *self = Checker::new(&self.path, self.param, self.threads).with_budget(self.budget);
        self.use_writer_proof = use_writer_proof;
        (self.cold, self.verified, self.read_bytes, self.box_pk, self.witness_pk, self.between) = (cold, verified, read, box_pk, witness_pk, between);
    }

    /// Look up the verified 32-byte fingerprint of entry `seq` (0 = genesis, `rotated + 1..=last` contiguous).
    fn fp_at(&self, seq: i64) -> Option<&[u8; 32]> {
        if let Some(base) = self.rotated.checked_add(1) {
            if let Some(off) = seq.checked_sub(base) {
                if let Ok(idx) = usize::try_from(off) {
                    if let Some(fp) = self.entry_fps.get(idx) {
                        return Some(fp);
                    }
                }
            }
        }
        if seq == 0 {
            self.genesis_fp.as_ref()
        } else {
            None
        }
    }

    /// What the state holds in memory, for the checker cache's budget and heap census.
    pub fn bytes(&self) -> u64 {
        let fps_b = self.entry_fps.capacity().saturating_mul(std::mem::size_of::<[u8; 32]>());
        let heads_b = self.heads.capacity().saturating_mul(std::mem::size_of::<Head>() + 48);
        let wrows_b = self.wrows.capacity().saturating_mul(160);
        let fed_b = self.fed.capacity().saturating_mul(512);
        (fps_b + heads_b + wrows_b + fed_b + std::mem::size_of::<Self>()) as u64
    }

    /// Count of judged witness rows cached inside `Checker::wrows` (its heap bytes are already counted in [`Self::bytes`]).
    pub(super) fn wrows_len(&self) -> usize {
        self.wrows.len()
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
        // Check even on a failed feed: a short or unparsable read during a change is not a verdict.
        let outcome = match (target.stability(), result) {
            (Ok(Stability::Exact), Ok(report)) => Ok(report),
            (Ok(Stability::TailGrew(tail_now)), Ok(report)) => self.prove_tail_growth(target, report, tail_now),
            (Err(err), _) => {
                if mutated {
                    self.reset(); // a failed feed may have applied rows without advancing a cursor
                }
                Err(err)
            }
            (Ok(Stability::TailGrew(_)), Err(err)) => {
                if mutated {
                    self.reset();
                }
                Err(if err.get_ref().is_some_and(|e| e.is::<Unproved>()) { err } else { moved_error() })
            }
            (Ok(Stability::Exact), Err(err)) => {
                if mutated {
                    self.reset();
                }
                Err(err)
            }
        };
        self.read_bytes += target.read;
        match outcome {
            Ok(report) => Ok(report),
            Err(err) => unknown(&err).ok_or(err),
        }
    }

    /// When only the open tail file grew past its opened length during `refresh_rows`, keep the
    /// checked state and verdict only after proving that `0..fed.done` on the same file is non-empty
    /// and either the in-process writer (`notary_chain`) proved an unbroken append-only chain across
    /// `fed.stamp -> tail_now`, or its bytes still hash to `fed.run` under the remaining byte budget.
    fn prove_tail_growth(&mut self, target: &mut Snapshot, report: Report, tail_now: Metadata) -> io::Result<Report> {
        let last = target.files.len() - 1;
        let Some(fed) = self.fed.get(last) else {
            self.reset();
            return Err(moved_error());
        };
        if fed.done == 0 {
            self.reset();
            return Err(moved_error());
        }
        let done = fed.done;
        if self.use_writer_proof && done == fed.stamp.len() {
            if let Some(gen) = fleetd_infra::notary_chain::prove_append_only(&fed.stamp, fed.writer_gen, &tail_now) {
                // Re-check file identity and closed-segment stamps, and confirm the current tail
                // stamp is still inside the exact same unbroken in-process append generation.
                match target.stability()? {
                    Stability::Exact => {
                        self.fed[last].writer_gen = Some(gen);
                        return Ok(report);
                    }
                    Stability::TailGrew(after)
                        if fleetd_infra::notary_chain::prove_append_only(&fed.stamp, Some(gen), &after) == Some(gen) =>
                    {
                        self.fed[last].writer_gen = Some(gen);
                        return Ok(report);
                    }
                    Stability::TailGrew(_) => {}
                }
            }
        }
        let expected = fed.run.hex();
        if done > target.left {
            // `self.fed` is complete and consistent up to `done` with its SHA-256 (`fed.run`), so
            // keep it for the next call instead of resetting; this call cannot re-prove within budget.
            return Err(io::Error::other(Unproved::Budget));
        }
        let run = match target.hash_prefix(last, done) {
            Ok(run) => run,
            Err(err) => {
                self.reset();
                return Err(err);
            }
        };
        if run.hex() != expected {
            // An already-checked byte inside `0..done` changed during the read alongside growth at
            // the end: discard cached state and fail closed so the next read runs a full check.
            self.reset();
            return Err(moved_error());
        }
        // Re-check file identity and closed-segment stamps after the prefix hash so a concurrent
        // replacement, truncation, or closed-segment change cannot slip past the proof.
        match target.stability()? {
            Stability::Exact | Stability::TailGrew(_) => Ok(report),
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
        let mut proven_gens: Vec<Option<u64>> = vec![None; target.files.len()];
        if !recut && self.use_writer_proof {
            for (i, old) in self.fed.iter().enumerate() {
                if !same_stamp(&old.stamp, &target.files[i].stamp) && old.done == old.stamp.len() {
                    proven_gens[i] = fleetd_infra::notary_chain::prove_append_only(
                        &old.stamp,
                        old.writer_gen,
                        &target.files[i].stamp,
                    );
                }
            }
        }
        let need = if recut {
            target.files.iter().fold(0u64, |acc, f| acc.saturating_add(f.stamp.len()))
        } else {
            target.files.iter().enumerate().fold(0u64, |acc, (i, file)| {
                let bytes = match self.fed.get(i) {
                    Some(old) if old.closed == target.closed(i) && same_stamp(&old.stamp, &file.stamp) => 0,
                    Some(old) if same_stamp(&old.stamp, &file.stamp) || proven_gens[i].is_some() => {
                        file.stamp.len().saturating_sub(old.done)
                    }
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
                if !same_stamp(&old.stamp, &target.files[i].stamp) && proven_gens[i].is_none() {
                    let run = target.hash_prefix(i, old.done)?;
                    if run.hex() != old.run.hex() {
                        recut = true;
                        break;
                    }
                }
            }
        }
        if recut {
            self.reset();
            proven_gens.fill(None);
            let recut_need = target.files.iter().fold(0u64, |acc, f| acc.saturating_add(f.stamp.len()));
            if recut_need > target.left {
                return Err(io::Error::other(Unproved::Budget));
            }
        }
        let mut moved = false;
        for i in 0..target.files.len() {
            let stamp = target.files[i].stamp.clone();
            let closed = target.closed(i);
            let old = self.fed.get(i);
            if old.is_some_and(|f| f.closed == closed && same_stamp(&f.stamp, &stamp)) {
                if self.use_writer_proof && self.fed[i].writer_gen.is_none() {
                    self.fed[i].writer_gen = fleetd_infra::notary_chain::current_append_gen(&stamp);
                }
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
            let writer_gen = if self.use_writer_proof {
                proven_gens[i].or_else(|| fleetd_infra::notary_chain::current_append_gen(&stamp))
            } else {
                None
            };
            let fed = Fed { stamp, done, run, closed, writer_gen };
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
                self.genesis_fp = Some(fp);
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
                    self.entry_fps.push(fp);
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
            } else if self.fp_at(h.seq).map(|f| &f[..]) != h.fp.as_deref() {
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
            } else if self.fp_at(*seq).map(|f| &f[..]) != fp.as_deref() {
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

    #[test]
    fn find_entry_reads_bounded_bytes_on_large_log_and_preserves_order() {
        use std::io::Write;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("notary-find-entry-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let log = base.join("notary.jsonl");
        let pad = "x".repeat(2000);
        {
            let mut f = std::io::BufWriter::new(File::create(&log).unwrap());
            writeln!(f, "{}", serde_json::json!({"k": "g", "seq": 0, "log": "l1", "pk": "00", "t": 1.0})).unwrap();
            writeln!(f, "{}", serde_json::json!({"k": "h", "seq": 0, "log": "l1", "fp": "00", "t": 1.0, "sig": "AA=="})).unwrap();
            for seq in 1..=4200i64 {
                if seq == 2500 {
                    continue; // deliberate gap to test missing mid-file seq
                }
                let row = serde_json::json!({
                    "k": "e",
                    "seq": seq,
                    "t": seq as f64,
                    "prev": "00",
                    "body": {"tool": "Bash", "input": format!("{pad}-{seq}")}
                });
                writeln!(f, "{row}").unwrap();
                if seq % 100 == 0 {
                    let head = serde_json::json!({"k": "h", "seq": seq, "log": "l1", "fp": "00", "t": seq as f64 + 0.5, "sig": "AA=="});
                    writeln!(f, "{head}").unwrap();
                }
            }
            // Incomplete trailing line on open file must be ignored.
            write!(f, "{}", serde_json::json!({"k": "e", "seq": 4201, "t": 4201.0, "body": {"tool": "Read"}})).unwrap();
            f.flush().unwrap();
        }
        let file_len = std::fs::metadata(&log).unwrap().len();
        assert!(file_len > 8 * 1024 * 1024, "fixture must exceed 8 MiB (got {file_len})");

        let prod_chunk = 8 << 20; // production notary.read_chunk_bytes
        let max_allowed_read = 512 * 1024u64;

        // Present entries (genesis, early, mid, head-shared, near-EOF) must return exact first matching row in bounded I/O.
        for (seq, want_k) in [(0, "g"), (1, "e"), (100, "e"), (2000, "e"), (4199, "e"), (4200, "e")] {
            let mut snap = Snapshot::open(&log, Some(256 << 20)).unwrap();
            let got = snap.find_entry(seq, prod_chunk).unwrap().expect("expected entry");
            assert_eq!(got["k"].as_str(), Some(want_k), "seq {seq} must return first row kind {want_k}: {got}");
            assert_eq!(got["seq"].as_i64(), Some(seq), "seq mismatch: {got}");
            assert!(
                snap.read <= max_allowed_read,
                "seq {seq} read {} bytes on {file_len}-byte log (limit {max_allowed_read})",
                snap.read
            );
        }

        // Missing entries (gap, past-EOF, incomplete trailing line) must return None in bounded I/O.
        for missing in [2500, 4201, 99999] {
            let mut snap = Snapshot::open(&log, Some(256 << 20)).unwrap();
            let got = snap.find_entry(missing, prod_chunk).unwrap();
            assert!(got.is_none(), "missing seq {missing} must return None: {got:?}");
            assert!(
                snap.read <= max_allowed_read,
                "missing seq {missing} read {} bytes on {file_len}-byte log (limit {max_allowed_read})",
                snap.read
            );
        }

        // Tiny budget still fails closed with Unproved::Budget.
        let mut tight = Snapshot::open(&log, Some(32)).unwrap();
        let err = tight.find_entry(2000, prod_chunk).unwrap_err();
        assert!(unknown(&err).is_some(), "tiny budget must fail closed with Unproved::Budget: {err}");

        // Rotated closed segment + open log: lookup in open log skips closed segment; lookup in closed segment skips open log.
        let rot_dir = base.join("rotated");
        std::fs::create_dir_all(&rot_dir).unwrap();
        let seg = rot_dir.join("notary.jsonl.1-1500");
        let open_log = rot_dir.join("notary.jsonl");
        {
            let mut f = std::io::BufWriter::new(File::create(&seg).unwrap());
            writeln!(f, "{}", serde_json::json!({"k": "g", "seq": 0, "log": "l2", "pk": "00", "t": 1.0})).unwrap();
            for seq in 1..=1500i64 {
                writeln!(f, "{}", serde_json::json!({"k": "e", "seq": seq, "t": seq as f64, "body": {"input": format!("{pad}-{seq}")}})).unwrap();
            }
            f.flush().unwrap();
        }
        {
            let mut f = std::io::BufWriter::new(File::create(&open_log).unwrap());
            writeln!(f, "{}", serde_json::json!({"k": "g", "log": "l2", "pk": "00", "prev": "aa", "t": 1501.0})).unwrap();
            for seq in 1501..=3500i64 {
                writeln!(f, "{}", serde_json::json!({"k": "e", "seq": seq, "t": seq as f64, "body": {"input": format!("{pad}-{seq}")}})).unwrap();
            }
            f.flush().unwrap();
        }
        for target_seq in [700i64, 2800i64] {
            let mut snap = Snapshot::open(&open_log, Some(256 << 20)).unwrap();
            let got = snap.find_entry(target_seq, prod_chunk).unwrap().expect("rotated lookup");
            assert_eq!(got["seq"].as_i64(), Some(target_seq));
            assert!(
                snap.read <= max_allowed_read,
                "rotated lookup seq {target_seq} read {} bytes (limit {max_allowed_read})",
                snap.read
            );
        }

        // Non-monotonic (tampered/out-of-order) log falls back to linear scan and still finds seq.
        let weird = base.join("weird.jsonl");
        {
            let mut f = std::io::BufWriter::new(File::create(&weird).unwrap());
            writeln!(f, "{}", serde_json::json!({"k": "e", "seq": 500, "t": 1.0, "body": {"input": &pad}})).unwrap();
            for s in 1..=60i64 {
                writeln!(f, "{}", serde_json::json!({"k": "e", "seq": 500 + s, "t": 2.0, "body": {"input": &pad}})).unwrap();
            }
            writeln!(f, "{}", serde_json::json!({"k": "e", "seq": 100, "t": 3.0, "body": {"input": "found-out-of-order"}})).unwrap();
            writeln!(f, "{}", serde_json::json!({"k": "e", "seq": 400, "t": 4.0, "body": {"input": &pad}})).unwrap();
            f.flush().unwrap();
        }
        let mut snap = Snapshot::open(&weird, Some(256 << 20)).unwrap();
        let got = snap.find_entry(100, prod_chunk).unwrap().expect("non-monotonic fallback must find seq 100");
        assert_eq!(got["body"]["input"].as_str(), Some("found-out-of-order"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
