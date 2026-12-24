//! H. What is on main and nobody of another model family has read.
//!
//! It is counted from main and never from the lander: a change that came by the engine, by a plain push or by hand is owed a
//! reading all the same. So no change to the lander can end the asking; it shows as a growing number instead. Nothing waits
//! for this part, and it reminds nobody: a reader asks for the next change, holds it for a while, and says what it saw.
//!
//! Who has a change in hand and what a reader saw stand in the log, written by the one process that holds it (hands.rs). What
//! is counted from outside it, each commit's facts and the verdicts given elsewhere, is kept in a file beside the log
//! (unread_book.rs), so the count goes on without an engine.
//!
//! A verdict counts for the commits it could see: what its tip held that main did not have when it was given, or, given after
//! the landing, what came in with that tip. One on a joined tip of many changes counts for the last of them alone.

use crate::hands::Offer;
use crate::kinds::{Fault, Oid};
use crate::log::{Entry, Event};
use fleetd_infra::glob::glob_matches;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

/// What a project says about reading, under "unread" in the settings of its landing (NAME.json). There are no defaults.
#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    /// A clone whose main is kept up to date, and the name of main in it.
    pub repo: PathBuf,
    pub main: String,
    /// Changes that landed before this are not asked for.
    pub since_ms: u64,
    /// The paths that are read first: a list of ranks, each with the kinds of danger and their path patterns.
    pub first: Vec<BTreeMap<String, Vec<crate::danger::Pattern>>>,
    /// Paths that hold no running code. A change of nothing else comes last.
    pub last: Vec<crate::danger::Pattern>,
    /// [word, family]: the first word that is in a seat's name says the family of its model.
    pub families: Vec<(String, String)>,
    /// A verdict on more changes than this counts for the last one alone.
    pub wide: usize,
    /// How long a reader has a change to itself.
    pub hold_ms: u64,
    /// So long after its landing by the engine a change should have been read.
    pub due_ms: u64,
    /// The journal of review rows, and the folder of the chat's day logs. None: the project has none.
    #[serde(default)]
    pub reviews: Option<PathBuf>,
    #[serde(default)]
    pub chat: Option<PathBuf>,
    /// A chat row is a verdict when one of these words stands near its start and a commit right after it.
    #[serde(default)]
    pub words: Vec<String>,
    /// Commits asked of git in one go, and how long one call may go on filling the record.
    pub at_once: usize,
    pub fill_ms: u64,
}

