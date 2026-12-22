//! A declared native trunk-source change gives us a pinned tip. The explicitly adopted predecessor
//! cache is updated first, for every tip, without another network read. Its acknowledged cursor and
//! the one room summary are separate: settle, classify, save pending, post by key, then acknowledge.
//! Only a complete destination-bound scripts/land RESULT can prove LANDED. No RESULT is UNKNOWN.
//! Scoped queue files, retained results and break-glass grants are outside the driver-log-only port.

mod handoff;

use super::{Conf, Held, Where, SOURCE};
use crate::land::ports::RoomPost;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::{epoch_ts, Zone};
use handoff::{sweep_key, Git, Handoff, VerifiedIdle};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::Mounter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub const MAIN_STEPS: &str = "timer:kernel:sub:main-steps";
const ROOM: &str = "fleet-main";

/// Each `main_watch.*` setting's shipped default (fleetd-store shipped_fleet.json), read by `Conf::read`.
pub mod defaults {
    pub const ENABLED: bool = true;
    pub const LAND_QUEUES: &[&str] = &["~/.local/state/current-land"];
    /// Shipped default: empty; an estate subscribes specific seats to path globs in `main_watch.seat_paths`.
    pub const SEAT_PATHS: &[&str] = &[];
    pub const SETTLE_S: f64 = 60.0;
    pub const RETRY_S: f64 = 300.0;
    pub const MAX_STEPS: f64 = 500.0;
    pub const MAX_DETAILS: f64 = 12.0;
    pub const LOG_SLACK_S: f64 = 3600.0;
    pub const LOG_FILE_BYTES: f64 = 67_108_864.0;
    pub const LOG_SCAN_BYTES: f64 = 268_435_456.0;
}
/// A driver transcript's header: at most this many `land: ` note lines before its `land: driver N for DEST` line.
const HEADER_LINES: usize = 16;
const HEADER_LINE_BYTES: u64 = 4096;
/// Bounds on one queue's log directory: entries listed, transcripts read.
const LOG_DIR_ENTRIES: usize = 1 << 16;
const LOG_SCAN_ENTRIES: usize = 4096;
/// The body a seat is told: the lead line and the sweep's JSON, cut to this many bytes.
const BODY_BYTES: usize = 8192;
const MAX_PATHS: usize = 8;
const MAX_TEXT_CHARS: usize = 160;

/// One main step: the commit, main's parent, and the other parents it merged (one for a land's --no-ff merge).
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub commit: String,
    pub main: String,
    pub merged: Vec<String>,
}

fn bound(conf: &Conf) -> Duration {
    Duration::from_secs(conf.git_timeout_s.clamp(1, 300))
}

fn git(repo: &Path, args: &[&str], conf: &Conf) -> crate::land::git::Ran {
    Git::new(bound(conf), None).evidence(repo, args)
}

fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Main's own steps from `cursor` to `tip`, oldest first (the example-project script's `Cache.mainline`): main's parent is the first
/// parent that holds the cursor, except that a merge whose other parent IS the cursor merged main into another branch, so
/// main's parent is the cursor and the branch is the step's merged material.
pub fn mainline(repo: &Path, cursor: &str, tip: &str, max_steps: usize, conf: &Conf) -> Result<Vec<Step>, String> {
    let max_ancestry = max_steps.saturating_mul(20);
    let count = format!("--max-count={}", max_ancestry + 1);
    let not = format!("^{cursor}");
    let got = git(repo, &["rev-list", "--ancestry-path", "--parents", &count, tip, &not], conf);
    if !got.ok() {
        return Err(format!("git rev-list {}..{} failed: {}", &cursor[..12.min(cursor.len())], &tip[..12.min(tip.len())], got.said(200)));
    }
    let rows: Vec<Vec<String>> = got.out.lines().map(|l| l.split_whitespace().map(str::to_owned).collect()).filter(|r: &Vec<String>| !r.is_empty()).collect();
    if rows.len() > max_ancestry {
        return Err(format!("more than {max_ancestry} commits descend from the cursor; main_watch.max_steps bounds a sweep"));
    }
    let held: BTreeMap<&str, &[String]> = rows.iter().map(|r| (r[0].as_str(), &r[1..])).collect();
    let mut steps = Vec::new();
    let mut commit = tip.to_owned();
    while commit != cursor {
        let parents: &[String] = held.get(commit.as_str()).copied().unwrap_or(&[]);
        let main = if parents.iter().skip(1).any(|p| p == cursor) && parents.first().map(String::as_str) != Some(cursor) {
            Some(cursor.to_owned())
        } else {
            parents.iter().find(|p| p.as_str() == cursor || held.contains_key(p.as_str())).cloned()
        };
        let Some(main) = main else {
            return Err("first-parent history loss or a non-fast-forward; the cursor stays".into());
        };
        if steps.len() == max_steps {
            return Err(format!("more than {max_steps} unseen main steps (main_watch.max_steps)"));
        }
        steps.push(Step { commit: commit.clone(), main: main.clone(), merged: parents.iter().filter(|p| **p != main).cloned().collect() });
        commit = main;
    }
    steps.reverse();
    Ok(steps)
}

/// This process's effective uid and (on Linux) effective gid.
fn me() -> (u32, Option<u32>) {
    let uid = fleetd_infra::peer::effective_uid();
    #[cfg(target_os = "linux")]
    let gid = fs::metadata("/proc/self").ok().map(|m| m.gid());
    #[cfg(not(target_os = "linux"))]
    let gid = None;
    (uid, gid)
}

/// Owned by this user and writable by no other user but this user's own group (scripts/land makes its queue under umask
/// 002): a member of that group could forge a line, a foreign group or the world cannot.
fn only_we_write(m: &fs::Metadata, me: (u32, Option<u32>)) -> bool {
    m.uid() == me.0 && m.mode() & 0o002 == 0 && (m.mode() & 0o020 == 0 || me.1.is_some_and(|g| m.gid() == g))
}

