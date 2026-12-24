//! The record of what is unread (unread.rs), filled from git, the review rows and the chat: each commit and each row once.

use crate::kinds::{Fault, Oid};
use crate::log::{self, Catalog, Entry, Event, IncrementalCache};
use crate::unread::{self, Change, Commit, Count, Row, Said, Settings, Verdict};
use fleetd_infra::child::{bounded, QUIET_GIT};
use fleetd_infra::fs::LockGuard;
use fleetd_infra::time::UtcTimestamp;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const LAST_COUNTED_CACHE_CAP: usize = 16;
const UNREAD_ROWS_CACHE_CAP: usize = 16;
const UNREAD_LOG_CACHE_CAP: usize = 16;

#[derive(Default)]
struct CachedUnreadRows {
    rows: Vec<Row>,
    whole_len: u64,
}

impl CachedUnreadRows {
    fn approx_bytes(&self) -> u64 {
        std::mem::size_of::<Self>() as u64 + (self.rows.capacity() * std::mem::size_of::<Row>()) as u64
    }
}

fn unread_rows_cache() -> &'static IncrementalCache<CachedUnreadRows> {
    static CACHE: OnceLock<IncrementalCache<CachedUnreadRows>> = OnceLock::new();
    CACHE.get_or_init(|| {
        IncrementalCache::new(
            UNREAD_ROWS_CACHE_CAP,
            "land.unread_book.rows",
            "unread_book.rs:UNREAD_ROWS_CACHE",
            "unread_book.rs:UNREAD_ROWS_CACHE_CAP",
            CachedUnreadRows::approx_bytes,
        )
    })
}

struct CachedUnreadLog {
    next_seq: u64,
    catalog: Catalog,
    entries: Vec<Entry>,
}

impl Default for CachedUnreadLog {
    fn default() -> Self {
        Self { next_seq: 1, catalog: Catalog::default(), entries: Vec::new() }
    }
}

impl CachedUnreadLog {
    fn approx_bytes(&self) -> u64 {
        std::mem::size_of::<Self>() as u64
            + self.catalog.approx_bytes()
            + (self.entries.capacity() * std::mem::size_of::<Entry>()) as u64
    }
}

fn unread_log_cache() -> &'static IncrementalCache<CachedUnreadLog> {
    static CACHE: OnceLock<IncrementalCache<CachedUnreadLog>> = OnceLock::new();
    CACHE.get_or_init(|| {
        IncrementalCache::new(
            UNREAD_LOG_CACHE_CAP,
            "land.unread_book.log",
            "unread_book.rs:UNREAD_LOG_CACHE",
            "unread_book.rs:UNREAD_LOG_CACHE_CAP",
            CachedUnreadLog::approx_bytes,
        )
    })
}

fn keeps_for_unread(event: &Event) -> bool {
    matches!(event, Event::Reading { .. } | Event::ReadingOver { .. } | Event::ReadAfter { .. } | Event::Read { .. } | Event::Landed(_))
}

fn scan_whole_lines(
    path: &Path,
    file: &mut File,
    read_to: &mut u64,
    mut on_line: impl FnMut(&[u8], &mut BufReader<&mut File>) -> Result<bool, Fault>,
) -> Result<(), Fault> {
    file.seek(SeekFrom::Start(*read_to)).map_err(at(path))?;
    let mut from = BufReader::with_capacity(log::SCAN_BUF_BYTES, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = from.read_until(b'\n', &mut line).map_err(at(path))?;
        if line.last() != Some(&b'\n') {
            break;
        }
        if !on_line(&line, &mut from)? {
            break;
        }
        *read_to += read as u64;
    }
    Ok(())
}

fn unread_log_entries(log_path: &Path) -> Result<Vec<Entry>, Fault> {
    if log_path.extension().is_some_and(|x| x == "zst") {
        return Ok(crate::log::read(log_path)?.into_iter().filter(|e| keeps_for_unread(&e.event)).collect());
    }
    unread_log_cache().read(
        log_path,
        |file, read_to, state| {
            scan_whole_lines(log_path, file, read_to, |line, from| {
                let n = state.next_seq;
                let (seq, entry) = match log::whole(line, &state.catalog, &mut log::stops) {
                    Err(_) if line.contains(&0) && log::in_one_write(from) => return Ok(false),
                    res => res.map_err(|e| Fault(format!("{}: line {n}: {e}", log_path.display())))?,
                };
                if seq != n {
                    return Err(Fault(format!("{}: line {n} holds entry {seq}", log_path.display())));
                }
                if let Some(entry) = entry {
                    if let Event::Listed { reads, gone, .. } = &entry.event {
                        state.catalog.observe_listed(reads, gone);
                    }
                    if keeps_for_unread(&entry.event) {
                        state.entries.push(entry);
                    }
                }
                state.next_seq += 1;
                Ok(true)
            })
        },
        |state| state.entries.clone(),
    )
}