impl Settings {
    /// None: unknown. Then the change is anybody's to read, and a verdict counts for nothing.
    pub fn family(&self, seat: &str) -> Option<&str> {
        let seat = seat.to_lowercase();
        self.families.iter().find(|(word, _)| seat.contains(word.as_str())).map(|(_, family)| family.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: Oid,
    pub parents: Vec<Oid>,
    /// When it came to main. Commits of one push have the same time.
    pub came_ms: u64,
    pub seat: String,
    pub subject: String,
    /// When its author wrote it: with the subject this is still the same after a rebase.
    pub written: u64,
    /// Files and changed lines. For a merge only what differs from the plain merge of its parents.
    pub files: Vec<(String, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverts: Option<Oid>,
    /// Commits its message names as read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub at_ms: u64,
    pub by: String,
    /// As it was named: a full id or the start of one.
    pub tip: String,
    pub word: String,
    /// The commits it could see, with what stays the same of each after a rebase.
    pub saw: Vec<(Oid, u64, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Row {
    Commit(Commit),
    Verdict(Verdict),
    /// A source of verdicts is read up to this byte.
    ReadTo { file: PathBuf, byte: u64 },
    /// What a row of the chat opened, or did not (see bare_reads).
    Said(Said),
    /// The count as it was then: the beat of this part, and its history. `oldest_first_ms` is the oldest of the first rank
    /// alone: a record written before this holds None, and the line then says only that it is not known.
    Counted {
        at_ms: u64,
        unread: usize,
        first: usize,
        oldest_ms: Option<u64>,
        #[serde(default)]
        oldest_first_ms: Option<u64>,
        /// The engine's changes read in time, and of them those read by bare lines alone. None: not counted then.
        #[serde(default)]
        read_bare: Option<(usize, usize)>,
    },
}

/// A row of the chat about commits: the door's row of a `fleet land read`, or a row that names a commit and a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    pub at_ms: u64,
    pub room: String,
    pub by: String,
    /// The commits as they were named: a full id or at least its first 10 signs.
    pub tips: Vec<String>,
    /// The door's row of a `fleet land read`.
    pub line: bool,
    /// Its words name an opened file.
    pub file: bool,
}

/// Whether these words say what was opened: a path with a dot-suffix or a slash, with or without a line number, or
/// "nothing found in FILE". A branch name is no file.
pub fn names_file(words: &str) -> bool {
    let letter = |s: &str| s.chars().any(|c| c.is_ascii_alphabetic());
    let path = |word: &str| {
        let word = word.split(':').next().unwrap_or_default().trim_matches(|c: char| matches!(c, '.' | '!' | '?'));
        let slashed = word.split_once('/').is_some_and(|(first, rest)| !matches!(first, "lane" | "origin") && letter(word) && !rest.is_empty());
        let suffixed = word.rsplit_once('.').is_some_and(|(stem, end)| stem.len() > 1 && end.len() <= 8 && letter(end) && end.chars().all(|c| c.is_ascii_alphanumeric()));
        slashed || suffixed
    };
    let found = words.to_lowercase().split_once("nothing found in ").is_some_and(|(_, file)| !file.trim().is_empty());
    found || words.split(|c: char| c.is_whitespace() || "(),;[]{}<>\"'`=".contains(c)).any(path)
}

/// So near before or after its bare line a row of the same seat still says what the reading found.
const BESIDE_MS: u64 = 600_000;

/// The readings by `fleet land read` that are bare, as (seat, commit): none of the seat's lines on the commit names a
/// file, and no row of the seat in the same room, near one of them, names the commit and a file.
pub fn bare_reads(rows: &[Row]) -> HashSet<(&str, &str)> {
    let said = || rows.iter().filter_map(|r| if let Row::Said(s) = r { Some(s) } else { None });
    let (mut lines, mut found): (Vec<&Said>, HashMap<&str, Vec<&Said>>) = (Vec::new(), HashMap::new());
    for s in said() {
        if s.line {
            lines.push(s);
        } else {
            found.entry(&s.by).or_default().push(s);
        }
    }
    let (mut bare, mut opened) = (HashSet::new(), HashSet::new());
    for line in lines {
        let Some(tip) = line.tips.first() else { continue };
        let beside = |s: &&Said| s.room == line.room && s.at_ms.abs_diff(line.at_ms) <= BESIDE_MS && s.tips.iter().any(|t| tip.starts_with(t.as_str()));
        let key = (line.by.as_str(), tip.as_str());
        if line.file || found.get(line.by.as_str()).is_some_and(|all| all.iter().any(beside)) {
            opened.insert(key);
        } else {
            bare.insert(key);
        }
    }
    bare.retain(|key| !opened.contains(key));
    bare
}

/// Commits that one seat put on main in one go, one upon the other. Its id is the last of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub id: Oid,
    pub came_ms: u64,
    pub seat: String,
    pub subject: String,
    /// Those nobody of another family has read.
    pub commits: Vec<Oid>,
    /// Changed lines in them, without the paths of Settings::last.
    pub lines: u64,
    pub dangers: BTreeSet<String>,
    /// 0 is read first.
    pub rank: usize,
    /// The engine landed it: such a change comes before all that is owed from other ways and times.
    pub engine: bool,
    /// Who has it in hand, and until when.
    pub held: Option<(String, u64)>,
}

#[derive(Debug, Default)]
pub struct Count {
    /// Every change since the start, read or not.
    pub all: usize,
    /// The engine's first; then the riskiest first, in each rank the oldest first.
    pub unread: Vec<Change>,
    /// The engine's changes: read in time, read late or not yet though it is time, and those that still have time.
    pub in_time: usize,
    pub late: usize,
    pub not_due: usize,
    /// Of in_time: without the bare readings they were not read in time.
    pub bare: usize,
}

/// A merge that is no more than its two parents joined holds nothing to read.
fn holds(c: &Commit) -> bool {
    c.parents.len() < 2 || !c.files.is_empty()
}

pub fn count(rows: &[Row], log: &[Entry], s: &Settings, now_ms: u64) -> Count {
    let commits: Vec<&Commit> = rows.iter().filter_map(|r| if let Row::Commit(c) = r { Some(c) } else { None }).collect();
    let at: HashMap<&Oid, usize> = commits.iter().enumerate().map(|(i, c)| (&c.id, i)).collect();
    let mut own: BTreeMap<&str, usize> = BTreeMap::new();
    let mut rebased: HashMap<(u64, &str), usize> = HashMap::new();
    for (i, c) in commits.iter().enumerate() {
        own.insert(c.id.as_str(), i);
        rebased.insert((c.written, &c.subject), i);
    }
    let starting = |name: &str| (name.len() >= 8).then(|| own.range(name..).next()).flatten().filter(|(id, _)| id.starts_with(name)).map(|(_, i)| *i);

    // Parents stand before their children in the record, so one pass is enough.
    let mut group: Vec<Option<usize>> = Vec::with_capacity(commits.len());
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, c) in commits.iter().enumerate() {
        if !holds(c) {
            group.push(None);
            continue;
        }
        let same = |p: usize| commits[p].seat == c.seat && commits[p].came_ms == c.came_ms;
        let mut under = c.parents.first().and_then(|p| at.get(p)).copied().filter(|p| same(*p));
        while let Some(p) = under.filter(|p| !holds(commits[*p])) {
            under = commits[p].parents.first().and_then(|p| at.get(p)).copied().filter(|p| same(*p));
        }
        let g = under.and_then(|p| group[p]).unwrap_or_else(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[g].push(i);
        group.push(Some(g));
    }

    // When each commit was first read by another family.
    let mut read: Vec<Option<u64>> = vec![None; commits.len()];
    // The same without the bare readings. Only the count tells them apart: a bare reading is a reading.
    let mut opened = read.clone();
    let bare = bare_reads(rows);
    let mut says = |i: usize, family: Option<&str>, when: u64, typed: bool| {
        if family.is_some_and(|f| s.family(&commits[i].seat) != Some(f)) {
            read[i] = Some(read[i].map_or(when, |r| r.min(when)));
            if !typed {
                opened[i] = Some(opened[i].map_or(when, |r| r.min(when)));
            }
        }
    };
    let mut held: HashMap<&Oid, (&str, u64)> = HashMap::new();
    for e in log {
        match &e.event {
            Event::Reading { change, by, until_ms, .. } => drop(held.insert(change, (by, *until_ms))),
            Event::ReadingOver { change, .. } => drop(held.remove(change)),
            Event::ReadAfter { change, commits, by, .. } => {
                held.remove(change);
                commits.iter().filter_map(|c| at.get(c)).for_each(|i| says(*i, s.family(by), e.at_ms, false));
            }
            // One table of families for builder and reader: a seat record names some models by their seat.
            Event::Read { tip, by, .. } => {
                let of = at.get(tip).and_then(|i| group[*i]);
                let typed = bare.contains(&(by.split(' ').next().unwrap_or(by), tip.as_str()));
                of.iter().flat_map(|g| &groups[*g]).for_each(|i| says(*i, s.family(by), e.at_ms, typed));
            }
            _ => {}
        }
    }
    for row in rows {
        match row {
            Row::Verdict(v) => {
                let tip = starting(&v.tip);
                let mut saw: Vec<usize> = v.saw.iter().filter_map(|(id, written, subject)| at.get(id).or_else(|| rebased.get(&(*written, subject.as_str())))).copied().collect();
                saw.extend(tip);
                let many: BTreeSet<usize> = saw.iter().filter_map(|i| group[*i]).collect();
                if many.len() > s.wide {
                    let last = tip.and_then(|t| group[t]);
                    saw.retain(|i| last.is_some() && group[*i] == last);
                }
                saw.into_iter().for_each(|i| says(i, s.family(&v.by), v.at_ms, false));
            }
            Row::Commit(_) | Row::ReadTo { .. } | Row::Said(_) | Row::Counted { .. } => {}
        }
    }
    let mut gone = vec![false; commits.len()];
    for (i, c) in commits.iter().enumerate() {
        c.names.iter().filter_map(|n| starting(n)).for_each(|named| says(named, s.family(&c.seat), c.came_ms, false));
        if let Some(out) = c.reverts.as_ref().and_then(|r| at.get(r)) {
            (gone[i], gone[*out]) = (true, true);
        }
    }

    // What each landing of the engine brought: all under its commit that is not under the main it stood on or an earlier one.
    let (mut engine, mut done) = (vec![false; commits.len()], vec![false; commits.len()]);
    let under = |from: &Oid, done: &mut Vec<bool>| {
        let (mut open, mut new) = (vec![from], Vec::new());
        while let Some(id) = open.pop() {
            if let Some(i) = at.get(id).copied().filter(|i| !std::mem::replace(&mut done[*i], true)) {
                new.push(i);
                open.extend(&commits[i].parents);
            }
        }
        new
    };
    let mut out = Count { all: groups.len(), ..Count::default() };
    for e in log {
        let Event::Landed(l) = &e.event else { continue };
        under(&l.place.parent, &mut done);
        let brought: Vec<usize> = under(&l.place.commit, &mut done).into_iter().filter(|i| group[*i].is_some() && !gone[*i]).collect();
        brought.iter().for_each(|i| engine[*i] = true);
        if brought.is_empty() {
            continue;
        }
        let due = e.at_ms.saturating_add(s.due_ms);
        match brought.iter().map(|i| read[*i]).collect::<Option<Vec<u64>>>() {
            Some(when) if when.iter().all(|w| *w <= due) => {
                out.in_time += 1;
                out.bare += usize::from(!brought.iter().all(|i| opened[*i].is_some_and(|w| w <= due)));
            }
            None if now_ms <= due => out.not_due += 1,
            _ => out.late += 1,
        }
    }

    let hit = |path: &str, patterns: &[crate::danger::Pattern]| patterns.iter().any(|p| glob_matches(path, p.as_str()));
    for g in &groups {
        let left: Vec<&Commit> = g.iter().filter(|i| read[**i].is_none() && !gone[**i]).map(|i| commits[*i]).collect();
        let (Some(last), false) = (g.last().map(|i| commits[*i]), left.is_empty()) else { continue };
        let files: Vec<&(String, u64)> = left.iter().flat_map(|c| &c.files).filter(|(path, _)| !hit(path, &s.last)).collect();
        let (mut dangers, mut rank) = (BTreeSet::new(), s.first.len() + usize::from(files.is_empty()));
        for (r, kinds) in s.first.iter().enumerate() {
            for (kind, _) in kinds.iter().filter(|(_, patterns)| files.iter().any(|(path, _)| hit(path, patterns))) {
                dangers.insert(kind.clone());
                rank = rank.min(r);
            }
        }
        out.unread.push(Change {
            id: last.id.clone(),
            came_ms: last.came_ms,
            seat: last.seat.clone(),
            subject: last.subject.clone(),
            commits: left.iter().map(|c| c.id.clone()).collect(),
            lines: files.iter().map(|(_, n)| n).sum(),
            dangers,
            rank,
            engine: g.iter().any(|i| engine[*i]),
            held: held.get(&last.id).filter(|(_, until)| *until > now_ms).map(|(by, until)| ((*by).to_owned(), *until)),
        });
    }
    out.unread.sort_by(|a, b| (!a.engine, a.rank, a.came_ms, &a.id).cmp(&(!b.engine, b.rank, b.came_ms, &b.id)));
    out
}

/// What this reader may be given, in order: never a change of its own family.
pub fn offers(count: &Count, s: &Settings, reader: &str) -> Result<Vec<Offer>, Fault> {
    let family = s.family(reader).ok_or_else(|| Fault(format!("the family of {reader:?} is not known. Next: name it in unread.families of the project's settings")))?;
    Ok(count.unread.iter().filter(|c| s.family(&c.seat) != Some(family)).map(|c| (c.id.clone(), c.commits.clone())).collect())
}

/// The one line for the board.
pub fn line(count: &Count, s: &Settings, now_ms: u64) -> String {
    let hours = |c: &Change| now_ms.saturating_sub(c.came_ms) as f64 / 3_600_000.0;
    let dangers = s.first.len();
    let oldest = |it: &mut dyn Iterator<Item = &Change>| it.map(hours).fold(None, |a: Option<f64>, h| Some(a.map_or(h, |a| a.max(h)))).map_or(String::new(), |h| format!(", the oldest {h:.1} h"));
    let per_rank: Vec<String> = (0..dangers)
        .map(|r| {
            let of = || count.unread.iter().filter(move |c| c.rank == r);
            let kinds: Vec<&str> = s.first[r].keys().map(String::as_str).collect();
            format!("{} touch {}{}", of().count(), kinds.join("/"), oldest(&mut of()))
        })
        .collect();
    let in_hand = count.unread.iter().filter(|c| c.held.is_some()).count();
    let engine = format!("landings in the log: {} read within {} min, of them bare {}, {} late, {} not due yet", count.in_time, s.due_ms / 60_000, count.bare, count.late, count.not_due);
    format!("{engine}; unread by another family: {} of {} changes{}; {}; {in_hand} in hand", count.unread.len(), count.all, oldest(&mut count.unread.iter()), per_rank.join("; "))
}