/// scripts/land's transcript names: `driver.<ticket>.<pid>.log`, `driver.pinned.<12 hex>.<pid>.log`, `driver.recovery.<pid>.log`.
pub fn driver_log_name(name: &str) -> bool {
    let Some(mid) = name.strip_prefix("driver.").and_then(|r| r.strip_suffix(".log")) else { return false };
    let Some((what, pid)) = mid.rsplit_once('.') else { return false };
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let ticket = {
        let parts: Vec<&str> = what.split('-').collect();
        parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    let pinned = what.strip_prefix("pinned.").is_some_and(|h| h.len() == 12 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    ticket || pinned || what == "recovery"
}

/// A checkout may gain or lose GitHub's optional `.git` without changing repositories.
/// Only plain HTTPS URLs have this alias. Never normalize a local path, user, port or query.
fn github_alternate(url: &str) -> Option<String> {
    let path = url.strip_prefix("https://github.com/")?;
    let slug = crate::commitguard::hostpath::github_slug(url)?;
    if slug.ends_with(".git") { return None; }
    if path == slug {
        Some(format!("{url}.git"))
    } else {
        url.strip_suffix(".git").map(str::to_owned)
    }
}

/// The destinations a driver header may name for this checkout's push remote: its URL, and GitHub's canonical form.
pub fn destinations(url: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if Path::new(url).is_absolute() {
        if let Ok((path, meta)) = Path::new(url).canonicalize().and_then(|path| path.metadata().map(|meta| (path, meta))) {
            out.insert(format!("{}#{}:{}", path.display(), meta.dev(), meta.ino()));
        }
        return out;
    }
    let url = url.trim();
    if url.is_empty() {
        return out;
    }
    out.insert(url.to_owned());
    out.extend(github_alternate(url));
    if let Some(rest) = url.strip_prefix("https://") {
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        if host.eq_ignore_ascii_case("github.com") {
            let path = path.trim_end_matches('/');
            out.insert(format!("https://github.com/{}", path.strip_suffix(".git").unwrap_or(path)));
        }
    }
    out
}

/// `land: RESULT pushed <tip> <head>` (optionally followed by `; ...`).
pub fn pushed_line(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("land: RESULT pushed ")?;
    let (pair, tail) = match rest.split_once(';') {
        Some((p, t)) => (p, Some(t)),
        None => (rest, None),
    };
    if tail.is_some_and(|t| !t.starts_with(' ')) {
        return None;
    }
    let mut it = pair.split(' ');
    let (tip, head) = (it.next()?, it.next()?);
    if it.next().is_some() || tip.len() != 40 || head.len() != 40 || !is_oid(tip) || !is_oid(head) {
        return None;
    }
    Some((tip.to_owned(), head.to_owned()))
}

/// Bounds on the incremental land driver transcript cache (`TRANSCRIPT_CACHE`).
const TRANSCRIPT_CACHE_MAX_ENTRIES: usize = 512;
/// Trailing bytes before `offset` verified on incremental appends to catch in-place rewrites on the same inode.
const TRANSCRIPT_MARK_BYTES: usize = 64;
/// Racy-clean settle window (2 s): stats younger than this re-verify before skipping disk reads.
const TRANSCRIPT_RACY_NS: i128 = 2_000_000_000;
/// SI invariant: nanoseconds per second for converting POSIX `(sec, nsec)` metadata to `i128` timestamps.
const NANOS_PER_SEC: i128 = 1_000_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
enum HeaderState {
    /// Incomplete header (EOF before a non-header line and < HEADER_LINES): re-check when file grows.
    Pending,
    /// Permanently invalid header (non-header line or HEADER_LINES reached with no `land: driver`).
    Invalid,
    /// Valid header naming `dest`, ending at byte offset `pos`.
    Dest { dest: String, pos: u64 },
}

#[derive(Clone)]
struct TranscriptEntry {
    tick: u64,
    dev: u64,
    ino: u64,
    last_size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    header: HeaderState,
    /// Earliest byte offset covered by `pushes` (`None` if body has not been scanned yet).
    covered_from: Option<u64>,
    /// Byte offset right after the last complete `\n`-terminated line consumed (always a line boundary).
    offset: u64,
    /// Exact `min(offset, TRANSCRIPT_MARK_BYTES)` bytes ending at `offset`.
    tail_mark: Vec<u8>,
    /// Parsed `(line_start_offset, admitted_tip, train_head)` in `[covered_from, offset)`.
    pushes: Vec<(u64, String, String)>,
}

#[derive(Default)]
struct TranscriptCache {
    tick: u64,
    entries: BTreeMap<PathBuf, TranscriptEntry>,
}

impl TranscriptCache {
    fn get_cloned(&mut self, path: &Path) -> Option<TranscriptEntry> {
        let entry = self.entries.get_mut(path)?;
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        Some(entry.clone())
    }

    fn put(&mut self, path: PathBuf, mut entry: TranscriptEntry) {
        if !self.entries.contains_key(&path) {
            while self.entries.len() >= TRANSCRIPT_CACHE_MAX_ENTRIES {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, e)| e.tick)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        self.entries.insert(path, entry);
    }
}

static TRANSCRIPT_CACHE: OnceLock<Mutex<TranscriptCache>> = OnceLock::new();

fn transcript_cache() -> &'static Mutex<TranscriptCache> {
    TRANSCRIPT_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "gates.mainsteps.transcript_cache",
                "watch/mainsteps.rs:TRANSCRIPT_CACHE",
                "bounded incremental land driver transcript cursor cache",
            )
            .bound(TRANSCRIPT_CACHE_MAX_ENTRIES);
            let Some(cache) = TRANSCRIPT_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(cache, |r, c| {
                let bytes: u64 = c
                    .entries
                    .iter()
                    .map(|(p, e)| {
                        160 + p.as_os_str().len() as u64
                            + e.tail_mark.capacity() as u64
                            + (e.pushes.capacity() as u64) * 128
                    })
                    .sum();
                r.entries(c.entries.len()).bytes(bytes).estimate()
            })])
        });
        Mutex::new(TranscriptCache::default())
    })
}

fn meta_times(m: &fs::Metadata) -> (i128, i128, bool) {
    let mtime_ns = i128::from(m.mtime()) * NANOS_PER_SEC + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * NANOS_PER_SEC + i128::from(m.ctime_nsec());
    let now_ns = fleetd_infra::time::unix_now_ns();
    let settled = now_ns.is_some_and(|now| now - mtime_ns.max(ctime_ns) >= TRANSCRIPT_RACY_NS);
    (mtime_ns, ctime_ns, settled)
}

fn parse_transcript_header(file: &mut File) -> (HeaderState, u64) {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return (HeaderState::Pending, 0);
    }
    let mut r = BufReader::new(file);
    let mut pos = 0u64;
    for _ in 0..HEADER_LINES {
        let mut line = String::new();
        let n = (&mut r).take(HEADER_LINE_BYTES).read_line(&mut line).unwrap_or(0);
        if n == 0 {
            return (HeaderState::Pending, pos);
        }
        pos += n as u64;
        let dest = line
            .strip_prefix("land: driver ")
            .and_then(|t| t.strip_suffix('\n'))
            .and_then(|t| {
                let (num, d) = t.split_once(" for ")?;
                (!num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())).then(|| d.to_owned())
            });
        if let Some(dest) = dest {
            return (HeaderState::Dest { dest, pos }, pos);
        }
        if !line.ends_with('\n') {
            let state = if (n as u64) >= HEADER_LINE_BYTES {
                HeaderState::Invalid
            } else {
                HeaderState::Pending
            };
            return (state, pos);
        }
        if !(line.starts_with("land: ") || line.starts_with("land-lock-adopt: ")) {
            return (HeaderState::Invalid, pos);
        }
    }
    (HeaderState::Invalid, pos)
}

fn read_mark(file: &mut File, at: u64) -> Option<(Vec<u8>, u64)> {
    let len = at.min(TRANSCRIPT_MARK_BYTES as u64);
    if len == 0 {
        return Some((Vec::new(), 0));
    }
    file.seek(SeekFrom::Start(at - len)).ok()?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).ok()?;
    Some((buf, len))
}

/// Parse complete `\n`-terminated `RESULT pushed` lines from `data` (starting at file offset `base_offset`).
/// When `skip_first` is true, the first `\n`-terminated segment (tail of a partial line) is skipped.
/// Returns `(parsed_pushes, consumed_bytes)` where `consumed_bytes` is right after the last `\n` (0 if none).
fn parse_complete_lines(
    data: &[u8],
    base_offset: u64,
    skip_first: bool,
) -> (Vec<(u64, String, String)>, usize) {
    const PUSH_PREFIX: &[u8] = b"land: RESULT pushed ";
    let Some(last_nl) = data.iter().rposition(|&b| b == b'\n') else {
        return (Vec::new(), 0);
    };
    let consumed = last_nl + 1;
    let mut start = 0usize;
    if skip_first {
        let Some(first_nl) = data[..consumed].iter().position(|&b| b == b'\n') else {
            return (Vec::new(), 0);
        };
        start = first_nl + 1;
    }
    let mut pushes = Vec::new();
    while start < consumed {
        let rel_nl = data[start..consumed]
            .iter()
            .position(|&b| b == b'\n')
            .unwrap_or(consumed - start);
        let line_bytes = &data[start..start + rel_nl];
        if line_bytes.starts_with(PUSH_PREFIX) {
            let line = String::from_utf8_lossy(line_bytes);
            if let Some((tip, head)) = pushed_line(&line) {
                pushes.push((base_offset + start as u64, tip, head));
            }
        }
        start += rel_nl + 1;
    }
    (pushes, consumed)
}