type LastCounted = (u64, usize, usize, Option<u64>, Option<u64>, Option<(usize, usize)>);

#[derive(Default)]
struct CachedLastCounted {
    lines: usize,
    counted: Option<LastCounted>,
}

fn last_counted_cache() -> &'static IncrementalCache<CachedLastCounted> {
    static CACHE: OnceLock<IncrementalCache<CachedLastCounted>> = OnceLock::new();
    CACHE.get_or_init(|| {
        IncrementalCache::new(
            LAST_COUNTED_CACHE_CAP,
            "land.unread_book.last",
            "unread_book.rs:LAST_COUNTED_CACHE",
            "unread_book.rs:LAST_COUNTED_CACHE_CAP",
            |_| std::mem::size_of::<CachedLastCounted>() as u64,
        )
    })
}

fn scan_unread_rows(
    path: &Path,
    file: &mut File,
    read_to: &mut u64,
    line_no: &mut usize,
    mut on_row: impl FnMut(Row),
) -> Result<(), Fault> {
    scan_whole_lines(path, file, read_to, |line, _| {
        *line_no += 1;
        let row: Row = serde_json::from_slice(line)
            .map_err(|e| Fault(format!("{} line {}: {e}", path.display(), *line_no)))?;
        on_row(row);
        Ok(true)
    })
}

fn scan_last_counted(path: &Path) -> Result<Option<LastCounted>, Fault> {
    last_counted_cache().read(
        path,
        |file, read_to, state| {
            scan_unread_rows(path, file, read_to, &mut state.lines, |row| {
                if let Row::Counted { at_ms, unread, first, oldest_ms, oldest_first_ms, read_bare } = row {
                    state.counted = Some((at_ms, unread, first, oldest_ms, oldest_first_ms, read_bare));
                }
            })
        },
        |state| state.counted,
    )
}

const GIT_WALL: Duration = Duration::from_secs(300);
/// Another call fills the same record.
const LOCK_WALL: Duration = Duration::from_secs(60);
/// A count is kept this often. The standing engine opens the book that often, so it is kept with nobody asking.
pub const BEAT_MS: u64 = 600_000;
/// So near its start a chat row says its verdict, and so near behind the word stands the commit.
const START: usize = 140;
const NEAR: usize = 60;

pub struct Book<'a> {
    s: &'a Settings,
    path: PathBuf,
    rows: Vec<Row>,
    log: Vec<Entry>,
    file: File,
    /// NAME.said.jsonl beside the record: its Said rows, and how far it has read the chat for them. Kept apart, so that
    /// a program from before them still opens the record.
    said: (PathBuf, File),
    said_to: Vec<Row>,
    _lock: LockGuard,
    /// Commits of main that are not in the record yet: the count is too low by them.
    pub missing: usize,
}

pub fn of(log: &Path) -> PathBuf {
    log.with_extension("unread.jsonl")
}

/// Opens one file of the record for appending, with its rows: half a line at its end is cut off.
fn opened(path: &Path) -> Result<(File, Vec<Row>), Fault> {
    let file = OpenOptions::new().read(true).append(true).create(true).open(path).map_err(at(path))?; // fail-open-allow: the error goes out with the path
    let (rows, len) = rows_of(path)?;
    file.set_len(len).map_err(at(path))?;
    Ok((file, rows))
}

fn at<E: std::fmt::Display>(path: &Path) -> impl Fn(E) -> Fault + '_ {
    move |e| Fault(format!("{}: {e}", path.display()))
}

/// The rows, and the bytes of whole lines. Half a line at the end is of a process that died while it wrote.
fn rows_of(path: &Path) -> Result<(Vec<Row>, u64), Fault> {
    unread_rows_cache().read(
        path,
        |file, read_to, state| {
            let mut line_no = state.rows.len();
            scan_unread_rows(path, file, read_to, &mut line_no, |row| state.rows.push(row))?;
            state.whole_len = *read_to;
            Ok(())
        },
        |state| (state.rows.clone(), state.whole_len),
    )
}

