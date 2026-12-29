//! The record of what is unread (unread.rs), filled from git, the review rows and the chat: each commit and each row once.

use crate::kinds::{Fault, Oid, Text};
use crate::enter::squash;
use crate::log::{self, Entry, Event, IncrementalCache};
use crate::unread::{self, Change, Commit, Count, Row, Settings, Spoken, Verdict};
use fleetd_infra::child::{bounded, QUIET_GIT};
use fleetd_infra::fs::LockGuard;
use fleetd_infra::time::UtcTimestamp;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const LAST_COUNTED_CACHE_CAP: usize = 16;
const UNREAD_ROWS_CACHE_CAP: usize = 16;

#[derive(Default)]
struct CachedUnreadRows {
    rows: Vec<Row>,
    lines: usize,
    whole_len: u64,
}

fn unread_rows_cache() -> &'static IncrementalCache<CachedUnreadRows> {
    static CACHE: OnceLock<IncrementalCache<CachedUnreadRows>> = OnceLock::new();
    CACHE.get_or_init(|| {
        IncrementalCache::new(UNREAD_ROWS_CACHE_CAP)
    })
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

pub(crate) fn unread_log_entries(log_path: &Path) -> Result<Vec<Entry>, Fault> {
    crate::heads::unread_entries(log_path)
}

type LastCounted = (u64, usize, usize, Option<u64>, Option<u64>, Option<(usize, usize)>, Option<(usize, usize, usize, usize)>);

#[derive(Default)]
struct CachedLastCounted {
    lines: usize,
    counted: Option<LastCounted>,
}

fn last_counted_cache() -> &'static IncrementalCache<CachedLastCounted> {
    static CACHE: OnceLock<IncrementalCache<CachedLastCounted>> = OnceLock::new();
    CACHE.get_or_init(|| {
        IncrementalCache::new(LAST_COUNTED_CACHE_CAP)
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
                if let Row::Counted { at_ms, unread, first, oldest_ms, oldest_first_ms, read_bare, sample } = row {
                    state.counted = Some((at_ms, unread, first, oldest_ms, oldest_first_ms, read_bare, sample));
                }
            })
        },
        |state| state.counted,
    )
}

const GIT_WALL: Duration = Duration::from_secs(300);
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
    /// The landing log itself, whose last entry the readings of the log are read up to.
    log_at: PathBuf,
    /// NAME.said.jsonl beside the record: its Said rows, and how far it has read the chat for them. Kept apart, so that
    /// a program from before them still opens the record.
    said: PathBuf,
    said_to: Vec<Row>,
    /// False once rows could not be kept: nothing after them is kept either, so the record never has a hole.
    keeps: bool,
    count: Count,
    /// How often this opening asked git: a count with nothing new on main asks once.
    pub asked_git: std::cell::Cell<usize>,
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
    if file.metadata().map_err(at(path))?.len() != len {
        file.set_len(len).map_err(at(path))?;
    }
    Ok((file, rows))
}

/// The rows of one file of the record, read without its lock: a line that is being written is not taken yet.
fn whole_rows(path: &Path) -> Result<Vec<Row>, Fault> {
    if path.is_file() { Ok(rows_of(path)?.0) } else { Ok(Vec::new()) }
}

/// What is the same row, when two calls read the same thing at once.
fn same(row: &Row) -> Option<String> {
    match row {
        Row::Commit(c) => Some(format!("c {}", c.id)),
        Row::Verdict(v) => Some(format!("v {} {} {}", v.by, v.tip, v.word)),
        Row::Said(s) => Some(format!("s {} {} {} {:?}", s.at_ms, s.by, s.room, s.tips)),
        Row::ReadTo { file, byte } => Some(format!("r {byte} {}", file.display())),
        Row::Counted { .. } => None,
    }
}

/// The rows of `new` that `there` does not hold: another call may have kept them meanwhile.
fn unkept(there: &[Row], new: &[Row]) -> Vec<Row> {
    let known: HashSet<String> = there.iter().filter_map(same).collect();
    let counted = there.iter().rev().find_map(|r| if let Row::Counted { at_ms, .. } = r { Some(*at_ms) } else { None });
    let due = |row: &Row| match row {
        Row::Counted { at_ms, .. } => counted.is_none_or(|b| at_ms.saturating_sub(b) >= BEAT_MS),
        _ => same(row).is_none_or(|key| !known.contains(&key)),
    };
    new.iter().filter(|r| due(r)).cloned().collect()
}

fn at<E: std::fmt::Display>(path: &Path) -> impl Fn(E) -> Fault + '_ {
    move |e| Fault(format!("{}: {e}", path.display()))
}