fn filter_pushes(pushes: &[(u64, String, String)], want_start: u64) -> Vec<(String, String)> {
    pushes
        .iter()
        .filter(|(line_start, _, _)| *line_start >= want_start)
        .map(|(_, tip, head)| (tip.clone(), head.clone()))
        .collect()
}

/// Read one transcript's `RESULT pushed` lines incrementally via `cache`: seeks to the previous line-boundary
/// offset on append-only logs (verifying the boundary mark to detect in-place rewrites) and resets cleanly on
/// inode change or truncation. Returns `(pushes, bytes_read)`.
fn read_transcript_cached(
    cache: &Mutex<TranscriptCache>,
    path: &Path,
    mut file: File,
    meta: &fs::Metadata,
    file_bytes: u64,
    dests: &BTreeSet<String>,
) -> (Vec<(String, String)>, u64) {
    let dev = meta.dev();
    let ino = meta.ino();
    let size = meta.len();
    let (mtime_ns, ctime_ns, settled) = meta_times(meta);
    let mut bytes_read = 0u64;

    let cached = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_cloned(path)
        .filter(|e| e.dev == dev && e.ino == ino && size >= e.last_size && size >= e.offset);

    if let Some(mut entry) = cached {
        let unchanged = size == entry.last_size && mtime_ns == entry.mtime_ns && ctime_ns == entry.ctime_ns;
        if settled && unchanged {
            match &entry.header {
                HeaderState::Pending | HeaderState::Invalid => return (Vec::new(), 0),
                HeaderState::Dest { dest, pos } => {
                    if !dests.contains(dest.as_str()) {
                        return (Vec::new(), 0);
                    }
                    let want_start = (*pos).max(size.saturating_sub(file_bytes));
                    if entry.covered_from.is_some_and(|from| from <= want_start) {
                        return (filter_pushes(&entry.pushes, want_start), 0);
                    }
                }
            }
        }
        // Incremental seek requires strict file growth (`size > last_size`), an exact newline-terminated
        // boundary offset, and an exact 64B tail-mark match; same-size in-place rewrites fall through to full re-read.
        if size > entry.last_size {
            if let HeaderState::Dest { dest, pos } = entry.header.clone() {
                let want_start = pos.max(size.saturating_sub(file_bytes));
                let expected_mark_len = (entry.offset as usize).min(TRANSCRIPT_MARK_BYTES);
                if dests.contains(dest.as_str())
                    && entry.covered_from.is_some_and(|from| from <= want_start)
                    && entry.offset > 0
                    && entry.offset >= want_start
                    && entry.tail_mark.len() == expected_mark_len
                    && entry.tail_mark.last() == Some(&b'\n')
                {
                    let mark_len = entry.tail_mark.len() as u64;
                    let read_from = entry.offset.saturating_sub(mark_len);
                    let want_len = (entry.offset - read_from).saturating_add(size - entry.offset);
                    let mut buf = Vec::new();
                    if file.seek(SeekFrom::Start(read_from)).is_ok()
                        && (&mut file).take(want_len).read_to_end(&mut buf).is_ok()
                    {
                        bytes_read += buf.len() as u64;
                        if buf.len() >= entry.tail_mark.len() && &buf[..entry.tail_mark.len()] == entry.tail_mark.as_slice() {
                            let delta = &buf[entry.tail_mark.len()..];
                            let (new_pushes, consumed) = parse_complete_lines(delta, entry.offset, false);
                            if consumed > 0 {
                                entry.pushes.extend(new_pushes);
                                entry.offset += consumed as u64;
                                let mark_end = entry.tail_mark.len() + consumed;
                                let mark_start = mark_end.saturating_sub(TRANSCRIPT_MARK_BYTES);
                                entry.tail_mark = buf[mark_start..mark_end].to_vec();
                            }
                            entry.pushes.retain(|(line_start, _, _)| *line_start >= want_start);
                            entry.covered_from = Some(want_start);
                            entry.last_size = size;
                            entry.mtime_ns = mtime_ns;
                            entry.ctime_ns = ctime_ns;
                            let out = filter_pushes(&entry.pushes, want_start);
                            cache
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .put(path.to_path_buf(), entry);
                            return (out, bytes_read);
                        }
                    }
                }
            }
        }
    }

    let (header, header_bytes) = parse_transcript_header(&mut file);
    bytes_read += header_bytes;
    let HeaderState::Dest { ref dest, pos } = header else {
        cache.lock().unwrap_or_else(|e| e.into_inner()).put(
            path.to_path_buf(),
            TranscriptEntry {
                tick: 0,
                dev,
                ino,
                last_size: size,
                mtime_ns,
                ctime_ns,
                header,
                covered_from: None,
                offset: 0,
                tail_mark: Vec::new(),
                pushes: Vec::new(),
            },
        );
        return (Vec::new(), bytes_read);
    };
    if !dests.contains(dest.as_str()) {
        cache.lock().unwrap_or_else(|e| e.into_inner()).put(
            path.to_path_buf(),
            TranscriptEntry {
                tick: 0,
                dev,
                ino,
                last_size: size,
                mtime_ns,
                ctime_ns,
                header,
                covered_from: None,
                offset: pos,
                tail_mark: Vec::new(),
                pushes: Vec::new(),
            },
        );
        return (Vec::new(), bytes_read);
    }
    let want_start = pos.max(size.saturating_sub(file_bytes));
    let mut partial = false;
    if want_start > pos {
        let mut b = [0u8; 1];
        if file.seek(SeekFrom::Start(want_start - 1)).is_err() || file.read_exact(&mut b).is_err() {
            return (Vec::new(), bytes_read);
        }
        bytes_read += 1;
        partial = b[0] != b'\n';
    } else if file.seek(SeekFrom::Start(want_start)).is_err() {
        return (Vec::new(), bytes_read);
    }
    let mut data = Vec::new();
    if (&mut file).take(size.saturating_sub(want_start)).read_to_end(&mut data).is_err() {
        return (Vec::new(), bytes_read);
    }
    bytes_read += data.len() as u64;
    let (pushes, consumed) = parse_complete_lines(&data, want_start, partial);
    let (covered_from, offset, tail_mark) = if consumed > 0 {
        let new_offset = want_start + consumed as u64;
        let mark = if consumed >= TRANSCRIPT_MARK_BYTES {
            data[consumed - TRANSCRIPT_MARK_BYTES..consumed].to_vec()
        } else {
            read_mark(&mut file, new_offset)
                .map(|(m, n)| {
                    bytes_read += n;
                    m
                })
                .unwrap_or_default()
        };
        (Some(want_start), new_offset, mark)
    } else if !partial {
        let mark = read_mark(&mut file, want_start)
            .map(|(m, n)| {
                bytes_read += n;
                m
            })
            .unwrap_or_default();
        (Some(want_start), want_start, mark)
    } else {
        (None, pos, Vec::new())
    };
    if size >= fleetd_infra::fs::COLD_FADVISE_BYTES {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    let out = filter_pushes(&pushes, want_start);
    cache.lock().unwrap_or_else(|e| e.into_inner()).put(
        path.to_path_buf(),
        TranscriptEntry {
            tick: 0,
            dev,
            ino,
            last_size: size,
            mtime_ns,
            ctime_ns,
            header,
            covered_from,
            offset,
            tail_mark,
            pushes,
        },
    );
    (out, bytes_read)
}

/// Every (admitted tip, train head) a trusted driver transcript in `queues` names, from transcripts touched at or after
/// `since` (newest first, within `main_watch.log_scan_bytes`). Positive hints only: no file proves a step was not landed.
pub fn driver_pushes(queues: &[PathBuf], dests: &BTreeSet<String>, since: f64, file_bytes: u64, scan_bytes: u64) -> Vec<(String, String)> {
    let me = me();
    let cache = transcript_cache();
    let mut out = Vec::new();
    for queue in queues {
        let dir = queue.join("logs");
        let Ok(dm) = fs::symlink_metadata(&dir) else { continue };
        if !dm.is_dir() || !only_we_write(&dm, me) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        let mut recent = Vec::new();
        for (count, entry) in entries.flatten().enumerate() {
            if count >= LOG_DIR_ENTRIES {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !driver_log_name(&name) {
                continue;
            }
            let Ok(m) = entry.path().symlink_metadata() else { continue };
            if m.file_type().is_file() && (m.mtime() as f64) >= since {
                recent.push((m.mtime_nsec() + m.mtime() * 1_000_000_000, entry.path()));
            }
        }
        recent.sort_unstable();
        let mut budget = scan_bytes;
        for (_, path) in recent.into_iter().rev().take(LOG_SCAN_ENTRIES) {
            // fail-open-allow: unreadable proof proves nothing. Inspect the opened inode, not an earlier path stat.
            let Ok(file) = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().read(true), true) else { continue };
            let Ok(m) = file.metadata() else { continue };
            let read = m.len().min(file_bytes);
            if !m.file_type().is_file() || m.nlink() != 1 || !only_we_write(&m, me) || read == 0 || read > budget {
                continue;
            }
            budget -= read;
            let (pushes, _) = read_transcript_cached(cache, &path, file, &m, file_bytes, dests);
            out.extend(pushes);
        }
    }
    out
}

fn regen_subject(s: &str) -> bool {
    const HEAD: &str = "ledger: regenerated over the land train (";
    const TAIL: &str = "; scripts/land, .gitattributes land-regen)";
    s.len() > HEAD.len() + TAIL.len() && s.starts_with(HEAD) && s.ends_with(TAIL)
}

/// The steps with positive land evidence, each with its proof (the example-project script's `landed_steps`).
pub fn landed_steps(repo: &Path, steps: &[Step], evidence: &BTreeMap<String, BTreeSet<String>>, conf: &Conf) -> BTreeMap<String, Value> {
    let positions: BTreeMap<&str, usize> = steps.iter().enumerate().map(|(i, s)| (s.commit.as_str(), i)).collect();
    let mut barriers = vec![0usize];
    for s in steps {
        let last = *barriers.last().unwrap_or(&0);
        barriers.push(last + usize::from(s.merged.len() != 1));
    }
    let mut landed = BTreeMap::new();
    for (i, step) in steps.iter().enumerate() {
        let [admitted] = step.merged.as_slice() else { continue };
        let Some(heads) = evidence.get(admitted) else { continue };
        if heads.len() != 1 {
            continue; // conflicting delivery evidence is not a positive
        }
        let Some(head) = heads.iter().next() else { continue };
        let Some(&j) = positions.get(head.as_str()) else { continue };
        if j < i || barriers[j] != barriers[i] {
            continue;
        }
        let end = &steps[j];
        if end.merged.len() != 1 {
            let subject = git(repo, &["show", "-s", "--format=%s", head], conf);
            if !(end.merged.is_empty() && subject.ok() && regen_subject(subject.out.trim_end_matches('\n'))) {
                continue;
            }
        }
        // A merge would not make this step if main already held the admitted tip.
        let is_anc = fleetd_infra::revlist_cache::is_ancestor(repo, admitted, &step.main, || {
            let anc = git(repo, &["merge-base", "--is-ancestor", admitted, &step.main], conf);
            match anc.code {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err(()),
            }
        });
        if is_anc != Ok(false) {
            continue;
        }
        landed.insert(step.commit.clone(), json!({"admitted_tip": admitted, "train_head": head}));
    }
    landed
}

/// `fnmatch.fnmatchcase`: `*` any run (slashes included), `?` one character, `[...]` a set (`!` negates).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    fn set(p: &[char], c: char) -> Option<(bool, usize)> {
        let mut i = 1;
        let neg = p.get(i) == Some(&'!');
        if neg {
            i += 1;
        }
        let first = i;
        let mut hit = false;
        while i < p.len() && (p[i] != ']' || i == first) {
            if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                hit |= p[i] <= c && c <= p[i + 2];
                i += 3;
            } else {
                hit |= p[i] == c;
                i += 1;
            }
        }
        (i < p.len()).then_some((hit != neg, i + 1))
    }
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|k| go(&p[1..], &t[k..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some('[') => match (t.first(), set(p, t.first().copied().unwrap_or('\0'))) {
                (Some(_), Some((true, n))) => go(&p[n..], &t[1..]),
                (Some(c), None) => *c == '[' && go(&p[1..], &t[1..]),
                _ => false,
            },
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

/// The seats (in `main_watch.seat_paths` order) owning any of `paths`.
pub fn owners_of(paths: &[String], seat_paths: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (seat, g) in seat_paths {
        if !out.contains(seat) && paths.iter().any(|p| glob_match(g, p)) {
            out.push(seat.clone());
        }
    }
    out
}

/// A durable room post waiting for acknowledgement. Its text and key never change on retry.
#[derive(Clone, Debug, PartialEq)]
struct Pending {
    from: String,
    to: String,
    key: String,
    text: String,
}

fn object<const N: usize>(fields: [(&str, PyJson); N]) -> PyJson {
    PyJson::Object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect())
}

fn render(lead: &str, summary: &PyJson) -> String {
    format!("{lead}{}\n", pyjson::dumps_spaced(summary).replace('@', "\\u0040"))
}

fn pacific(at: i64) -> Result<String, String> {
    static LA: OnceLock<Option<Zone>> = OnceLock::new();
    let zone = LA.get_or_init(|| Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").ok())
        .as_ref().ok_or("main-steps: Pacific timezone data is unavailable")?;
    let local = at.checked_add(zone.offset_at(at)).ok_or("main-steps: commit time outside supported range")?;
    let iso = epoch_ts(local);
    let (date, clock) = iso.strip_suffix('Z').and_then(|s| s.split_once('T')).ok_or("main-steps: invalid commit time")?;
    Ok(format!("{date} {clock} {}", zone.abbr_at(at)))
}

fn sweep(repo: &Path, steps: &[Step], landed: &BTreeMap<String, Value>, cursor: &str, tip: &str, scope: &str, conf: &Conf) -> Result<(Pending, PyJson), String> {
    let mut changed = Vec::with_capacity(steps.len());
    for s in steps {
        let got = git(repo, &["diff-tree", "-r", "--no-commit-id", "--no-renames", "--name-only", "-z", &s.main, &s.commit], conf);
        if !got.ok() {
            return Err("main-steps: cannot read changed paths; cursor unchanged".into());
        }
        changed.push(got.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect::<Vec<String>>());
    }
    let owners: Vec<Vec<String>> = changed.iter().map(|p| owners_of(p, &conf.main_watch_seat_paths)).collect();
    let mut woken: Vec<String> = Vec::new();
    for (seat, _) in &conf.main_watch_seat_paths {
        let wakes = steps.iter().zip(&owners).any(|(s, o)| !landed.contains_key(&s.commit) && o.contains(seat));
        if wakes && !woken.contains(seat) {
            woken.push(seat.clone());
        }
    }
    let unknown = steps.len() - landed.len();
    let key = sweep_key(scope, cursor, tip);
    let lead = format!("{}origin/main: {} new main steps; {} LANDED, {unknown} UNKNOWN.\n",
        woken.iter().map(|s| format!("@{s} ")).collect::<String>(), steps.len(), landed.len());
    let val = |v: Value| PyJson::from(&v);
    let make = |rows: &[PyJson]| object([
        ("id", val(json!(key))), ("from", val(json!(cursor))), ("to", val(json!(tip))),
        ("counts", object([("LANDED", val(json!(landed.len()))), ("UNKNOWN", val(json!(unknown)))])),
        ("commits", PyJson::Array(rows.to_vec())), ("commits_omitted", val(json!(steps.len() - rows.len()))),
        ("room", val(json!(ROOM))), ("targets", val(json!(woken))), ("pusher_seat", PyJson::Null),
    ]);
    let detail_steps: Vec<&Step> = steps.iter().take(conf.main_watch_max_details).collect();
    let mut detail_meta: Vec<(String, String, i64)> = Vec::with_capacity(detail_steps.len());
    if !detail_steps.is_empty() {
        let mut show_args = Vec::with_capacity(3 + detail_steps.len());
        show_args.extend(["show", "-s", "--format=%x1e%H%x00%T%x00%an%x00%ct"]);
        show_args.extend(detail_steps.iter().map(|s| s.commit.as_str()));
        let info = git(repo, &show_args, conf);
        if !info.ok() {
            return Err("main-steps: cannot read commit details; cursor unchanged".into());
        }
        let records: Vec<&str> = info.out.split('\x1e').filter(|r| !r.is_empty()).collect();
        if records.len() != detail_steps.len() {
            return Err("main-steps: cannot read commit details; cursor unchanged".into());
        }
        for (rec, step) in records.into_iter().zip(&detail_steps) {
            let mut fields = rec.trim_end_matches('\n').split('\0');
            let (Some(oid), Some(tree), Some(author), Some(at_str), None) =
                (fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err("main-steps: cannot read commit details; cursor unchanged".into());
            };
            if oid != step.commit || !is_oid(tree) {
                return Err("main-steps: cannot read commit tree; cursor unchanged".into());
            }
            let at = at_str.parse::<i64>().map_err(|_| "main-steps: invalid committer time")?;
            detail_meta.push((tree.to_owned(), author.to_owned(), at));
        }
    }
    let mut rows = Vec::new();
    for (i, (s, (tree, author, at))) in detail_steps.iter().zip(detail_meta).enumerate() {
        let paths = &changed[i];
        let files: Vec<String> = paths.iter().take(MAX_PATHS).map(|p| p.chars().take(MAX_TEXT_CHARS).collect()).collect();
        let status = if landed.contains_key(&s.commit) { "LANDED" } else { "UNKNOWN" };
        let mut row = object([
            ("commit", val(json!(s.commit))), ("tree", val(json!(tree))), ("status", val(json!(status))),
            ("git_author", val(json!(author.chars().take(MAX_TEXT_CHARS).collect::<String>()))),
            ("git_author_truncated", val(json!(author.chars().count() > MAX_TEXT_CHARS))),
            ("git_committer_time_pacific", val(json!(pacific(at)?))), ("files", val(json!(files))),
            ("files_truncated", val(json!(paths.len() > MAX_PATHS || paths.iter().any(|p| p.chars().count() > MAX_TEXT_CHARS)))),
            ("owners", val(json!(owners[i]))),
        ]);
        if let Some(proof) = landed.get(&s.commit) {
            row.set("evidence", val(proof.clone()));
        }
        rows.push(row);
        if render(&lead, &make(&rows)).len() > BODY_BYTES {
            rows.pop();
        }
    }
    let summary = make(&rows);
    let text = render(&lead, &summary);
    if text.len() > BODY_BYTES {
        return Err("main-steps: configured mentions exceed the summary bound".into());
    }
    Ok((Pending { from: cursor.into(), to: tip.into(), key, text }, summary))
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|| PathBuf::from(p)),
        None => PathBuf::from(p),
    }
}