/// What the last count said, for a page that only looks: nothing is filled and git is not asked.
pub fn last(log: &Path, now_ms: u64) -> String {
    let path = of(log);
    if !path.is_file() {
        return "RED: what is unread was never counted. Next: fleet-land unread PROJECT".into();
    }
    match scan_last_counted(&path) {
        Err(Fault(why)) => format!("RED: what is unread is not known: {why}"),
        // Only the first rank is shown: nobody owes a read of the rest, and a total would be read as a debt.
        Ok(counted) => counted
            .map_or("RED: what is unread was never counted whole".into(), |(at_ms, _unread, first, _oldest_ms, oldest_first_ms, read_bare)| {
                let min = |ms: u64| now_ms.saturating_sub(ms) / 60_000;
                // The age of the oldest of the first rank, and only of it: a record from before holds none.
                let oldest = if first == 0 {
                    String::new()
                } else {
                    oldest_first_ms.map_or(", its oldest not known".into(), |o| format!(", the oldest {} h", min(o) / 60))
                };
                let still = if min(at_ms) >= 60 { "RED: nobody counts: " } else { "" };
                let read = read_bare.map_or(String::new(), |(read, bare)| format!("; read in time {read}, of them bare {bare}"));
                format!("{still}{first} changes of the first rank unread by another family{oldest}{read}; counted {} min ago", min(at_ms))
            }),
    }
}

impl<'a> Book<'a> {
    /// Opens the record and brings it up to main.
    pub fn open(s: &'a Settings, log: &Path, now_ms: u64) -> Result<Self, Fault> {
        let path = of(log);
        let lock = LockGuard::exclusive_until(&path.with_extension("lock"), Instant::now() + LOCK_WALL, Duration::from_millis(200)).map_err(at(&path))?;
        let (file, mut rows) = opened(&path)?;
        let said_path = log.with_extension("said.jsonl");
        let (said, heard) = opened(&said_path)?;
        let (said_to, heard): (Vec<Row>, Vec<Row>) = heard.into_iter().partition(|r| matches!(r, Row::ReadTo { .. }));
        rows.extend(heard);
        // Without an engine there is no log: nobody has anything in hand then.
        let log = if log.is_file() { unread_log_entries(log)? } else { Vec::new() };
        let mut book = Self { s, path, rows, log, file, said: (said_path, said), said_to, _lock: lock, missing: 0 };
        book.fill()?;
        // A verdict is held against what main had when it was given, so main comes first.
        if book.missing == 0 {
            book.hear()?;
            let count = book.count(now_ms);
            let beat = book.counted_at();
            if beat.is_none_or(|b| now_ms.saturating_sub(b) >= BEAT_MS) {
                let of_rank = count.unread.iter().filter(|c| c.rank == 0).collect::<Vec<_>>();
                let (first, oldest_first_ms) = (of_rank.len(), of_rank.iter().map(|c| c.came_ms).min());
                let oldest_ms = count.unread.iter().map(|c| c.came_ms).min();
                let read_bare = Some((count.in_time, count.bare));
                book.put(vec![Row::Counted { at_ms: now_ms, unread: count.unread.len(), first, oldest_ms, oldest_first_ms, read_bare }])?;
            }
        }
        Ok(book)
    }

    /// When the last count was kept.
    pub fn counted_at(&self) -> Option<u64> {
        self.rows.iter().rev().find_map(|r| if let Row::Counted { at_ms, .. } = r { Some(*at_ms) } else { None })
    }

    pub fn count(&self, now_ms: u64) -> Count {
        unread::count(&self.rows, &self.log, self.s, now_ms)
    }

    /// The one unread change whose id starts so.
    pub fn named(&self, name: &str, now_ms: u64) -> Result<Change, Fault> {
        let mut found = self.count(now_ms).unread.into_iter().filter(|c| name.len() >= 8 && c.id.as_str().starts_with(name));
        match (found.next(), found.next()) {
            (Some(change), None) => Ok(change),
            _ => Err(Fault(format!("{name} names no unread change (at least 8 signs of its id). Next: fleet-land unread PROJECT"))),
        }
    }