/// The rows, and the bytes of whole lines. Half a line at the end is of a process that died while it wrote.
fn rows_of(path: &Path) -> Result<(Vec<Row>, u64), Fault> {
    unread_rows_cache().read(
        path,
        |file, read_to, state| {
            scan_unread_rows(path, file, read_to, &mut state.lines, |mut row| {
                // A list as it is read has room for four at the least, and most of these hold one.
                match &mut row {
                    Row::Commit(c) => {
                        c.parents.shrink_to_fit();
                        c.files.shrink_to_fit();
                    }
                    Row::Verdict(v) => v.saw.shrink_to_fit(),
                    Row::Said(s) => s.tips.shrink_to_fit(),
                    Row::ReadTo { .. } | Row::Counted { .. } => {}
                }
                state.rows.push(row);
            })?;
            unread::drop_spent(&mut state.rows);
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
        // Only the first rank is owed, with the day's sample beside it: nobody owes a read of the rest, and a
        // total would be read as a debt.
        Ok(counted) => counted
            .map_or("RED: what is unread was never counted whole".into(), |(at_ms, _unread, first, _oldest_ms, oldest_first_ms, read_bare, sample)| {
                let min = |ms: u64| now_ms.saturating_sub(ms) / 60_000;
                // The age of the oldest of the first rank, and only of it: a record from before holds none.
                let oldest = if first == 0 {
                    String::new()
                } else {
                    oldest_first_ms.map_or(", its oldest not known".into(), |o| format!(", the oldest {} h", min(o) / 60))
                };
                let still = if min(at_ms) >= 60 { "RED: nobody counts: " } else { "" };
                let read = read_bare.map_or(String::new(), |(read, bare)| format!("; read in time {read}, of them bare {bare}"));
                let drawn = sample.map_or(String::new(), |(t, tu, y, yu)| format!("; sample today {t} ({tu} unread), yesterday {y} ({yu} unread)"));
                let list = if first == 0 { "" } else { "; list: fleet land unread" };
                format!("{still}{first} changes of the first rank unread by another family{oldest}{read}{drawn}; counted {} min ago{list}", min(at_ms))
            }),
    }
}

/// What the record holds: its rows, how far it has read the chat, where that stands, and the log.
type Held = (Vec<Row>, Vec<Row>, PathBuf, Vec<Entry>);

fn held(log: &Path) -> Result<Held, Fault> {
    let mut rows = whole_rows(&of(log))?;
    let said = log.with_extension("said.jsonl");
    let (said_to, heard): (Vec<Row>, Vec<Row>) = whole_rows(&said)?.into_iter().partition(|r| matches!(r, Row::ReadTo { .. }));
    rows.extend(heard);
    // Without an engine there is no log: nobody has anything in hand then. The tip a change was asked
    // with stands only in the lifecycle rows, which the count joins to the landing: they are merged in
    // by sequence so the log it walks stays one order.
    let mut entries = if log.is_file() { unread_log_entries(log)? } else { Vec::new() };
    if log.is_file() {
        let asked = crate::heads::with_lifecycle(log, true, |rows| rows.iter().filter(|e| matches!(e.event, Event::Asked(_))).cloned().collect::<Vec<_>>())?;
        entries.extend(asked);
        entries.sort_by_key(|e| e.seq);
    }
    Ok((rows, said_to, said, entries))
}

/// The count by what the record and the log hold now: nothing is filled or kept and git is not asked. A commit of main
/// that no opening of the book has kept yet is not in it.
pub fn kept(s: &Settings, log: &Path, now_ms: u64) -> Result<Count, Fault> {
    let (rows, _, _, entries) = held(log)?;
    Ok(unread::count(&rows, &entries, s, now_ms))
}

/// The changes a name means: those whose own id begins so; only when there is none, those carrying a commit that does.
fn meant(name: &str, changes: impl Iterator<Item = Change>) -> Vec<Change> {
    let fits = |id: &Oid| name.len() >= 7 && id.as_str().starts_with(name);
    let (own, carried): (Vec<_>, Vec<_>) = changes.filter(|c| fits(&c.id) || c.commits.iter().any(fits)).partition(|c| fits(&c.id));
    if own.is_empty() { carried } else { own }
}

impl<'a> Book<'a> {
    /// Reads the record and brings it up to main. `project` names the draw of the day's sample. Nothing is locked while
    /// the log, the record, git and the chat are read; the lock is taken only to keep what is new, and whoever holds it is
    /// not waited for: the answer is the same, and the next call keeps the rows.
    pub fn open(s: &'a Settings, log: &Path, project: &str, now_ms: u64) -> Result<Self, Fault> {
        let path = of(log);
        let log_at = log.to_path_buf();
        let (rows, said_to, said, log) = held(log)?;
        let mut book = Self { s, path, rows, log, log_at, said, said_to, keeps: true, count: Count::default(), asked_git: std::cell::Cell::new(0), missing: 0 };
        book.fill()?;
        // A verdict is held against what main had when it was given, so main comes first.
        if book.missing == 0 {
            book.hear()?;
        }
        book.count = unread::count(&book.rows, &book.log, s, now_ms);
        let beat = book.counted_at();
        if book.missing == 0 && beat.is_none_or(|b| now_ms.saturating_sub(b) >= BEAT_MS) {
            let count = &book.count;
            let of_rank = count.unread.iter().filter(|c| c.rank == 0).collect::<Vec<_>>();
            let (first, oldest_first_ms) = (of_rank.len(), of_rank.iter().map(|c| c.came_ms).min());
            let oldest_ms = count.unread.iter().map(|c| c.came_ms).min();
            let read_bare = Some((count.in_time, count.bare));
            let sample = unread::sample(count, s, project, now_ms);
            let unread_of = |of: &[&unread::Landing]| of.iter().filter(|l| !l.read).count();
            let sample = (s.sample_a_day > 0).then(|| (sample.today.len(), unread_of(&sample.today), sample.yesterday.len(), unread_of(&sample.yesterday)));
            let row = Row::Counted { at_ms: now_ms, unread: count.unread.len(), first, oldest_ms, oldest_first_ms, read_bare, sample };
            book.put(vec![row])?;
        }
        Ok(book)
    }

    /// When the last count was kept.
    pub fn counted_at(&self) -> Option<u64> {
        self.rows.iter().rev().find_map(|r| if let Row::Counted { at_ms, .. } = r { Some(*at_ms) } else { None })
    }

    /// The count as this opening found it.
    pub fn count(&self) -> &Count {
        &self.count
    }

    /// Findings and weekly double-cure collisions in the project's landing log over the last 7 days.
    pub fn finding_doubles(&self, now_ms: u64) -> crate::words::FindingDoubles {
        crate::words::finding_doubles_in_week(&self.log, now_ms)
    }

    /// Read with something found whose cure is not a commit yet, in log order: (the change as it was named, who read it,
    /// why). It is the `ReadAfter` rows that hold a why and no fix, which a later `fix CHANGE COMMIT WHY` on the same
    /// change ends. A clean read (no why and no fix, as a `clean` word writes) is not among them.
    pub fn found(&self) -> Vec<(Change, String, String)> {
        let mut ended: HashSet<String> = HashSet::new();
        let mut open: Vec<(Change, String, String)> = Vec::new();
        let one = |id: &Oid| self.count.unread.iter().find(|c| &c.id == id || c.commits.iter().any(|o| o == id)).cloned();
        let change_of = |id: &Oid, commits: &[Oid]| one(id).unwrap_or_else(|| Change {
            id: id.clone(),
            came_ms: 0,
            seat: String::new(),
            subject: String::new(),
            commits: commits.to_vec(),
            lines: 0,
            dangers: BTreeSet::new(),
            rank: 0,
            engine: false,
            held: None,
        });
        for e in &self.log {
            let Event::ReadAfter { change, commits, by, fix, why, .. } = &e.event else { continue };
            let named: Vec<String> = std::iter::once(change).chain(commits).map(|o| o.as_str().to_owned()).collect();
            let over = |open: &mut Vec<(Change, String, String)>| open.retain(|(c, _, _)| !named.iter().any(|o| o == c.id.as_str()));
            if fix.is_some() {
                ended.extend(named.iter().cloned());
                over(&mut open);
            } else if !why.trim().is_empty() && !named.iter().any(|o| ended.contains(o)) {
                over(&mut open);
                open.push((change_of(change, commits), by.clone(), why.clone()));
            }
        }
        open
    }

    /// The change that `fix CHANGE COMMIT WHY` ends: the open found row the name means, which has left the unread
    /// already, else any change on main.
    pub fn found_named(&self, name: &str) -> Result<Change, Fault> {
        let mut fits = meant(name, self.found().into_iter().map(|(c, ..)| c));
        match fits.len() {
            1 => Ok(fits.remove(0)),
            0 => self.named(name),
            n => Err(Fault(format!("{name} fits {n} changes whose cure is under way: {}. Next: name the one that is meant", fits.iter().map(|c| c.id.as_str()).collect::<Vec<_>>().join(", ")))),
        }
    }

    /// The one change on main that the name means: every landing of the project,
    /// read or not, drawn or not. found, clean and fix take any change on main; the sample decides only who is asked.
    pub fn named(&self, name: &str) -> Result<Change, Fault> {
        let mut found = meant(name, self.count.unread.iter().cloned());
        if found.is_empty() {
            let of_landing = |l: &crate::unread::Landing| Change {
                id: l.id.clone(),
                came_ms: l.came_ms,
                seat: l.seat.clone(),
                subject: l.subject.clone(),
                commits: l.commits.clone(),
                lines: 0,
                dangers: l.dangers.clone(),
                rank: l.rank,
                engine: false,
                held: None,
            };
            let by_id = |id: &str| meant(id, self.count.landings.iter().map(of_landing));
            found = by_id(name);
            if found.is_empty() {
                if let Some(landed) = self.landed_as(name)? {
                    found = by_id(landed.as_str());
                }
            }
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => Err(Fault(self.went_out(name).unwrap_or_else(|| format!("{name} names no change of main (at least 7 signs of its id). Next: fleet land where {name}")))),
            n => Err(Fault(format!("{name} fits {n} changes: {}. Next: name the one that is meant", found.iter().map(|c| c.id.as_str()).collect::<Vec<_>>().join(", ")))),
        }
    }

    /// The commit on main that the tip a lane was asked with landed as, by the landing log: a tip that only joins main holds
    /// nothing to read, and one that was squashed is not on main.
    fn landed_as(&self, name: &str) -> Result<Option<&Oid>, Fault> {
        if !crate::desk::is_sha(name) {
            return Ok(None);
        }
        let mut asked = HashMap::new();
        let mut tips = BTreeSet::new();
        let mut landed = None;
        for e in &self.log {
            match &e.event {
                Event::Asked(c) if c.through.is_none() => drop(asked.insert(&c.id, &c.tip)),
                Event::Landed(l) => {
                    if let Some(tip) = asked.remove(&l.change).filter(|tip| tip.as_str().starts_with(name)) {
                        tips.insert(tip.clone());
                        landed = Some(&l.place.commit);
                    }
                }
                _ => {}
            }
        }
        if tips.len() > 1 {
            return Err(crate::desk::two_fit(name, &tips));
        }
        Ok(landed)
    }

    /// What is said of a change that went out of main: no reading is owed of it any more, and by which commit it went.
    fn went_out(&self, name: &str) -> Option<String> {
        let full = self.commit(name).ok().filter(|_| name.len() >= 7)?;
        let after = self.git(&["rev-list", "--topo-order", "--reverse", "--ancestry-path", &format!("{}..{}", full.as_str(), self.s.main)], None).ok()?;
        let landings: Vec<_> = self.log.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None }).collect();
        let (at, landed) = std::iter::once(full.as_str()).chain(after.lines()).find_map(|c| landings.iter().enumerate().find(|(_, l)| l.place.commit.as_str() == c))?;
        let Some(out) = landings[at..].iter().find(|l| landed.undoes.is_none() && l.undoes.as_ref() == Some(&landed.change)) else {
            return self.carried_by(name, full.as_str(), &landed.place);
        };
        Some(format!("{name} is not on main: {} was taken out by {}, so no reading of it is owed. Once it lands again it is read as that landing. Next: fleet land where {name}",
            landed.change.0, &out.place.commit.as_str()[..12]))
    }

    /// A commit a landing brought in that is no change itself (a lane's merge of main): the changes that landing carried.
    fn carried_by(&self, name: &str, full: &str, place: &crate::kinds::Place) -> Option<String> {
        let range = format!("{}..{}", place.parent.as_str(), place.commit.as_str());
        let brought = self.git(&["rev-list", &range], None).ok()?;
        brought.lines().any(|c| c == full).then_some(())?;
        let ids: BTreeSet<&str> = brought.lines().flat_map(|c| {
            let unread = self.count.unread.iter().filter(move |u| u.id.as_str() == c || u.commits.iter().any(|o| o.as_str() == c)).map(|u| u.id.as_str());
            unread.chain(self.count.landings.iter().filter(move |l| l.id.as_str() == c || l.commits.iter().any(|o| o.as_str() == c)).map(|l| l.id.as_str()))
        }).collect();
        (!ids.is_empty()).then(|| format!("{name} is no change by itself: the landing {} brought it in, and that carried {}. Next: name the one that is meant",
            &place.commit.as_str()[..12], ids.into_iter().collect::<Vec<_>>().join(", ")))
    }

    /// The full id of a commit this clone has. A name it does not hold says WHICH of the two commits that is: `--quiet`
    /// gives Git no words of its own, so an empty Fault ends at the colon, and the words are said here.
    pub fn commit(&self, name: &str) -> Result<Oid, Fault> {
        let id = self.git(&["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{name}^{{commit}}")], None)
            .map_err(|why| {
                let said = why.0.trim_end().trim_end_matches(':');
                Fault(format!("{name} is the commit you named, not the change's: this store does not hold it ({said}). The cure has to be on main first: land it (fleet land enter), then run this again"))
            })?;
        Oid::try_from(id.trim().to_owned()).map_err(Fault)
    }

    fn put(&mut self, rows: Vec<Row>) -> Result<(), Fault> {
        let path = self.path.clone();
        self.keep(&path, &rows)?;
        self.rows.extend(rows);
        Ok(())
    }

    /// Appends to one file of the record under its lock, which nothing else is done under.
    fn keep(&mut self, path: &Path, rows: &[Row]) -> Result<(), Fault> {
        if !self.keeps {
            return Ok(());
        }
        let lock = self.path.with_extension("lock");
        let _lock = match LockGuard::try_exclusive(&lock) {
            Ok(held) => held,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                self.keeps = false;
                return Ok(());
            }
            Err(e) => return Err(at(&lock)(e)),
        };
        let (mut file, there) = opened(path)?;
        let new = unkept(&there, rows);
        if new.is_empty() { Ok(()) } else { append(&mut file, path, &new) }
    }

    fn git(&self, args: &[&str], stdin: Option<&str>) -> Result<String, Fault> {
        let mut cmd = Command::new("git");
        cmd.args(QUIET_GIT).arg("-C").arg(&self.s.repo).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null");
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"] {
            cmd.env_remove(name);
        }
        self.asked_git.set(self.asked_git.get() + 1);
        let ran = bounded(&mut cmd, stdin.map(str::as_bytes), GIT_WALL).map_err(|e| Fault(format!("git: {e}")))?;
        if ran.ok() { Ok(ran.out_text()) } else { Err(Fault(format!("git {} in {}: {}", args.first().unwrap_or(&""), self.s.repo.display(), ran.err_text().trim()))) }
    }

    /// Main's heads with their times, the oldest first: what this clone saw of main, else main's own line. `few`: the
    /// newest so many, which holds every head that so many new commits can have come with.
    fn heads(&self, few: Option<usize>) -> Result<Vec<(u64, String)>, Fault> {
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
        let limit = few.map(|n| format!("--max-count={n}"));
        let ask = |words: &[&str]| {
            let mut all = words.to_vec();
            all.extend(limit.as_deref());
            all.extend([self.s.main.as_str(), "--"]);
            self.git(&all, None)
        };
        let seen = pairs(ask(&["reflog", "show", "--date=unix", "--format=%H %gd"]).unwrap_or_default()); // fail-open-allow: a clone without a reflog has main's own line
        let unique = seen.iter().map(|(_, id)| id.as_str()).collect::<HashSet<_>>().len();
        let enough = few.is_some_and(|n| unique >= n) || seen.first().is_some_and(|(at, _)| *at <= self.s.since_ms);
        if enough { Ok(seen) } else { Ok(pairs(ask(&["log", "--first-parent", "--format=%H {%ct}"])?)) }
    }

    fn base(&self, heads: &[(u64, String)]) -> Option<String> {
        heads.iter().rev().find(|(at, _)| *at <= self.s.since_ms).map(|(_, id)| id.clone())
    }

    /// Every commit of main since the start that the record has not.
    fn fill(&mut self) -> Result<(), Fault> {
        let began = Instant::now();
        let known: HashSet<&str> = self.rows.iter().filter_map(|r| if let Row::Commit(c) = r { Some(c.id.as_str()) } else { None }).collect();
        // Commits are kept parents first, so with main's tip in the record there is nothing to look for.
        if known.contains(self.commit(&self.s.main)?.as_str()) {
            return Ok(());
        }
        // Only a commit already sealed by a completed fill (`Row::Counted` is written only when `missing == 0`) is
        // guaranteed to sit on main's line past `since_ms` and dominate `base`. A partial fill (`fill_ms`) can stop on a
        // side-branch commit forked before `since_ms`, where `^last` alone would walk pre-`since_ms` history on main.
        let anchor = self
            .rows
            .iter()
            .rposition(|r| matches!(r, Row::Counted { .. }))
            .and_then(|at| self.rows[..at].iter().rev().find_map(|r| if let Row::Commit(c) = r { Some(c.id.to_string()) } else { None }));
        let last = self.rows.iter().rev().find_map(|r| if let Row::Commit(c) = r { Some(c.id.to_string()) } else { None });
        let mut ask = vec!["rev-list".to_owned(), "--topo-order".into(), "--reverse".into(), "--parents".into(), self.s.main.clone()];
        let mut heads = Vec::new();
        match &anchor {
            Some(anc) => {
                ask.push(format!("^{anc}"));
                if let Some(last) = last.as_deref().filter(|l| *l != anc.as_str()) {
                    ask.push(format!("^{last}"));
                }
            }
            None => {
                heads = self.heads(None)?;
                ask.extend(self.base(&heads).map(|b| format!("^{b}")));
            }
        }
        let listed = self.git(&ask.iter().map(String::as_str).collect::<Vec<_>>(), None)?;
        if anchor.is_some() {
            heads = self.heads(Some(listed.lines().count() + 1))?;
        }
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
        // One that no head of this clone's memory explains is counted when a later head does.
        let new: Vec<&str> = listed.lines().map(|l| l.split(' ').next().unwrap_or(l)).filter(|id| !known.contains(id) && came.contains_key(id)).collect();
        self.missing = new.len();
        let landed = |e: &Entry| if let Event::Landed(l) = &e.event { Some((l.place.commit.to_string(), l.author.clone())) } else { None };
        let by: HashMap<String, String> = self.log.iter().filter_map(landed).collect();
        for some in new.chunks(self.s.at_once.max(1)) {
            let text = self.git(&["log", "--no-walk=unsorted", "--stdin", "--no-show-signature", "--no-renames", "--remerge-diff", "--numstat", COMMIT], Some(&(some.join("\n") + "\n")))?;
            let rows = text.split('\x01').skip(1).map(|t| commit(t, &came, &by).map(Row::Commit)).collect::<Result<Vec<_>, _>>()?;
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

    /// What each reading said of what it opened, from the landing log: each `Read` past the last entry read (its number
    /// kept as a mark in the one file of the marks) that holds its own `said`, and that last number.
    fn reads_told(&self) -> (Vec<Row>, u64) {
        let seen = self.said_to.iter().filter_map(|r| if let Row::ReadTo { file, byte } = r { (file == &self.log_at).then_some(*byte) } else { None }).max().unwrap_or(0);
        let last = self.log.iter().map(|e| e.seq).max().unwrap_or(0);
        let said = self.log.iter().filter(|e| e.seq > seen).filter_map(|e| match &e.event {
            // As `heard` does: what the log compares is the first word of the name, not the name whole (unread.rs:421).
            Event::Read { tip, by, said: Some(s), .. } => Some(Spoken { at_ms: e.at_ms, room: s.room.as_str().into(), by: by.split(' ').next().unwrap_or(by).into(), tips: vec![tip.to_string()], line: true, file: s.file }),
            _ => None,
        }).filter(|s| s.at_ms >= self.s.since_ms).map(Row::Said).collect();
        (said, last)
    }

    /// The verdicts that others wrote elsewhere: review rows, and chat rows that open with one.
    fn hear(&mut self) -> Result<(), Fault> {
        let (mut found, mut marks) = (Vec::new(), Vec::new());
        let (mut said, mut said_marks) = (Vec::new(), Vec::new());
        if let Some(file) = &self.s.reviews {
            marks.push(since(&self.rows, file, |line| found.extend(review(line)))?);
        }
        let (own, last) = self.reads_told();
        said.extend(own);
        if last > 0 {
            said_marks.push(Some((self.log_at.clone(), last)));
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
            let path = self.said.clone();
            self.keep(&path, &new)?;
            self.said_to.extend(said_marks);
            self.rows.extend(said);
        }
        let mut told: HashSet<(Text, String, String)> = self.rows.iter().filter_map(|r| if let Row::Verdict(v) = r { Some((v.by.clone(), v.tip.clone(), v.word.clone())) } else { None }).collect();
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
        // The record holds all of main, so git is asked only for what a tip holds that main does not.
        let mut tree: HashMap<&str, (Vec<&str>, u64, &str)> = self
            .rows
            .iter()
            .filter_map(|r| if let Row::Commit(c) = r { Some((c.id.as_str(), (c.parents.iter().map(Oid::as_str).collect(), c.written, c.subject.as_str()))) } else { None })
            .collect();
        let mut ask: Vec<&str> = tips.iter().flatten().copied().filter(|t| !tree.contains_key(t)).collect();
        let text = if ask.is_empty() {
            String::new()
        } else {
            let not_main = format!("^{}", self.s.main);
            ask.push(&not_main);
            self.git(&["log", "--stdin", "--no-show-signature", "--format=%H%x02%P%x02%at%x02%s"], Some(&(ask.join("\n") + "\n")))?
        };
        tree.extend(text.lines().filter_map(|l| {
            let [id, up, at, subject] = l.splitn(4, '\x02').collect::<Vec<_>>()[..] else { return None };
            Some((id, (up.split(' ').collect(), at.parse().ok()?, subject)))
        }));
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
                v.saw.push((Oid::try_from(id.to_owned()).map_err(Fault)?, *written, (*subject).into()));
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

/// `by` is whose each landing of the log is: the one commit of a squashed change keeps no trailer of its author's.
fn commit(text: &str, came: &HashMap<&str, u64>, by: &HashMap<String, String>) -> Result<Commit, Fault> {
    let torn = || Fault(format!("git told a commit that does not read: {:?}", text.chars().take(80).collect::<String>()));
    let (head, files) = text.split_once('\x03').ok_or_else(torn)?;
    let [id, up, written, seat, subject, body] = head.splitn(6, '\x02').collect::<Vec<_>>()[..] else { return Err(torn()) };
    let oid = |s: &str| Oid::try_from(s.to_owned()).map_err(Fault);
    let files = files.lines().filter_map(|l| {
        let [more, less, path] = l.splitn(3, '\t').collect::<Vec<_>>()[..] else { return None };
        // A binary file has no lines; it counts as one.
        Some((path.into(), more.parse::<u64>().unwrap_or(1) + less.parse::<u64>().unwrap_or(0)))
    });
    let reverts = body.split("This reverts commit ").nth(1).filter(|_| subject.starts_with("Revert")).and_then(|r| r.get(..40)).and_then(|r| oid(r).ok());
    let message = format!("{subject} {body}").to_lowercase();
    let reads = ["read after", "read-after", "review", "finding"].iter().any(|w| message.contains(w));
    Ok(Commit {
        id: oid(id)?,
        parents: up.split_whitespace().map(oid).collect::<Result<_, _>>()?,
        came_ms: came.get(id).copied().ok_or_else(torn)?,
        seat: Some(seat.rsplit(',').next().unwrap_or_default().trim()).filter(|s| !s.is_empty()).map(str::to_owned).or_else(|| squash::line(body).and_then(|(_, tip)| tip).and_then(|_| by.get(id).cloned())).unwrap_or_default().into(),
        subject: subject.into(),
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
const DOOR: [&str; 5] = ["from another family. ", "by itself now. ", "nothing to enter. ", "enters it again. ", "lifts it. "];

/// One line of a day log, for Said. A message of many lines has its room on the first and itself whole, as JSON, on the
/// last; `room` carries the one to the other.
fn heard(line: &str, room: &mut String) -> Option<Spoken> {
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
    Some(Spoken { at_ms: ms(word("ts")?)?, room: room.as_str().into(), by: by.split(' ').next()?.into(), tips, line: line_of.is_some(), file })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{Answer, ChangeId, Check, Landed, Place, Proof, TestId, Touched};
    use crate::log::{Log, Rows};

    // danger: false-green: a seat of the author's own family is given a squashed change to read, and its reading counts
    #[test]
    fn a_squash_landing_is_its_authors_by_the_log() {
        let id = "a".repeat(40);
        let came = HashMap::from([(id.as_str(), 1)]);
        let by = HashMap::from([(id.clone(), "ann".to_owned())]);
        let seat = |record: &str| commit(&format!("{id}\x02\x021\x02\x02Count\x02Why.\n\nLand-Record: {record}\x03"), &came, &by).unwrap().seat;
        // A commit that takes a change out has no tip, and is nobody's to have written.
        assert_eq!((seat(&format!("2 {id}")), seat("2")), ("ann".into(), "".into()));
    }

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
        let bare = HashSet::from([("bare", a.as_str()), ("far", e.as_str())]);
        assert_eq!(unread::bare_reads(&rows), bare, "{rows:?}");
        // A day later what is held of them still gives that answer: only the row that was too far from its line is let go.
        let mut left = rows.clone();
        left.extend(heard(&row("other", "2026-01-02T10:00:00Z", &format!("{}: main.go:4 leaks", tip('f'))), &mut room).map(Row::Said));
        unread::drop_spent(&mut left);
        assert_eq!((unread::bare_reads(&left), left.len()), (bare, rows.len()), "{left:?}");
        let log = std::env::temp_dir().join(format!("read-said-{}.jsonl", std::process::id()));
        let rows_of = crate::log::Rows::open(&log).unwrap();
        let said = |file: bool| Some(unread::Said { room: "shop".into(), file });
        let oid = |c: char| crate::kinds::Oid::try_from(c.to_string().repeat(40)).unwrap();
        rows_of.append_all(1_700_000_000_000, vec![
            Event::Read { tip: oid('a'), by: "bare".into(), family: "g".into(), said: None , why: None},
            Event::Read { tip: oid('b'), by: "path".into(), family: "g".into(), said: said(true) , why: None},
            Event::Read { tip: oid('c'), by: "none".into(), family: "g".into(), said: said(false) , why: None},
        ]).unwrap();
        let entries: Vec<Entry> = std::fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let settings: Settings = serde_json::from_value(serde_json::json!({"repo": std::env::temp_dir(), "main": "main", "since_ms": 0, "first": [], "last": [], "families": [], "wide": 1, "hold_ms": 0, "due_ms": 0, "words": [], "at_once": 1, "fill_ms": 60000})).unwrap();
        let book = Book { s: &settings, path: of(&log), rows: Vec::new(), log: entries, log_at: log.clone(), said: log.with_extension("said.jsonl"), said_to: vec![Row::ReadTo { file: log.clone(), byte: 1 }], keeps: false, count: Count::default(), asked_git: std::cell::Cell::new(0), missing: 0 };
        let (told, last) = book.reads_told();
        assert_eq!(last, 3, "{told:?}");
        let told = told.iter().filter_map(|r| if let Row::Said(s) = r { Some((s.by.as_str(), s.file, s.tips[0].clone(), s.clone())) } else { None }).collect::<Vec<_>>();
        assert_eq!(told.iter().map(|(by, file, tip, _)| (*by, *file, tip.as_str())).collect::<Vec<_>>(), vec![("path", true, tip('b').as_str()), ("none", false, tip('c').as_str())], "{told:?}");
        // Both arms of the bare answer, from the log alone: one that named a file is not bare, one that named none is.
        let spoken: Vec<Row> = told.into_iter().map(|(_, _, _, s)| Row::Said(s)).collect();
        assert_eq!(unread::bare_reads(&spoken), HashSet::from([("none", tip('c').as_str())]), "{spoken:?}");
        let _ = std::fs::remove_dir_all(&log);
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
                Entry::new(2, 110, Event::Landed(Landed { change: ChangeId("lane/legacy".into()), author: "ann".into(), place: at_head(1), touched: Touched::default(), chosen: vec![test_a.clone()], asked_at_ms: 105, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None })),
                Entry::new(3, 120, Event::Read { tip: make_oid(11), by: "bob".into(), family: "f".into() , said: None , why: None}),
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
                    Event::Landed(Landed { change: ChangeId("lane/compact".into()), author: "cy".into(), place: at_head(2), touched: Touched::default(), chosen: vec![test_b.clone(), test_a.clone()], asked_at_ms: 190, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None }),
                    Event::Answered(Proof { check: Check::Test(test_a.clone()), place: at_head(2), answer: Answer::Passed, inputs: Some("d1".into()), runner: "box".into(), job: "j2".into(), started_ms: 200, ended_ms: 205, core_ms: 5 , tests_ms: 0 }),
                    Event::Answered(Proof { check: Check::Test(test_b.clone()), place: at_head(2), answer: Answer::Passed, inputs: Some("d2".into()), runner: "box".into(), job: "j2".into(), started_ms: 200, ended_ms: 205, core_ms: 5 , tests_ms: 0 }),
                    Event::Read { tip: make_oid(12), by: "dee".into(), family: "g".into() , said: None , why: None},
                ],
            )
            .unwrap();
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"passed_batch\""), "fixture must contain compact passed_batch");

        // Warm delta read over mixed long+short log must decode both Landed and both Read rows.
        let both = unread_log_entries(&path).unwrap();
        assert_eq!(both.len(), 4, "mixed log must yield 2 Landed + 2 Read entries: {both:?}");
        let landed2 = both.iter().find_map(|e| match &e.event {
            Event::Landed(l) if l.change.0 == "lane/compact" => Some(l),
            _ => None,
        }).unwrap();
        // The names of the chosen tests are most of a landing's row and no count reads them.
        assert!(landed2.chosen.is_empty(), "{:?}", landed2.chosen);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opened_clean_file_does_not_bust_unread_or_last_counted_caches_and_still_trims_torn_tail() {
        let dir = std::env::temp_dir().join(format!("unread-book-noop-trunc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");
        let path = of(&log_path);

        // Seed ~512 KiB of clean JSONL rows (Commit rows + final Counted row).
        {
            let mut f = File::create(&path).unwrap();
            let pad = "p".repeat(1024);
            for i in 1..=450u64 {
                let row = Row::Commit(Commit {
                    id: Oid::try_from(format!("{i:040x}")).unwrap(),
                    parents: Vec::new(),
                    came_ms: 1_700_000_000_000 + i * 1000,
                    seat: "ann".into(),
                    subject: format!("commit {i} {pad}").into(),
                    written: 1_700_000_000 + i,
                    files: vec![("src/lib.rs".into(), 1)],
                    reverts: None,
                    names: Vec::new(),
                });
                writeln!(f, "{}", serde_json::to_string(&row).unwrap()).unwrap();
            }
            let counted = Row::Counted {
                at_ms: 1_700_000_500_000,
                unread: 3,
                first: 1,
                oldest_ms: Some(1_700_000_000_000),
                oldest_first_ms: Some(1_700_000_000_000),
                read_bare: Some((10, 0)),
                sample: None,
            };
            writeln!(f, "{}", serde_json::to_string(&counted).unwrap()).unwrap();
        }
        let clean_len = std::fs::metadata(&path).unwrap().len();
        assert!(clean_len > 500_000, "fixture should exceed 500 KiB, got {clean_len}");
        // Backdate mtime so any no-op set_len(len) visibly advances mtime without sleeping.
        let past = std::time::SystemTime::now() - Duration::from_secs(10);
        OpenOptions::new().write(true).open(&path).unwrap().set_modified(past).unwrap();

        // Warm both caches once.
        let (_, warm_rows) = opened(&path).unwrap();
        assert_eq!(warm_rows.len(), 451);
        let first_line = last(&log_path, 1_700_000_500_000);
        assert!(first_line.contains("1 changes of the first rank"), "{first_line}");

        #[cfg(target_os = "linux")]
        let rchar_now = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };

        // Re-backdate mtime and re-warm caches once so both caches hold the backdated stamp before measuring.
        OpenOptions::new().write(true).open(&path).unwrap().set_modified(past).unwrap();
        let _ = rows_of(&path).unwrap();
        let _ = last(&log_path, 1_700_000_500_000);
        let stamp_before = crate::log::FileStamp::of(&std::fs::metadata(&path).unwrap());
        #[cfg(target_os = "linux")]
        let before = rchar_now();

        for _ in 0..4 {
            let (_, rows) = opened(&path).unwrap();
            assert_eq!(rows.len(), 451);
            let line = last(&log_path, 1_700_000_500_000);
            assert_eq!(line, first_line);
        }

        let stamp_after = crate::log::FileStamp::of(&std::fs::metadata(&path).unwrap());
        assert_eq!(stamp_before, stamp_after, "opened() on a clean file must not bump mtime/ctime");
        #[cfg(target_os = "linux")]
        {
            let delta = rchar_now().saturating_sub(before);
            assert!(
                delta < 256 * 1024,
                "4 warm opened() + last() pairs must hit incremental caches (<256 KiB probes), read {delta} B"
            );
        }

        // Torn half-line tail MUST still be truncated back to clean_len.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"commit\":{\"id\":\"torn").unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() > clean_len);
        let (_, trimmed_rows) = opened(&path).unwrap();
        assert_eq!(trimmed_rows.len(), 451);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), clean_len, "torn half-line tail must be truncated");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