fn validate_owners(owners: &[(String, String)]) -> Result<(), String> {
    let mut per_seat = BTreeMap::new();
    for (seat, glob) in owners {
        if seat.len() > 64 || !seat.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            || !seat.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || glob.is_empty() || glob.chars().count() > MAX_TEXT_CHARS
        {
            return Err("main-steps: invalid seat name or path glob".into());
        }
        *per_seat.entry(seat).or_insert(0) += 1;
    }
    if per_seat.len() > 64 || per_seat.values().any(|n| *n > 64) {
        return Err("main-steps: too many configured seats or globs".into());
    }
    Ok(())
}

struct Sub {
    land: Held,
    conf: Conf,
    room: Option<Arc<dyn RoomPost>>,
    seen: Option<(String, f64)>,
    idle: Option<VerifiedIdle>,
    settling: Option<VerifiedIdle>,
}

impl Sub {
    fn deliver(&self, state: &mut Handoff, p: &Pending, ctx: &mut Ctx) -> Result<(), String> {
        let room = self.room.as_ref().ok_or("main-steps: no room door is bound")?;
        // A previous pending rename may have returned a directory sync error. Make it durable before delivery.
        state.sync_pending()?;
        room.post(ROOM, &p.text, &p.key).map_err(|_| "main-steps: room did not acknowledge the pending summary")?;
        state.acknowledge(p)?;
        ctx.emit("main.steps.told", &p.key, json!({"key": p.key, "to": p.to, "room": ROOM}));
        Ok(())
    }