    /// The full id of a commit this clone has.
    pub fn commit(&self, name: &str) -> Result<Oid, Fault> {
        let id = self.git(&["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{name}^{{commit}}")], None)?;
        Oid::try_from(id.trim().to_owned()).map_err(Fault)
    }

    fn put(&mut self, rows: Vec<Row>) -> Result<(), Fault> {
        append(&mut self.file, &self.path, &rows)?;
        self.rows.extend(rows);
        Ok(())
    }

    fn git(&self, args: &[&str], stdin: Option<&str>) -> Result<String, Fault> {
        let mut cmd = Command::new("git");
        cmd.args(QUIET_GIT).arg("-C").arg(&self.s.repo).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null");
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"] {
            cmd.env_remove(name);
        }
        let ran = bounded(&mut cmd, stdin.map(str::as_bytes), GIT_WALL).map_err(|e| Fault(format!("git: {e}")))?;
        if ran.ok() { Ok(ran.out_text()) } else { Err(Fault(format!("git {} in {}: {}", args.first().unwrap_or(&""), self.s.repo.display(), ran.err_text().trim()))) }
    }

    /// Main's heads with their times, the oldest first: what this clone saw of main, else main's own line.
    fn heads(&self) -> Result<Vec<(u64, String)>, Fault> {
        let pairs = |text: String| -> Vec<(u64, String)> {
            let one = |l: &str| {
                let (id, rest) = l.split_once(' ')?;
                let at = rest.rsplit('{').next()?.trim_end_matches('}').trim().parse::<u64>().ok()?;
                Some((at * 1000, id.to_owned()))
            };
            let mut all: Vec<(u64, String)> = text.lines().filter_map(one).collect();
            all.reverse();
            all
        };
        let seen = pairs(self.git(&["reflog", "show", "--date=unix", "--format=%H %gd", &self.s.main, "--"], None).unwrap_or_default()); // fail-open-allow: a clone without a reflog has main's own line
        if seen.first().is_some_and(|(at, _)| *at <= self.s.since_ms) { Ok(seen) } else { Ok(pairs(self.git(&["log", "--first-parent", "--format=%H {%ct}", &self.s.main, "--"], None)?)) }
    }

    fn base(&self, heads: &[(u64, String)]) -> Option<String> {
        heads.iter().rev().find(|(at, _)| *at <= self.s.since_ms).map(|(_, id)| id.clone())
    }

    /// Every commit of main since the start that the record has not.
    fn fill(&mut self) -> Result<(), Fault> {
        let began = Instant::now();
        let heads = self.heads()?;
        let mut ask = vec!["rev-list".to_owned(), "--topo-order".into(), "--reverse".into(), "--parents".into(), self.s.main.clone()];
        ask.extend(self.base(&heads).map(|b| format!("^{b}")));
        let listed = self.git(&ask.iter().map(String::as_str).collect::<Vec<_>>(), None)?;
        let parents: HashMap<&str, Vec<&str>> = listed.lines().filter_map(|l| l.split_once(' ').map_or(Some((l, vec![])), |(id, up)| Some((id, up.split(' ').collect())))).collect();
        let mut came: HashMap<&str, u64> = HashMap::new();
        for (at, head) in heads.iter().filter(|(at, _)| *at > self.s.since_ms) {
            let mut open = vec![head.as_str()];
            while let Some(id) = open.pop() {
                if let Some((id, up)) = parents.get_key_value(id).filter(|(id, _)| !came.contains_key(**id)) {
                    came.insert(id, *at);
                    open.extend(up);
                }
            }
        }
        let known: HashSet<&str> = self.rows.iter().filter_map(|r| if let Row::Commit(c) = r { Some(c.id.as_str()) } else { None }).collect();
        // One that no head of this clone's memory explains is counted when a later head does.
        let new: Vec<&str> = listed.lines().map(|l| l.split(' ').next().unwrap_or(l)).filter(|id| !known.contains(id) && came.contains_key(id)).collect();
        self.missing = new.len();
        for some in new.chunks(self.s.at_once.max(1)) {
            let text = self.git(&["log", "--no-walk=unsorted", "--stdin", "--no-show-signature", "--no-renames", "--remerge-diff", "--numstat", COMMIT], Some(&(some.join("\n") + "\n")))?;
            let rows = text.split('\x01').skip(1).map(|t| commit(t, &came).map(Row::Commit)).collect::<Result<Vec<_>, _>>()?;
            if rows.len() != some.len() {
                return Err(Fault(format!("git told {} of {} commits", rows.len(), some.len())));
            }
            self.put(rows)?;
            self.missing -= some.len();
            if began.elapsed() > Duration::from_millis(self.s.fill_ms) {
                break;
            }
        }
        Ok(())
    }

    /// The verdicts that others wrote elsewhere: review rows, and chat rows that open with one.
    fn hear(&mut self) -> Result<(), Fault> {
        let (mut found, mut marks) = (Vec::new(), Vec::new());
        let (mut said, mut said_marks) = (Vec::new(), Vec::new());
        if let Some(file) = &self.s.reviews {
            marks.push(since(&self.rows, file, |line| found.extend(review(line)))?);
        }
        if let Some(dir) = &self.s.chat {
            let day = |ms: u64| UtcTimestamp::from_unix_parts((ms / 1000) as i64, 0).map(|t| t.format_utc_date()).unwrap_or_default();
            let from = format!("chat-{}.log", day(self.s.since_ms));
            let mut files: Vec<PathBuf> = std::fs::read_dir(dir).map_err(at(dir))?.flatten().map(|e| e.path()).collect();
            files.retain(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.strip_prefix("chat-").is_some_and(|d| d.starts_with(|c: char| c.is_ascii_digit())) && n.ends_with(".log") && n >= from.as_str()));
            files.sort();
            for file in &files {
                marks.push(since(&self.rows, file, |line| found.extend(spoken(line, &self.s.words)))?);
                let mut room = String::new();
                said_marks.push(since(&self.said_to, file, |line| said.extend(heard(line, &mut room).filter(|s| s.at_ms >= self.s.since_ms).map(Row::Said)))?);
            }
        }
        let to = |(file, byte)| Row::ReadTo { file, byte };
        let said_marks: Vec<Row> = said_marks.into_iter().flatten().map(to).collect();
        if !said.is_empty() || !said_marks.is_empty() {
            let new: Vec<Row> = said.iter().chain(&said_marks).cloned().collect();
            append(&mut self.said.1, &self.said.0, &new)?;
            self.said_to.extend(said_marks);
            self.rows.extend(said);
        }
        let mut told: HashSet<(String, String, String)> = self.rows.iter().filter_map(|r| if let Row::Verdict(v) = r { Some((v.by.clone(), v.tip.clone(), v.word.clone())) } else { None }).collect();
        found.retain(|v: &Verdict| v.at_ms >= self.s.since_ms && self.s.family(&v.by).is_some() && told.insert((v.by.clone(), v.tip.clone(), v.word.clone())));
        self.look(&mut found)?;
        let mut rows: Vec<Row> = found.into_iter().map(Row::Verdict).collect();
        rows.extend(marks.into_iter().flatten().map(to));
        if rows.is_empty() { Ok(()) } else { self.put(rows) }
    }

    /// What each verdict could see: the commits under its tip that main did not have before it.
    fn look(&self, verdicts: &mut [Verdict]) -> Result<(), Fault> {
        if verdicts.is_empty() {
            return Ok(());
        }
        let asked: String = verdicts.iter().map(|v| format!("{}^{{commit}}\n", v.tip)).collect();
        let told = self.git(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(&asked))?;
        let tips: Vec<Option<&str>> = told.lines().map(|l| l.strip_suffix(" commit")).collect();
        if tips.len() != verdicts.len() {
            return Err(Fault(format!("git told {} of {} tips", tips.len(), verdicts.len())));
        }
        let mut ask: Vec<String> = tips.iter().flatten().map(|t| (*t).to_owned()).collect();
        if ask.is_empty() {
            return Ok(());
        }
        ask.extend(self.base(&self.heads()?).map(|b| format!("^{b}")));
        let text = self.git(&["log", "--stdin", "--no-show-signature", "--format=%H%x02%P%x02%at%x02%s"], Some(&(ask.join("\n") + "\n")))?;
        let tree: HashMap<&str, (Vec<&str>, u64, &str)> = text
            .lines()
            .filter_map(|l| {
                let [id, up, at, subject] = l.splitn(4, '\x02').collect::<Vec<_>>()[..] else { return None };
                Some((id, (up.split(' ').collect(), at.parse().ok()?, subject)))
            })
            .collect();
        let came: HashMap<&str, u64> = self.rows.iter().filter_map(|r| if let Row::Commit(c) = r { Some((c.id.as_str(), c.came_ms)) } else { None }).collect();
        for (v, tip) in verdicts.iter_mut().zip(tips) {
            let Some(tip) = tip else { continue };
            let before = came.get(tip).copied().unwrap_or(u64::MAX).min(v.at_ms);
            let (mut open, mut done) = (vec![tip], HashSet::new());
            while let Some(id) = open.pop() {
                let Some((up, written, subject)) = tree.get(id) else { continue };
                if came.get(id).is_some_and(|c| *c < before) || !done.insert(id) {
                    continue;
                }
                v.saw.push((Oid::try_from(id.to_owned()).map_err(Fault)?, *written, (*subject).to_owned()));
                open.extend(up);
            }
        }
        Ok(())
    }
}

fn append(file: &mut File, path: &Path, rows: &[Row]) -> Result<(), Fault> {
    let mut text = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut text, row).map_err(at(path))?;
        text.push(b'\n');
    }
    let before = file.metadata().map_err(at(path))?.len();
    if let Err(e) = file.write_all(&text).and_then(|()| file.sync_data()) {
        let _ = file.set_len(before); // fail-open-allow: half a line at the end is cut off at the next opening
        return Err(at(path)(e));
    }
    Ok(())
}

/// Whole lines of a journal that were not read yet, and the byte it is read up to when that moved.
fn since(marks: &[Row], file: &Path, mut each: impl FnMut(&str)) -> Result<Option<(PathBuf, u64)>, Fault> {
    let from = marks.iter().rev().find_map(|r| if let Row::ReadTo { file: f, byte } = r { (f == file).then_some(*byte) } else { None }).unwrap_or(0);
    let mut open = File::open(file).map_err(at(file))?; // fail-open-allow: the error goes out with the path
    // A journal that is shorter than before was begun anew.
    let mut to = if open.metadata().map_err(at(file))?.len() < from { 0 } else { from };
    open.seek(SeekFrom::Start(to)).map_err(at(file))?;
    let (mut lines, mut line) = (BufReader::with_capacity(log::SCAN_BUF_BYTES, open), Vec::new());
    loop {
        line.clear();
        let read = lines.read_until(b'\n', &mut line).map_err(at(file))?;
        if line.last() != Some(&b'\n') {
            return Ok((to != from).then(|| (file.to_owned(), to)));
        }
        each(&String::from_utf8_lossy(&line));
        to += read as u64;
    }
}