    fn pass(&mut self, dir: &Path, w: &Where, tip: &str, now: f64, ctx: &mut Ctx) -> Result<Outcome, String> {
        let uid = fleetd_infra::peer::effective_uid();
        let source = crate::land::lander::common_gitdir(&w.repo).ok_or("main-steps: no measured git directory")?
            .canonicalize().map_err(|e| format!("main-steps: measured git directory: {e}"))?;
        if self
            .idle
            .as_ref()
            .is_some_and(|cached| Handoff::verify_idle(cached, dir, &source, &w.trunk_ref, tip, uid))
        {
            return Ok(Outcome::Unchanged);
        }
        if let Some((seen_tip, seen_at)) = &self.seen {
            let due = seen_at + self.conf.main_watch_settle_s;
            if seen_tip == tip
                && now < due
                && self
                    .settling
                    .as_ref()
                    .is_some_and(|cached| Handoff::verify_idle(cached, dir, &source, &w.trunk_ref, tip, uid))
            {
                ctx.wake_in(fleetd_infra::time::safe_duration_secs(due - now + 0.001));
                return Ok(Outcome::Unchanged);
            }
        }
        self.idle = None;
        self.settling = None;
        let commands = Git::new(bound(&self.conf), ctx.job_budget_until);
        let before_origin = Handoff::source_config_stamp(&source);
        let origin = commands.origin(&source, &w.trunk_ref)?;
        let mut state = Handoff::open(dir, &commands, &origin, uid)?;
        let mut moved = state.mirror(&commands, &source, tip)?;
        if moved {
            ctx.emit("main.steps.fetched", tip, json!({"tip": tip, "ref": "refs/current-main-watch/fetched"}));
        }
        if let Some(p) = state.pending.take() {
            if p.to == state.cursor {
                state.clear_pending()?;
            } else {
                self.deliver(&mut state, &p, ctx)?;
            }
            moved = true;
        }
        let idle = if moved { Outcome::Changed } else { Outcome::Unchanged };
        if tip == state.cursor {
            self.idle = Handoff::capture_idle(dir, &source, &w.trunk_ref, tip, uid, before_origin);
            return Ok(idle);
        }
        if self.seen.as_ref().map(|s| s.0.as_str()) != Some(tip) {
            self.seen = Some((tip.into(), now));
        }
        let due = self.seen.as_ref().map_or(now, |s| s.1) + self.conf.main_watch_settle_s;
        if now < due {
            self.settling = Handoff::capture_idle(dir, &source, &w.trunk_ref, tip, uid, before_origin);
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(due - now + 0.001));
            return Ok(idle);
        }
        validate_owners(&self.conf.main_watch_seat_paths)?;
        let repo = state.repo();
        let cursor = &state.cursor;
        let steps = mainline(repo, cursor, tip, self.conf.main_watch_max_steps, &self.conf)?;
        let commits: Vec<&str> = steps.iter().map(|s| s.commit.as_str()).collect();
        let mut args = vec!["show", "-s", "--format=%ct"];
        args.extend(commits.iter().copied());
        let times = git(repo, &args, &self.conf);
        let oldest = times.out.lines().filter_map(|l| l.trim().parse::<f64>().ok()).fold(f64::INFINITY, f64::min);
        if !times.ok() || !oldest.is_finite() {
            return Err("main-steps: cannot read step times; cursor unchanged".into());
        }
        let since = oldest - self.conf.main_watch_log_slack_s;
        let dests = destinations(&origin);
        let queues: Vec<PathBuf> = self.conf.main_watch_land_queues.iter().map(|q| expand(q)).collect();
        let wanted: BTreeSet<&str> = commits.iter().copied().collect();
        let mut evidence: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (admitted, head) in driver_pushes(&queues, &dests, since, self.conf.main_watch_log_file_bytes, self.conf.main_watch_log_scan_bytes) {
            if wanted.contains(head.as_str()) {
                evidence.entry(admitted).or_default().insert(head);
            }
        }
        let landed = landed_steps(repo, &steps, &evidence, &self.conf);
        let (pending, summary) = sweep(repo, &steps, &landed, cursor, tip, &state.scope, &self.conf)?;
        state.store(&pending)?;
        let summary = serde_json::from_str(&pyjson::dumps(&summary)).map_err(|_| "main-steps: cannot encode summary event")?;
        ctx.emit("main.steps", &pending.key, summary);
        self.deliver(&mut state, &pending, ctx)?;
        self.idle = Handoff::capture_idle(dir, &source, &w.trunk_ref, tip, uid, before_origin);
        Ok(Outcome::Changed)
    }
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let Some(dir) = self.conf.main_watch_handover_dir.clone().filter(|_| self.conf.main_watch_enabled) else {
            return Outcome::Unchanged;
        };
        let now = secs(ctx.now);
        let (where_, tip) = { let land = hold(&self.land); (land.where_.clone(), land.current_tip.clone()) };
        let (Some(w), Some(tip)) = (where_, tip) else { return Outcome::Unchanged };
        match self.pass(Path::new(&dir), &w, &tip, now, ctx) {
            Ok(o) => o,
            Err(why) => {
                ctx.wake_in(fleetd_infra::time::safe_duration_secs(self.conf.main_watch_retry_s));
                Outcome::Failed(why)
            }
        }
    }
}