const COMMIT: &str = "--format=%x01%H%x02%P%x02%at%x02%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)%x02%s%x02%b%x03";

fn commit(text: &str, came: &HashMap<&str, u64>) -> Result<Commit, Fault> {
    let torn = || Fault(format!("git told a commit that does not read: {:?}", text.chars().take(80).collect::<String>()));
    let (head, files) = text.split_once('\x03').ok_or_else(torn)?;
    let [id, up, written, seat, subject, body] = head.splitn(6, '\x02').collect::<Vec<_>>()[..] else { return Err(torn()) };
    let oid = |s: &str| Oid::try_from(s.to_owned()).map_err(Fault);
    let files = files.lines().filter_map(|l| {
        let [more, less, path] = l.splitn(3, '\t').collect::<Vec<_>>()[..] else { return None };
        // A binary file has no lines; it counts as one.
        Some((path.to_owned(), more.parse::<u64>().unwrap_or(1) + less.parse::<u64>().unwrap_or(0)))
    });
    let reverts = body.split("This reverts commit ").nth(1).filter(|_| subject.starts_with("Revert")).and_then(|r| r.get(..40)).and_then(|r| oid(r).ok());
    let message = format!("{subject} {body}").to_lowercase();
    let reads = ["read after", "read-after", "review", "finding"].iter().any(|w| message.contains(w));
    Ok(Commit {
        id: oid(id)?,
        parents: up.split_whitespace().map(oid).collect::<Result<_, _>>()?,
        came_ms: came.get(id).copied().ok_or_else(torn)?,
        seat: seat.rsplit(',').next().unwrap_or_default().trim().to_owned(),
        subject: subject.to_owned(),
        written: written.parse().map_err(|_| torn())?,
        files: files.collect(),
        reverts,
        names: if reads { shas(&message).map(|(_, s)| s.to_owned()).collect() } else { Vec::new() },
    })
}

/// Words of 8 to 40 hex digits, with where they begin.
fn shas(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let hex = |w: &&str| (8..=40).contains(&w.len()) && w.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(hex).map(move |w| (w.as_ptr() as usize - text.as_ptr() as usize, w))
}

fn ms(text: &str) -> Option<u64> {
    UtcTimestamp::parse_rfc3339(text).map(|t| (t.as_unix_f64() * 1000.0) as u64)
}

/// A verdict in the journal of review rows.
fn review(line: &str) -> Option<Verdict> {
    if !line.contains("\"verdict\"") {
        return None;
    }
    let row: serde_json::Value = serde_json::from_str(line).ok()?;
    let text = |k: &str| row.get(k).and_then(serde_json::Value::as_str);
    (text("event") == Some("verdict")).then_some(())?;
    Some(Verdict { at_ms: ms(text("ts")?)?, by: text("sender")?.into(), tip: text("reviewed_tip")?.into(), word: text("polarity")?.into(), saw: Vec::new() })
}