pub(super) fn mount(m: &Mounter, land: &Held, conf: &Conf, room: Option<Arc<dyn RoomPost>>) -> Result<(), String> {
    let body = Sub { land: Arc::clone(land), conf: conf.clone(), room, seen: None, idle: None, settling: None };
    m.mount(MAIN_STEPS, Mount {
        inputs: vec![Input::Job(SOURCE.into())],
        due_in: None,
        at_start: false,
        doc: "each new main step read for land evidence; a step without it that touches main_watch.seat_paths tells that seat".into(),
        body: Box::new(body),
    })
}

#[cfg(test)]
mod transcript_cache_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn incremental_transcript_cache_seeks_on_append_and_resets_on_rotation_or_truncation() {
        let root = std::env::temp_dir().join(format!("g5-mainsteps-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let logs = root.join("logs");
        fs::create_dir_all(&logs).unwrap();

        let origin = "https://github.com/example/fleet-repo.git";
        let dests = destinations(origin);
        let log_path = logs.join("driver.1-2-3.42.log");
        let (t1, h1) = ("1".repeat(40), "a".repeat(40));
        let (t2, h2) = ("2".repeat(40), "b".repeat(40));
        let (t3, h3) = ("3".repeat(40), "c".repeat(40));
        let (t4, h4) = ("4".repeat(40), "d".repeat(40));
        let (t5, h5) = ("5".repeat(40), "e".repeat(40));
        let (t6, h6) = ("6".repeat(40), "f".repeat(40));

        // 1. Initial multi-KB log with push #1 and a trailing partial line for push #2 (no trailing '\n').
        let mut initial = format!("land: driver 42 for {origin}\n");
        for i in 0..200usize {
            initial.push_str(&format!("build step {i:03}: {}\n", "z".repeat(80)));
        }
        initial.push_str(&format!("land: RESULT pushed {t1} {h1}\n"));
        initial.push_str(&format!("land: RESULT pushed {t2} {h2}"));
        fs::write(&log_path, &initial).unwrap();

        let cache = Mutex::new(TranscriptCache::default());
        let read_once = |p: &Path, fb: u64| -> (Vec<(String, String)>, u64) {
            let f = fleetd_infra::fs::open_no_follow(p, OpenOptions::new().read(true), true).unwrap();
            let m = f.metadata().unwrap();
            read_transcript_cached(&cache, p, f, &m, fb, &dests)
        };

        let (got1, bytes1) = read_once(&log_path, 1 << 20);
        assert_eq!(got1, vec![(t1.clone(), h1.clone())]);
        assert!(bytes1 >= 16_000, "cold scan should read the whole log: {bytes1}");

        // 2. Append newline finishing push #2 plus push #3: must seek to prior offset, not re-read from byte 0.
        {
            let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
            write!(f, "\nland: RESULT pushed {t3} {h3}\n").unwrap();
        }
        let (got2, bytes2) = read_once(&log_path, 1 << 20);
        assert_eq!(
            got2,
            vec![(t1.clone(), h1.clone()), (t2.clone(), h2.clone()), (t3.clone(), h3.clone())]
        );
        assert!(
            bytes2 < 1024,
            "incremental append must seek to previous offset (read {bytes2} bytes instead of ~{bytes1})"
        );

        // 3. Log rotation (unlink + recreate with new inode) resets cleanly.
        fs::remove_file(&log_path).unwrap();
        fs::write(
            &log_path,
            format!(
                "land: driver 42 for {origin}\n{}\nland: RESULT pushed {t4} {h4}\n",
                "r".repeat(200)
            ),
        )
        .unwrap();
        let (got3, _) = read_once(&log_path, 1 << 20);
        assert_eq!(got3, vec![(t4.clone(), h4.clone())], "rotated inode must drop old pushes");

        // 4. Truncation on same inode resets cleanly.
        {
            let mut f = OpenOptions::new().write(true).truncate(true).open(&log_path).unwrap();
            write!(f, "land: driver 7 for {origin}\nland: RESULT pushed {t5} {h5}\n").unwrap();
        }
        let (got4, _) = read_once(&log_path, 1 << 20);
        assert_eq!(got4, vec![(t5.clone(), h5.clone())], "truncated file must drop old pushes");

        // 5. In-place overwrite with larger content on same inode resets via tail_mark mismatch.
        {
            let mut f = OpenOptions::new().write(true).truncate(true).open(&log_path).unwrap();
            write!(
                f,
                "land: driver 7 for {origin}\n{}\nland: RESULT pushed {t6} {h6}\n",
                "w".repeat(400)
            )
            .unwrap();
        }
        let (got5, _) = read_once(&log_path, 1 << 20);
        assert_eq!(got5, vec![(t6.clone(), h6.clone())], "in-place rewrite must reset via boundary mark");
        assert_eq!(
            driver_pushes(std::slice::from_ref(&root), &dests, 0.0, 1 << 20, 1 << 24),
            vec![(t6, h6)],
            "public driver_pushes must serve through the global incremental cache"
        );

        // 6. Cache stays strictly bounded at TRANSCRIPT_CACHE_MAX_ENTRIES.
        {
            let mut guard = cache.lock().unwrap();
            for i in 0..(TRANSCRIPT_CACHE_MAX_ENTRIES + 32) {
                guard.put(
                    logs.join(format!("driver.1-1-{i}.99.log")),
                    TranscriptEntry {
                        tick: 0,
                        dev: 1,
                        ino: i as u64,
                        last_size: 10,
                        mtime_ns: 0,
                        ctime_ns: 0,
                        header: HeaderState::Invalid,
                        covered_from: None,
                        offset: 0,
                        tail_mark: Vec::new(),
                        pushes: Vec::new(),
                    },
                );
            }
            assert_eq!(guard.entries.len(), TRANSCRIPT_CACHE_MAX_ENTRIES);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn settled_idle_pass_skips_redundant_handoff_git_subprocesses_and_invalidates_on_change() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::process::Command;

        let root = std::env::temp_dir().join(format!("g5-mainsteps-idle-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let repo = root.join("repo");
        let state_dir = root.join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let origin = "https://github.com/example/fleet-repo.git";
        let run_git = |cwd: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["remote", "add", "origin", origin]);
        fs::write(repo.join("README"), "base\n").unwrap();
        run_git(&repo, &["add", "README"]);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        let base = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["update-ref", "refs/remotes/origin/main", &base]);

        // Predecessor-shaped private state dir, lock, cursor.json, and bare cache.git.
        let lock_path = state_dir.join("lock");
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&lock_path).unwrap();
        let scope = fleetd_infra::crypto::sha256_hex(format!(r#"["{origin}", "refs/heads/main"]"#).as_bytes());
        let cursor_path = state_dir.join("cursor.json");
        let cursor_body = format!("{}\n", json!({"version": 1, "scope": scope, "commit": base}));
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&cursor_path).unwrap().write_all(cursor_body.as_bytes()).unwrap();
        let cache = state_dir.join("cache.git");
        run_git(&root, &["clone", "--bare", "-q", repo.to_str().unwrap(), cache.to_str().unwrap()]);
        run_git(&cache, &["remote", "set-url", "origin", origin]);
        run_git(&cache, &["update-ref", handoff::FETCHED, &base]);

        // Shift the test-only idle clock past the 2s racy-clean settle window without sleeping.
        let _clock_shift = handoff::shift_idle_clock_ns(10_000_000_000);

        let w = Where {
            repo: repo.clone(),
            trunk_ref: "refs/remotes/origin/main".into(),
            keeper_record: root.join("keeper.json"),
            land_runs: root.join("land_runs.jsonl"),
            reflog: repo.join(".git/logs/refs/remotes/origin/main"),
        };
        let land = Arc::new(Mutex::new(crate::watch::Land {
            where_: Some(w),
            current_tip: Some(base.clone()),
            ..crate::watch::Land::default()
        }));
        let mut conf = Conf::read(&|_| None);
        conf.main_watch_handover_dir = Some(state_dir.display().to_string());
        let observed_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_c = Arc::clone(&observed_calls);
        let (tx, rx) = std::sync::mpsc::channel::<Outcome>();
        let replacement = root.join("replacement.config");
        struct CountedSub {
            inner: Sub,
            replacement: PathBuf,
            calls: Arc<std::sync::atomic::AtomicUsize>,
            tx: std::sync::mpsc::Sender<Outcome>,
        }
        impl Body for CountedSub {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                handoff::TEST_CONFIG_AFTER_ORIGIN.with(|slot| {
                    slot.set(self.replacement.exists().then(|| self.replacement.clone()));
                });
                let before = handoff::TEST_HANDOFF_GIT_CALLS.with(std::cell::Cell::get);
                let out = self.inner.run(ctx);
                let after = handoff::TEST_HANDOFF_GIT_CALLS.with(std::cell::Cell::get);
                self.calls
                    .fetch_add(after.saturating_sub(before), std::sync::atomic::Ordering::SeqCst);
                let _ = self.tx.send(out.clone());
                out
            }
        }
        let bones = fleetd_bones::Bones::start_in(&root, &|_| None).unwrap();
        bones
            .mount(
                MAIN_STEPS,
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: false,
                    doc: "test main-steps idle cache".into(),
                    body: Box::new(CountedSub {
                        inner: Sub {
                            land: Arc::clone(&land),
                            conf,
                            room: None,
                            seen: None,
                            idle: None,
                            settling: None,
                        },
                        replacement: replacement.clone(),
                        calls: observed_c,
                        tx,
                    }),
                },
            )
            .unwrap();
        let ask = || -> Outcome {
            bones.ask(MAIN_STEPS).unwrap();
            rx.recv_timeout(Duration::from_secs(15)).expect("job ran")
        };
        let total_calls = || observed_calls.load(std::sync::atomic::Ordering::SeqCst);

        let c0 = total_calls();
        assert_eq!(ask(), Outcome::Unchanged);
        let c1 = total_calls();
        assert!(c1 - c0 >= 8, "cold settled pass must perform full git verification (ran {} calls)", c1 - c0);

        for _ in 0..5 {
            assert_eq!(ask(), Outcome::Unchanged);
        }
        let c2 = total_calls();
        assert_eq!(
            c2, c1,
            "5 unchanged settled passes must spawn 0 git subprocesses (spawned {} calls)",
            c2 - c1
        );

        // Creating a corrupt pending.json must invalidate the idle cache and fail closed.
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(state_dir.join("pending.json"))
            .unwrap()
            .write_all(b"{bad")
            .unwrap();
        assert!(
            matches!(ask(), Outcome::Failed(_)),
            "adding pending.json must invalidate idle cache and fail closed"
        );
        fs::remove_file(state_dir.join("pending.json")).unwrap();

        // The failed pass cleared idle. Replace config after Git reads the old URL on retry.
        let other = "https://github.com/example/different-repo.git";
        let config = fs::read_to_string(repo.join(".git/config")).unwrap();
        fs::write(&replacement, config.replace(origin, other)).unwrap();
        assert_eq!(ask(), Outcome::Unchanged);
        assert_eq!(run_git(&repo, &["remote", "get-url", "origin"]), other);
        let raced = total_calls();
        let next = ask();
        assert!(
            matches!(&next, Outcome::Failed(reason) if reason.contains("watched origin changed")),
            "idle reused validation across origin replacement: {next:?}, {} git calls",
            total_calls() - raced
        );
        assert!(total_calls() > raced);
        run_git(&repo, &["remote", "set-url", "origin", origin]);
        assert_eq!(ask(), Outcome::Unchanged);
        let c3 = total_calls();
        assert_eq!(ask(), Outcome::Unchanged);
        assert_eq!(total_calls(), c3, "re-settled pass must return to 0 git spawns");

        // Tampering with cursor.json (invalid scope) must invalidate and fail closed.
        let bad_cursor = format!("{}\n", json!({"version": 1, "scope": "wrong", "commit": base}));
        fleetd_infra::fs::replace_atomic(
            &cursor_path,
            bad_cursor.as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .unwrap();
        assert!(
            matches!(ask(), Outcome::Failed(_)),
            "tampered cursor.json must invalidate idle cache and fail closed"
        );

        bones.stop();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wave9_transcript_cache_rejects_same_size_rewrite_and_registers_heap() {
        let root = std::env::temp_dir().join(format!("g5-mainsteps-w9-rewrite-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let logs = root.join("logs");
        fs::create_dir_all(&logs).unwrap();

        let origin = "https://github.com/example/fleet-repo.git";
        let dests = destinations(origin);
        let log_path = logs.join("driver.9-8-7.42.log");
        let (t1, h1) = ("1".repeat(40), "a".repeat(40));
        let (t2, h2) = ("2".repeat(40), "b".repeat(40));
        let trailer = format!("tail filler line: {}\n", "q".repeat(80));

        let body1 = format!("land: driver 42 for {origin}\nland: RESULT pushed {t1} {h1}\n{trailer}");
        let body2 = format!("land: driver 42 for {origin}\nland: RESULT pushed {t2} {h2}\n{trailer}");
        assert_eq!(body1.len(), body2.len(), "test requires exact same-size rewrite");
        assert_eq!(&body1[body1.len() - 64..], &body2[body2.len() - 64..], "last 64B tail_mark identical");

        fs::write(&log_path, &body1).unwrap();
        let cache = Mutex::new(TranscriptCache::default());
        let read_once = |p: &Path| -> (Vec<(String, String)>, u64) {
            let f = fleetd_infra::fs::open_no_follow(p, OpenOptions::new().read(true), true).unwrap();
            let m = f.metadata().unwrap();
            read_transcript_cached(&cache, p, f, &m, 1 << 20, &dests)
        };

        let (got1, _) = read_once(&log_path);
        assert_eq!(got1, vec![(t1.clone(), h1.clone())]);

        // Overwrite exact same size on the exact same inode with identical trailing 64 bytes (and new mtime).
        {
            let mut f = OpenOptions::new().write(true).open(&log_path).unwrap();
            f.write_all(body2.as_bytes()).unwrap();
            f.flush().unwrap();
        }
        // Force distinct mtime (1s ahead) so stat sees a same-size rewrite.
        let status = std::process::Command::new("touch")
            .args(["-d", "+2 seconds"])
            .arg(&log_path)
            .status()
            .unwrap();
        assert!(status.success());

        let (got2, _) = read_once(&log_path);
        assert_eq!(
            got2,
            vec![(t2, h2)],
            "same-size in-place rewrite with matching tail_mark must trigger full re-read, not serve stale cache"
        );

        // Public global cache must be registered in fleetd_infra::heap with a finite bound.
        let _ = driver_pushes(std::slice::from_ref(&root), &dests, 0.0, 1 << 20, 1 << 24);
        let registered = fleetd_infra::heap::registered();
        assert!(
            registered.iter().any(|r| r.owner == "gates.mainsteps.transcript_cache" && r.bound.is_some()),
            "gates.mainsteps.transcript_cache must be registered in fleetd_infra::heap with finite bound"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn wave9_settling_window_skips_redundant_handoff_git_spawns() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::process::Command;

        let root = std::env::temp_dir().join(format!("g5-mainsteps-w9-settle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let repo = root.join("repo");
        let state_dir = root.join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let origin = "https://github.com/example/fleet-repo.git";
        let run_git = |cwd: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["remote", "add", "origin", origin]);
        fs::write(repo.join("README"), "base\n").unwrap();
        run_git(&repo, &["add", "README"]);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        let base = run_git(&repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("README"), "step2\n").unwrap();
        run_git(&repo, &["add", "README"]);
        run_git(&repo, &["commit", "-q", "-m", "step2"]);
        let tip2 = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["update-ref", "refs/remotes/origin/main", &tip2]);

        let lock_path = state_dir.join("lock");
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&lock_path).unwrap();
        let scope = fleetd_infra::crypto::sha256_hex(format!(r#"["{origin}", "refs/heads/main"]"#).as_bytes());
        let cursor_path = state_dir.join("cursor.json");
        let cursor_body = format!("{}\n", json!({"version": 1, "scope": scope, "commit": base}));
        OpenOptions::new().create_new(true).write(true).mode(0o600).open(&cursor_path).unwrap().write_all(cursor_body.as_bytes()).unwrap();
        let cache = state_dir.join("cache.git");
        run_git(&root, &["clone", "--bare", "-q", repo.to_str().unwrap(), cache.to_str().unwrap()]);
        run_git(&cache, &["remote", "set-url", "origin", origin]);
        run_git(&cache, &["update-ref", handoff::FETCHED, &base]);

        let _clock_shift = handoff::shift_idle_clock_ns(10_000_000_000);

        let w = Where {
            repo: repo.clone(),
            trunk_ref: "refs/remotes/origin/main".into(),
            keeper_record: root.join("keeper.json"),
            land_runs: root.join("land_runs.jsonl"),
            reflog: repo.join(".git/logs/refs/remotes/origin/main"),
        };
        let land = Arc::new(Mutex::new(crate::watch::Land {
            where_: Some(w),
            current_tip: Some(tip2.clone()),
            ..crate::watch::Land::default()
        }));
        let mut conf = Conf::read(&|_| None);
        conf.main_watch_handover_dir = Some(state_dir.display().to_string());
        conf.main_watch_settle_s = 60.0;

        let observed_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_c = Arc::clone(&observed_calls);
        let (tx, rx) = std::sync::mpsc::channel::<Outcome>();
        struct CountedSub {
            inner: Sub,
            calls: Arc<std::sync::atomic::AtomicUsize>,
            tx: std::sync::mpsc::Sender<Outcome>,
        }
        impl Body for CountedSub {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                let before = handoff::TEST_HANDOFF_GIT_CALLS.with(std::cell::Cell::get);
                let out = self.inner.run(ctx);
                let after = handoff::TEST_HANDOFF_GIT_CALLS.with(std::cell::Cell::get);
                self.calls
                    .fetch_add(after.saturating_sub(before), std::sync::atomic::Ordering::SeqCst);
                let _ = self.tx.send(out.clone());
                out
            }
        }

        let bones = fleetd_bones::Bones::start_in(&root, &|_| None).unwrap();
        bones
            .mount(
                MAIN_STEPS,
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: false,
                    doc: "test main-steps settle cache".into(),
                    body: Box::new(CountedSub {
                        inner: Sub {
                            land: Arc::clone(&land),
                            conf,
                            room: None,
                            seen: None,
                            idle: None,
                            settling: None,
                        },
                        calls: observed_c,
                        tx,
                    }),
                },
            )
            .unwrap();
        let ask = || -> Outcome {
            bones.ask(MAIN_STEPS).unwrap();
            rx.recv_timeout(Duration::from_secs(15)).expect("job ran")
        };
        let total_calls = || observed_calls.load(std::sync::atomic::Ordering::SeqCst);

        // Wakeup 1 mirrors tip2 into cache.git and enters the 60s settle window.
        assert_eq!(ask(), Outcome::Changed);
        let c1 = total_calls();
        assert!(c1 >= 10, "initial mirror pass must verify and mirror: {c1}");

        // 5 repeated wakeups while still inside the 60s settle window must spawn 0 git children.
        for _ in 0..5 {
            assert_eq!(ask(), Outcome::Unchanged);
        }
        let c2 = total_calls();
        assert_eq!(
            c2, c1,
            "5 wakeups during 60s settle window must spawn 0 git subprocesses (spawned {})",
            c2 - c1
        );

        bones.stop();
        let _ = fs::remove_dir_all(&root);
    }
}