/// The verdicts of one chat row, "TIME [ROOM] SEAT: TEXT". Only the plain form counts, a word and right after it the commit: a
/// reading that is told in prose is missed, and its change is read once more.
fn spoken(line: &str, words: &[String]) -> Vec<Verdict> {
    let parts = || {
        let (at, rest) = line.split_once(" [")?;
        let (by, text) = rest.split_once("] ")?.1.split_once(": ")?;
        // A row that answers another names that one after the seat's name.
        let by = by.split(' ').next()?;
        Some((ms(at)?, by, text.split("{row:").next().unwrap_or(text)))
    };
    let Some((at_ms, by, text)) = parts() else { return Vec::new() };
    let alone = |from: usize, to: usize| !text[..from].ends_with(|c: char| c.is_alphanumeric()) && !text[to..].starts_with(|c: char| c.is_alphanumeric());
    let mut out: Vec<Verdict> = Vec::new();
    for word in words {
        for (from, _) in text.match_indices(word.as_str()).filter(|(i, w)| *i <= START && alone(*i, i + w.len())) {
            let end = from + word.len();
            for (_, tip) in shas(text).filter(|(i, _)| (end..=end + NEAR).contains(i)) {
                if !out.iter().any(|v| v.tip == tip) {
                    out.push(Verdict { at_ms, by: by.into(), tip: tip.into(), word: word.clone(), saw: Vec::new() });
                }
            }
        }
    }
    out
}

/// The door's own sentences in its row of a `fleet land read` (fleetd-gates land/next.rs): the reader's words follow them.
const DOOR: [&str; 4] = ["from another family. ", "by itself now. ", "nothing to enter. ", "enters it again. "];

/// One line of a day log, for Said. A message of many lines has its room on the first and itself whole, as JSON, on the
/// last; `room` carries the one to the other.
fn heard(line: &str, room: &mut String) -> Option<Said> {
    if let Some((at, rest)) = line.split_once(" [") {
        if ms(at).is_some() {
            *room = rest.split(']').next().unwrap_or_default().to_owned();
        }
    }
    let (_, row) = line.rsplit_once(" {row:{")?;
    let row: serde_json::Value = serde_json::from_str(&format!("{{{}", row.trim_end().strip_suffix('}')?)).ok()?;
    let word = |k: &str| row.get(k).and_then(serde_json::Value::as_str);
    let (from, text) = (word("from")?, word("text")?);
    let line_of = text.strip_prefix("fleet land read, ").filter(|_| from == "auto-land");
    let (by, tips, file) = if let Some(told) = line_of {
        let (by, what) = told.split_once(": ")?.1.split_once(" has read ")?;
        if what.split(' ').nth(1) == Some("whole") {
            return None;
        }
        let tip = shas(what).map(|(_, s)| s).find(|s| s.len() == 40)?;
        let door = DOOR.iter().filter_map(|end| what.find(end).map(|i| i + end.len())).max();
        let words = door.map(|i| &what[i..]).or_else(|| what.split_once(") of ")?.1.split_once(". ").map(|(_, words)| words));
        (by, vec![tip.to_owned()], words.is_some_and(unread::names_file))
    } else {
        let tips: Vec<String> = shas(text).filter(|(_, s)| s.len() >= 10).map(|(_, s)| s.to_owned()).collect();
        if tips.is_empty() || !unread::names_file(text) {
            return None;
        }
        (from, tips, true)
    };
    Some(Said { at_ms: ms(word("ts")?)?, room: room.clone(), by: by.split(' ').next()?.to_owned(), tips, line: line_of.is_some(), file })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{Answer, ChangeId, Check, Landed, Place, Proof, TestId, Touched};
    use crate::log::{Log, Rows};

    // danger: false-green: a typed line is counted as a reading of the code, or a reading with its finding as typed
    #[test]
    fn a_read_line_is_bare_when_neither_it_nor_a_row_beside_it_names_a_file() {
        let row = |from: &str, at: &str, text: &str| {
            let json = serde_json::json!({"from": from, "text": text, "ts": at});
            format!("{at} [shop] {from}: {text} {{row:{json}}}\n")
        };
        let tip = |c: char| c.to_string().repeat(40);
        let read = |by: &str, c: char, words: &str| {
            let text = format!("fleet land read, shop: {by} (g) has read lane/x.y ({}) of ann it was refused only for want of this, and goes in by itself now. {words}", tip(c));
            row("auto-land", "2026-01-01T10:00:00Z", text.trim_end())
        };
        let lines = [
            read("bare", 'a', "READ FIRST AGREED, all good, e.g. 9/10 of 1.5"),
            read("path", 'b', "src/lib.rs:12 drops the error"),
            read("none", 'c', "nothing found in Makefile"),
            read("beside", 'd', ""),
            row("beside", "2026-01-01T10:09:00Z", &format!("{}: main.go:4 leaks", &tip('d')[..10])),
            read("far", 'e', ""),
            row("far", "2026-01-01T10:11:00Z", &format!("{}: main.go:4 leaks", &tip('e')[..10])),
        ];
        let mut room = String::new();
        let rows: Vec<Row> = lines.iter().filter_map(|l| heard(l, &mut room).map(Row::Said)).collect();
        let (a, e) = (tip('a'), tip('e'));
        assert_eq!(unread::bare_reads(&rows), HashSet::from([("bare", a.as_str()), ("far", e.as_str())]), "{rows:?}");
    }

    // danger: false-green: unread_book fails to decode catalog-indexed Landed/Listed or PassedBatch rows in a mixed long+short log
    #[test]
    fn unread_log_entries_reads_mixed_long_and_short_rows() {
        let dir = std::env::temp_dir().join(format!("unread-book-mixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("log.jsonl");

        let make_oid = |v: u64| Oid::try_from(format!("{v:040x}")).unwrap();
        let at_head = |v: u64| Place { commit: make_oid(v + 10), tree: make_oid(v + 20), parent: make_oid(v + 9) };
        let test_a = TestId::try_from(["crate-u".to_string(), "unit".into(), "unread_one".into()]).unwrap();
        let test_b = TestId::try_from(["crate-u".to_string(), "unit".into(), "unread_two".into()]).unwrap();

        // Legacy prefix (long rows written directly).
        {
            let mut f = File::create(&path).unwrap();
            let seed = [
                Entry::new(1, 100, Event::Listed { place: at_head(1), reads: vec![(test_a.clone(), Some("d1".into())), (test_b.clone(), Some("d2".into()))], guards: vec![], gone: vec![] }),
                Entry::new(2, 110, Event::Landed(Landed { change: ChangeId("lane/legacy".into()), author: "ann".into(), place: at_head(1), touched: Touched::default(), chosen: vec![test_a.clone()], asked_at_ms: 105, waited: vec![], undoes: None })),
                Entry::new(3, 120, Event::Read { tip: make_oid(11), by: "bob".into(), family: "f".into() }),
            ];
            for e in &seed {
                writeln!(f, "{}", serde_json::to_string(e).unwrap()).unwrap();
            }
        }
        let first = unread_log_entries(&path).unwrap();
        assert_eq!(first.len(), 2, "legacy prefix holds 1 Landed + 1 Read: {first:?}");

        // Append compact rows via default Rows::open (catalog-indexed Landed.chosen + PassedBatch + Read).
        {
            let log = Rows::open(&path).unwrap();
            log.append_all(
                200,
                vec![
                    Event::Landed(Landed { change: ChangeId("lane/compact".into()), author: "cy".into(), place: at_head(2), touched: Touched::default(), chosen: vec![test_b.clone(), test_a.clone()], asked_at_ms: 190, waited: vec![], undoes: None }),
                    Event::Answered(Proof { check: Check::Test(test_a.clone()), place: at_head(2), answer: Answer::Passed, inputs: Some("d1".into()), runner: "box".into(), job: "j2".into(), started_ms: 200, ended_ms: 205, core_ms: 5 }),
                    Event::Answered(Proof { check: Check::Test(test_b.clone()), place: at_head(2), answer: Answer::Passed, inputs: Some("d2".into()), runner: "box".into(), job: "j2".into(), started_ms: 200, ended_ms: 205, core_ms: 5 }),
                    Event::Read { tip: make_oid(12), by: "dee".into(), family: "g".into() },
                ],
            )
            .unwrap();
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"passed_batch\""), "fixture must contain compact passed_batch");

        // Warm delta read over mixed long+short log must decode both Landed (including chosen) and both Read rows.
        let both = unread_log_entries(&path).unwrap();
        assert_eq!(both.len(), 4, "mixed log must yield 2 Landed + 2 Read entries: {both:?}");
        let landed2 = both.iter().find_map(|e| match &e.event {
            Event::Landed(l) if l.change.0 == "lane/compact" => Some(l),
            _ => None,
        }).unwrap();
        assert_eq!(landed2.chosen, vec![test_b, test_a]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
