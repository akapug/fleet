//! What is on main and nobody of another model family has read.
//!
//! It is counted from main and never from the lander: a change that came by the engine, by a plain push or by hand is owed a
//! reading all the same. So no change to the lander can end the asking; it shows as a growing number instead. Nothing waits
//! for it, and it reminds nobody: a reader asks for the next change, holds it for a while, and says what it saw.
//!
//! Who has a change in hand and what a reader saw stand in the log, written by the one process that holds it (hands.rs). What
//! is counted from outside it, each commit's facts and the verdicts given elsewhere, is kept in a file beside the log
//! (unread_book.rs), so the count goes on without an engine.
//!
//! A verdict counts for the commits it could see: what its tip held that main did not have when it was given, or, given after
//! the landing, what came in with that tip. One on a joined tip of many changes counts for the last of them alone.

use crate::desk::seat_of;
use crate::hands::Offer;
use crate::kinds::{ChangeId, Danger, Fault, Oid, Project, Text};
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
    /// Landings outside the first rank that one UTC day samples for a whole reading, picked by a hash of the
    /// project, the day and the commit so every asker sees the same ones. 0, or absent: none.
    #[serde(default)]
    pub sample_a_day: usize,
    /// [family, families]: this family reads the landings of these families as well, behind the owed ones
    /// (`fleet land unread next`). Absent or empty: as without it.
    #[serde(default)]
    pub second: BTreeMap<String, Vec<String>>,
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
    pub seat: Text,
    pub subject: Text,
    /// When its author wrote it: with the subject this is still the same after a rebase.
    pub written: u64,
    /// Files and changed lines. For a merge only what differs from the plain merge of its parents.
    pub files: Vec<(Text, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverts: Option<Oid>,
    /// Commits its message names as read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub at_ms: u64,
    pub by: Text,
    /// As it was named: a full id or the start of one.
    pub tip: String,
    pub word: String,
    /// The commits it could see, with what stays the same of each after a rebase.
    pub saw: Vec<(Oid, u64, Text)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Row {
    Commit(Commit),
    Verdict(Verdict),
    /// A source of verdicts is read up to this byte.
    ReadTo { file: PathBuf, byte: u64 },
    /// What a row of the chat opened, or did not (see bare_reads).
    Said(Spoken),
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
        /// The draws of today and yesterday: (members, of them unread by another family) for each. None: no sample then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sample: Option<(usize, usize, usize, usize)>,
    },
}

/// What a reading said of what it opened: the room its row went to, and whether its words name a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    pub room: String,
    pub file: bool,
}

/// A row of the chat about commits: the door's row of a `fleet land read`, or a row that names a commit and a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spoken {
    pub at_ms: u64,
    pub room: Text,
    pub by: Text,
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

/// Whether a verdict's word says something other than clean. A word the list does not know counts as a finding:
/// a NO nobody named still keeps the day's sample whole.
fn finding(word: &str) -> bool {
    !matches!(
        word.to_ascii_lowercase().as_str(),
        "agreed" | "agree" | "concur" | "approve" | "read after" | "read-after" | "clean" | "lgtm" | "ok" | "okay" | "ship"
    )
}

/// So near before or after its bare line a row of the same seat still says what the reading found.
const BESIDE_MS: u64 = 600_000;

impl Spoken {
    /// Whether this row of the same seat stands near its bare `line` and names the commit too.
    fn beside(&self, line: &Spoken) -> bool {
        self.room == line.room && self.at_ms.abs_diff(line.at_ms) <= BESIDE_MS && line.tips.first().is_some_and(|tip| self.tips.iter().any(|t| tip.starts_with(t.as_str())))
    }
}

/// Takes out the rows that can change no answer any more: a chat row that stands beside no `fleet land read` line
/// and is too old for one to come ([bare_reads] asks for nothing else), and each mark of a file but its last.
pub(crate) fn drop_spent(rows: &mut Vec<Row>) {
    let mut newest = 0;
    let mut lines: HashMap<&str, Vec<&Spoken>> = HashMap::new();
    for s in rows.iter().filter_map(|r| if let Row::Said(s) = r { Some(s) } else { None }) {
        newest = newest.max(s.at_ms);
        if s.line {
            lines.entry(&s.by).or_default().push(s);
        }
    }
    let mut marked: HashSet<&PathBuf> = HashSet::new();
    let mut stays: Vec<bool> = rows
        .iter()
        .rev()
        .map(|r| match r {
            Row::Said(s) => s.line || s.at_ms.saturating_add(6 * BESIDE_MS) >= newest || lines.get(s.by.as_str()).is_some_and(|all| all.iter().any(|line| s.beside(line))),
            Row::ReadTo { file, .. } => marked.insert(file),
            Row::Commit(_) | Row::Verdict(_) | Row::Counted { .. } => true,
        })
        .collect();
    rows.retain(|_| stays.pop().unwrap_or(true));
    rows.shrink_to(rows.len() + rows.len() / 8);
}

/// The readings by `fleet land read` that are bare, as (seat, commit): none of the seat's lines on the commit names a
/// file, and no row of the seat in the same room, near one of them, names the commit and a file.
pub fn bare_reads(rows: &[Row]) -> HashSet<(&str, &str)> {
    let said = || rows.iter().filter_map(|r| if let Row::Said(s) = r { Some(s) } else { None });
    let (mut lines, mut found): (Vec<&Spoken>, HashMap<&str, Vec<&Spoken>>) = (Vec::new(), HashMap::new());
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
        let key = (line.by.as_str(), tip.as_str());
        if line.file || found.get(line.by.as_str()).is_some_and(|all| all.iter().any(|s| s.beside(line))) {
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

/// One landing of main, read or not: what a day's sample is drawn from. Only the first rank is owed a reading;
/// of the rest a sample of the day is read whole instead, so the whole of it is kept here, not only the unread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    /// The change's tip: its name in the draw and in a finding.
    pub id: Oid,
    /// When it came to main. Its UTC day is the day it is sampled on.
    pub came_ms: u64,
    pub seat: String,
    pub subject: String,
    /// The kinds of danger the whole change touches.
    pub dangers: BTreeSet<String>,
    /// 0 is the first rank. The sample takes only the rest.
    pub rank: usize,
    /// Every commit it holds that was not taken out.
    pub commits: Vec<Oid>,
    /// The seats of another family that read it, first word of each. Empty while it is unread by another family.
    pub read_by: Vec<String>,
    /// The families that answered it — a ReadAfter or a `fleet land read` — of another family than its author's.
    /// Empty while none has.
    pub answered_by: Vec<String>,
    /// When a reader first said other than clean of it. None: nothing found.
    pub found_ms: Option<u64>,
    /// Every commit of it was read by another family.
    pub read: bool,
}

#[derive(Debug, Default)]
pub struct Count {
    /// Every change since the start, read or not.
    pub all: usize,
    /// The engine's first; then the riskiest first, in each rank the oldest first.
    pub unread: Vec<Change>,
    /// Every landing since the start, read or not: the days' samples are drawn from these.
    pub landings: Vec<Landing>,
    /// The engine's changes: read in time, read late or not yet though it is time, and those that still have time.
    pub in_time: usize,
    pub late: usize,
    pub not_due: usize,
    /// Of in_time: without the bare readings they were not read in time.
    pub bare: usize,
}

/// Who found a change wrong when it was on main, and why. A reader names it by a commit it brought: the merge that carried it in holds
/// nothing to read, so nobody can name that one. own: its commits, and that merge.
pub fn finding_of<'a>(log: &'a [Entry], own: &[&Oid]) -> Option<(&'a str, &'a str)> {
    log.iter().rev().find_map(|e| match &e.event {
        Event::ReadAfter { change, commits, by, family, fix, why, .. }
            if (fix.is_some() || !why.trim().is_empty())
                && !(fix.is_some() && family == crate::readers::UNKNOWN)
                && std::iter::once(change).chain(commits).any(|c| own.contains(&c)) =>
        {
            Some((by.as_str(), why.as_str()))
        }
        _ => None,
    })
}

/// A merge that is no more than its two parents joined holds nothing to read.
fn holds(c: &Commit) -> bool {
    c.parents.len() < 2 || !c.files.is_empty()
}

pub fn count(rows: &[Row], log: &[Entry], s: &Settings, now_ms: u64) -> Count {
    let commits: Vec<&Commit> = rows.iter().filter_map(|r| if let Row::Commit(c) = r { Some(c) } else { None }).collect();
    let at: HashMap<&Oid, usize> = commits.iter().enumerate().map(|(i, c)| (&c.id, i)).collect();
    let by: HashMap<&str, &str> = log
        .iter()
        .filter_map(|e| match &e.event {
            Event::Landed(l) if l.undoes.is_none() => Some((l.place.commit.as_str(), l.author.as_str())),
            _ => None,
        })
        .collect();
    let seats: Vec<&str> = commits.iter().map(|c| if c.seat.is_empty() { by.get(c.id.as_str()).copied().unwrap_or_default() } else { c.seat.as_str() }).collect();
    let mut own: BTreeMap<&str, usize> = BTreeMap::new();
    let mut rebased: HashMap<(u64, &str), usize> = HashMap::new();
    for (i, c) in commits.iter().enumerate() {
        own.insert(c.id.as_str(), i);
        rebased.insert((c.written, &*c.subject), i);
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
        let same = |p: usize| seats[p] == seats[i] && commits[p].came_ms == c.came_ms;
        let mut under = c.parents.first().and_then(|p| at.get(p)).copied().filter(|p| same(*p));
        while let Some(p) = under.filter(|p| !holds(commits[*p])) {
            under = commits[p].parents.first().and_then(|p| at.get(p)).copied().filter(|p| same(*p));
        }
        let g = under.and_then(|p| group.get(p).copied().flatten()).unwrap_or_else(|| {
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
    // Who of another family read each commit, and when a reader first said other than clean of it.
    let mut read_by: Vec<BTreeSet<String>> = vec![BTreeSet::new(); commits.len()];
    let mut found: Vec<Option<u64>> = vec![None; commits.len()];
    // The families that answered each commit: `unread.second` asks whether the reader's own family already
    // gave its verdict on a landing it reads as a second.
    let mut answered: Vec<BTreeSet<String>> = vec![BTreeSet::new(); commits.len()];
    let bare = bare_reads(rows);
    let mut answered_by = |i: usize, family: Option<&str>| {
        if let Some(f) = family.filter(|f| s.family(seats[i]) != Some(*f)) {
            answered[i].insert(f.to_owned());
        }
    };
    let mut says = |i: usize, family: Option<&str>, when: u64, typed: bool, who: &str, finding: bool| {
        if family.is_some_and(|f| s.family(seats[i]) != Some(f)) {
            read[i] = Some(read[i].map_or(when, |r| r.min(when)));
            if !typed {
                opened[i] = Some(opened[i].map_or(when, |r| r.min(when)));
            }
            read_by[i].insert(who.split(' ').next().unwrap_or(who).to_owned());
            if finding {
                found[i] = Some(found[i].map_or(when, |f| f.min(when)));
            }
        }
    };
    let mut held: HashMap<&Oid, (&str, u64)> = HashMap::new();
    let mut no_findings: Vec<(usize, u64)> = Vec::new();
    // A tip main does not hold can be the one a change was asked with: a squash puts a new commit on main
    // for it, and a read naming the asked tip is of that commit. Each ask joins the next landing of its
    // change, so a tip of an earlier landing never counts for a later one.
    let mut open: HashMap<&ChangeId, &Oid> = HashMap::new();
    let mut asked_tip: HashMap<&Oid, Vec<(u64, usize, &ChangeId)>> = HashMap::new();
    for e in log {
        match &e.event {
            Event::Asked(c) if c.through.is_none() => drop(open.insert(&c.id, &c.tip)),
            Event::Landed(l) => {
                if let (Some(tip), Some(&i)) = (open.remove(&l.change), at.get(&l.place.commit)) {
                    asked_tip.entry(tip).or_default().push((e.seq, i, &l.change));
                }
            }
            _ => {}
        }
    }
    // A tip main holds names its own work at any time. Only after landing can it also name
    // the merge's own work (tasks/15940, 15986). An absent tip still names its squash even
    // when read before landing. Use log order for both reads and findings, not seat clocks.
    let groups_of = |tip: &Oid, seq: u64| {
        let mut gs: Vec<usize> = Vec::new();
        let direct = at.get(tip).copied();
        let before: Vec<&(u64, usize, &ChangeId)> = asked_tip.get(tip).into_iter().flatten().filter(|&&(landed, _, _)| direct.is_none() || landed < seq).collect();
        // Two landings of one tip hold the same lane commits; the read names the first landing, and
        // the later one stands alone on the unread list.
        let named: Vec<usize> = match before.first() {
            Some(t) => vec![t.1],
            None => vec![],
        };
        let named = named.into_iter().filter(|&i| Some(i) != direct).chain(direct).collect::<Vec<_>>();
        for i in named {
            if let Some(g) = group[i] {
                if !gs.contains(&g) {
                    gs.push(g);
                }
            }
            if let Some(p2) = commits[i].parents.get(1).and_then(|p| at.get(p)).and_then(|pi| group[*pi]) {
                if !gs.contains(&p2) {
                    gs.push(p2);
                }
            }
        }
        gs
    };
    for e in log {
        match &e.event {
            Event::Reading { change, by, until_ms, .. } => drop(held.insert(change, (by, *until_ms))),
            Event::ReadingOver { change, .. } => drop(held.remove(change)),
            Event::ReadAfter { change, commits, by, fix, why, .. } => {
                held.remove(change);
                let finding = fix.is_some() || !why.trim().is_empty();
                commits.iter().filter_map(|c| at.get(c)).for_each(|i| says(*i, s.family(by), e.at_ms, false, by, finding));
                commits.iter().filter_map(|c| at.get(c)).for_each(|i| answered_by(*i, s.family(by)));
            }
            // One table of families for builder and reader: a seat record names some models by their seat.
            // Accept either a commit of the lane (groups) OR the merge commit on main (via its second parent).
            Event::Read { tip, by,.. } => {
                let typed = bare.contains(&(by.split(' ').next().unwrap_or(by), tip.as_str()));
                let fam = s.family(by);
                groups_of(tip, e.seq).into_iter().flat_map(|g| &groups[g]).for_each(|i| {
                    says(*i, fam, e.at_ms, typed, by, false);
                    answered_by(*i, fam);
                });
            }
            Event::Beat { did, .. } => {
                if let Some(no) = crate::words::no(did) {
                    let fam = s.family(seat_of(&no.by));
                    for i in groups_of(&no.tip, e.seq).into_iter().flat_map(|g| &groups[g]) {
                        if fam.is_some_and(|f| s.family(seats[*i]) != Some(f)) {
                            no_findings.push((*i, e.at_ms));
                        }
                    }
                }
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
                saw.into_iter().for_each(|i| says(i, s.family(&v.by), v.at_ms, false, &v.by, finding(&v.word)));
            }
            Row::Commit(_) | Row::ReadTo { .. } | Row::Said(_) | Row::Counted { .. } => {}
        }
    }
    let mut gone = vec![false; commits.len()];
    for (i, c) in commits.iter().enumerate() {
        c.names.iter().filter_map(|n| starting(n)).for_each(|named| says(named, s.family(seats[i]), c.came_ms, false, seats[i], false));
        if let Some(out) = c.reverts.as_ref().and_then(|r| at.get(r)) {
            (gone[i], gone[*out]) = (true, true);
        }
    }
    for (i, when) in no_findings {
        found[i] = Some(found[i].map_or(when, |f| f.min(when)));
    }

    // What each landing of the engine brought: all under its commit that is not under the main it stood on or an earlier one.
    let (mut engine, mut done) = (vec![false; commits.len()], vec![false; commits.len()]);
    let mut flagged_dangers: Vec<BTreeSet<String>> = vec![BTreeSet::new(); commits.len()];
    let mut flagged_urgent: Vec<bool> = vec![false; commits.len()];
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
    // A take-out and the landing it undid owe no reading, as a revert's two commits do not: what a take-out names is the
    // newest landing of its change before it, so a landing of the same change after it — a re-do — stays owed.
    let mut last_of: HashMap<&ChangeId, &Oid> = HashMap::new();
    let mut out_commits: HashSet<Oid> = HashSet::new();
    for e in log {
        let Event::Landed(l) = &e.event else { continue };
        match &l.undoes {
            Some(taken) => {
                out_commits.insert(l.place.commit.clone());
                if let Some(place) = last_of.get(taken) {
                    out_commits.insert((*place).clone());
                }
            }
            None => {
                last_of.insert(&l.change, &l.place.commit);
            }
        }
    }
    let mut out = Count { all: groups.len(), ..Count::default() };
    // The merge that carried each landing in, by the group's tip: a reader may name a change by its merge sha.
    let mut merge_of: HashMap<&Oid, Oid> = HashMap::new();
    for e in log {
        let Event::Landed(l) = &e.event else { continue };
        under(&l.place.parent, &mut done);
        let brought: Vec<usize> = under(&l.place.commit, &mut done).into_iter().filter(|i| group[*i].is_some() && !gone[*i]).collect();
        for &i in &brought {
            if let Some(g) = group[i] {
                // The last landing's merge is the one that stands: a re-do supersedes the one before it.
                merge_of.insert(&commits[groups[g][groups[g].len() - 1]].id, l.place.commit.clone());
            }
        }
        if out_commits.contains(&l.place.commit) {
            for &i in &brought {
                gone[i] = true;
            }
            continue;
        }
        for &i in &brought {
            engine[i] = true;
            if l.unread && !l.touched.dangers.is_empty() {
                for d in &l.touched.dangers {
                    flagged_dangers[i].insert(format!("{d:?}").to_lowercase());
                    if d.veto_rank() == 0 {
                        flagged_urgent[i] = true;
                    }
                }
            }
        }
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
    // By path: whether it ranks last, else the dangers it is under with their ranks. Main names the same files over and over.
    let mut marks: HashMap<&str, Marks> = HashMap::new();
    for (path, _) in commits.iter().flat_map(|c| &c.files) {
        marks.entry(path).or_insert_with(|| {
            let under = s.first.iter().enumerate().flat_map(|(r, kinds)| kinds.iter().filter(|(_, patterns)| hit(path, patterns)).map(move |(kind, _)| (r, kind)));
            (hit(path, &s.last), under.collect())
        });
    }
    let dangers_of = |files: &[&(Text, u64)]| {
        let (mut dangers, mut rank) = (BTreeSet::new(), s.first.len() + usize::from(files.is_empty()));
        for (r, kind) in files.iter().flat_map(|(path, _)| &marks[path.as_str()].1) {
            dangers.insert((*kind).clone());
            rank = rank.min(*r);
        }
        (dangers, rank)
    };
    for g in &groups {
        let alive: Vec<usize> = g.iter().copied().filter(|i| !gone[*i]).collect();
        let Some(&tip) = g.last() else { continue };
        if alive.is_empty() {
            continue;
        }
        let last = commits[tip];
        // The whole change, read or not: a day's sample is drawn from these, so its rank is of all of it.
        let every: Vec<&(Text, u64)> = alive.iter().flat_map(|i| &commits[*i].files).filter(|(path, _)| !marks[path.as_str()].0).collect();
        let (dangers, rank) = dangers_of(&every);
        // The merge that carried it in is named with it, so a reader may name the change by its merge sha.
        let mut named_commits: Vec<Oid> = alive.iter().map(|i| commits[*i].id.clone()).collect();
        if let Some(merge) = merge_of.get(&last.id) {
            if !named_commits.contains(merge) {
                named_commits.push(merge.clone());
            }
        }
        out.landings.push(Landing {
            id: last.id.clone(),
            came_ms: last.came_ms,
            seat: seats[tip].to_owned(),
            subject: last.subject.to_string(),
            dangers,
            rank,
            commits: named_commits,
            read_by: alive.iter().flat_map(|i| read_by[*i].iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect(),
            answered_by: alive.iter().flat_map(|i| answered[*i].iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect(),
            found_ms: alive.iter().filter_map(|i| found[*i]).min(),
            read: alive.iter().all(|i| read[*i].is_some()),
        });
        let left: Vec<&Commit> = g.iter().filter(|i| read[**i].is_none() && !gone[**i]).map(|i| commits[*i]).collect();
        // The record keeps what it once read in, also when the start is set later: such a change can be named, and is asked of nobody.
        if left.is_empty() || last.came_ms < s.since_ms {
            continue;
        }
        let files: Vec<&(Text, u64)> = left.iter().flat_map(|c| &c.files).filter(|(path, _)| !marks[path.as_str()].0).collect();
        let (mut dangers, mut rank) = dangers_of(&files);
        for &i in g {
            if read[i].is_none() && !gone[i] && !flagged_dangers[i].is_empty() {
                dangers.extend(flagged_dangers[i].iter().cloned());
                rank = 0;
            }
        }
        out.unread.push(Change {
            id: last.id.clone(),
            came_ms: last.came_ms,
            seat: seats[tip].to_owned(),
            subject: last.subject.to_string(),
            commits: left.iter().map(|c| c.id.clone()).collect(),
            lines: files.iter().map(|(_, n)| n).sum(),
            dangers,
            rank,
            engine: g.iter().any(|i| engine[*i]),
            held: held.get(&last.id).filter(|(_, until)| *until > now_ms).map(|(by, until)| ((*by).to_owned(), *until)),
        });
    }
    let urgent = |c: &Change| c.dangers.iter().any(|d| matches!(d.as_str(), "deletes" | "onewaymigration" | "one_way_migration"));
    out.unread.sort_by(|a, b| (!a.engine, a.rank, !urgent(a), a.came_ms, &a.id).cmp(&(!b.engine, b.rank, !urgent(b), b.came_ms, &b.id)));
    out
}

/// One flagged change that landed unread under `dangers_mode = "flag"` and has not yet been read by another family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlaggedUnread {
    pub commit: Oid,
    pub tip: Option<Oid>,
    pub change: ChangeId,
    pub author: String,
    pub dangers: BTreeSet<Danger>,
    pub danger_where: BTreeMap<Danger, String>,
    pub at_ms: u64,
    pub paths: Vec<String>,
}

/// Batched ancestry lookup: given a list of candidate commit OIDs, returns the subset that are ancestors of the target commit.
pub type AncestorLookup<'a> = dyn Fn(&[&Oid]) -> Result<std::collections::HashSet<Oid>, Fault> + 'a;

/// Reads `log_path` incrementally (lifecycle + read events) and returns every flagged unread landing
/// whose landed commit is an ancestor of the queried commit (computed in ONE batched `ancestors` lookup
/// over only the unread flagged landings and their undos), whose undo (if any) is not an ancestor of
/// that commit, and that has not yet been read by enough readers of another family.
pub fn flagged_in_log(
    log_path: &std::path::Path,
    ancestors: &AncestorLookup<'_>,
    family_of: &dyn Fn(&str) -> Option<String>,
    project: &Project,
) -> Result<Vec<FlaggedUnread>, Fault> {
    if !log_path.is_file() {
        return Ok(Vec::new());
    }
    flagged_in(&flagged_rows(log_path)?, ancestors, family_of, project)
}

fn flagged_rows(log_path: &std::path::Path) -> Result<Vec<Entry>, Fault> {
    let mut rows = crate::heads::with_lifecycle(log_path, true, |rows| rows.to_vec())?;
    for entry in crate::heads::unread_entries(log_path)? {
        if matches!(entry.event, Event::Read { .. } | Event::ReadAfter { .. }) {
            rows.push(entry);
        }
    }
    rows.sort_by_key(|e| e.seq);
    rows.dedup_by_key(|e| e.seq);
    Ok(rows)
}

/// Every flagged unread landing in `rows` whose landed commit is an ancestor of the queried commit (`ancestors`),
/// whose undo (if any) is not an ancestor of that commit, and that has not yet been read by enough readers of
/// another model family. Sorted by urgency (deletions/migrations first, then money/logins, then others), newest first.
pub(crate) fn flagged_in(
    rows: &[Entry],
    ancestors: &AncestorLookup<'_>,
    family_of: &dyn Fn(&str) -> Option<String>,
    project: &Project,
) -> Result<Vec<FlaggedUnread>, Fault> {
    let mut asked: HashMap<&ChangeId, (&Oid, &str)> = HashMap::new();
    let mut undone_by: HashMap<&ChangeId, Vec<&Oid>> = HashMap::new();
    let mut reads: HashMap<&Oid, Vec<(String, String)>> = HashMap::new();
    let mut candidates: Vec<(u64, &crate::kinds::Landed)> = Vec::new();
    for e in rows {
        match &e.event {
            Event::Asked(c) if c.through.is_none() => {
                asked.insert(&c.id, (&c.tip, c.author_family.as_str()));
            }
            Event::Landed(l) => {
                if let Some(target) = &l.undoes {
                    undone_by.entry(target).or_default().push(&l.place.commit);
                } else if l.unread && !l.touched.dangers.is_empty() {
                    candidates.push((e.at_ms, l));
                }
            }
            Event::TakenOut { change, commit, .. } => {
                undone_by.entry(change).or_default().push(commit);
            }
            Event::Read { tip, by, family, .. } => {
                reads.entry(tip).or_default().push((by.clone(), family.clone()));
            }
            Event::ReadAfter { change, commits, by, family, .. } => {
                reads.entry(change).or_default().push((by.clone(), family.clone()));
                for c in commits {
                    reads.entry(c).or_default().push((by.clone(), family.clone()));
                }
            }
            _ => {}
        }
    }
    // Filter out already-read landings BEFORE calling git, so a clear repo runs zero git subprocesses.
    let mut unread_candidates: Vec<(u64, &crate::kinds::Landed, Option<Oid>, &str)> = Vec::new();
    let mut need: Vec<&Oid> = Vec::new();
    for (at_ms, l) in candidates {
        let author = seat_of(&l.author);
        let (tip, recorded_family) = match asked.get(&l.change) {
            Some((tip, fam)) => (Some((*tip).clone()), (*fam).to_owned()),
            None => (None, crate::readers::UNKNOWN.to_owned()),
        };
        let author_family = if !crate::readers::is_unknown(&recorded_family) {
            recorded_family
        } else {
            family_of(author).unwrap_or_else(|| project.family_of(author, crate::readers::UNKNOWN))
        };
        let mut seen_readers: Vec<(String, String)> = Vec::new();
        for oid in [Some(&l.place.commit), tip.as_ref()].into_iter().flatten() {
            if let Some(list) = reads.get(oid) {
                seen_readers.extend(list.iter().cloned());
            }
        }
        seen_readers.sort();
        seen_readers.dedup();
        if crate::readers::enough(author, &author_family, &seen_readers) {
            continue;
        }
        need.push(&l.place.commit);
        if let Some(outs) = undone_by.get(&l.change) {
            need.extend(outs.iter().copied());
        }
        unread_candidates.push((at_ms, l, tip, author));
    }
    if unread_candidates.is_empty() {
        return Ok(Vec::new());
    }
    let reachable = ancestors(&need)?;
    let mut out = Vec::new();
    for (at_ms, l, tip, author) in unread_candidates {
        if !reachable.contains(&l.place.commit) {
            continue;
        }
        if undone_by.get(&l.change).is_some_and(|outs| outs.iter().any(|u| reachable.contains(*u))) {
            continue;
        }
        out.push(FlaggedUnread {
            commit: l.place.commit.clone(),
            tip,
            change: l.change.clone(),
            author: author.to_owned(),
            dangers: l.touched.dangers.clone(),
            danger_where: l.touched.danger_where.clone(),
            at_ms,
            paths: l.touched.paths.iter().take(6).cloned().collect(),
        });
    }
    let tier = |f: &FlaggedUnread| f.dangers.iter().map(|d| d.veto_rank()).min().unwrap_or(2);
    out.sort_by(|a, b| tier(a).cmp(&tier(b)).then_with(|| b.at_ms.cmp(&a.at_ms)).then_with(|| a.commit.cmp(&b.commit)));
    Ok(out)
}

/// Whether a path ranks last, and the dangers it is under with their ranks.
type Marks<'a> = (bool, Vec<(usize, &'a String)>);

/// One UTC day in milliseconds.
const DAY_MS: u64 = 86_400_000;

/// The UTC day a moment falls on.
fn day(ms: u64) -> u64 {
    ms / DAY_MS
}

/// Where a landing stands in its day's draw: a hash of the project, the day and the commit, the same in every
/// process and for every seat that asks. FNV-1a, so nothing is kept and nothing is drawn at random.
fn draw_key(project: &str, day: u64, commit: &Oid) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(project.as_bytes());
    feed(&day.to_le_bytes());
    feed(commit.as_str().as_bytes());
    h
}

/// A day's draw: the landings of that UTC day outside the first rank, in draw order, the first `n`.
fn drawn<'a>(project: &str, day: u64, of_day: &[&'a Landing], n: usize) -> Vec<&'a Landing> {
    let mut all: Vec<(u64, &Landing)> = of_day.iter().filter(|l| l.rank != 0).map(|l| (draw_key(project, day, &l.id), *l)).collect();
    all.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.as_str().cmp(b.1.id.as_str())));
    all.into_iter().take(n).map(|(_, l)| l).collect()
}

/// How many a day draws after the shrink: half for every three days in a row whose sample was read whole with
/// nothing found, never under five, and whole again at the first finding.
fn draw_size(sample_a_day: usize, clean_days: usize) -> usize {
    sample_a_day.checked_shr((clean_days / 3).min(usize::BITS as usize - 1) as u32).unwrap_or(0).max(5).min(sample_a_day)
}

/// What the sample says: the draws of today and yesterday, and the reads and findings of the last week's draws.
#[derive(Debug, Default)]
pub struct Sample<'a> {
    /// Today's draw, in draw order.
    pub today: Vec<&'a Landing>,
    /// Yesterday's.
    pub yesterday: Vec<&'a Landing>,
    /// Of the draws of the last seven days: read whole by another family, and with a finding.
    pub week_read: usize,
    pub week_found: usize,
}

/// The sample for `project` as of `now_ms`: today and yesterday by the UTC day, the same draw for every asker.
/// The size each day drew at is computed from the days before it, from the record, never kept.
pub fn sample<'a>(count: &'a Count, s: &Settings, project: &str, now_ms: u64) -> Sample<'a> {
    let mut out = Sample::default();
    if s.sample_a_day == 0 {
        return out;
    }
    let today = day(now_ms);
    let mut of_day: BTreeMap<u64, Vec<&Landing>> = BTreeMap::new();
    for l in &count.landings {
        of_day.entry(day(l.came_ms)).or_default().push(l);
    }
    // Each day's draw size follows the clean days before it: three in a row read whole with nothing found halves
    // it, and one finding anywhere in the run brings it back to whole.
    let mut clean = 0usize;
    let mut sizes: BTreeMap<u64, usize> = BTreeMap::new();
    let empty: &[&Landing] = &[];
    let members = |d: u64, n: usize| drawn(project, d, of_day.get(&d).map_or(empty, Vec::as_slice), n);
    if let Some(&first) = of_day.keys().next() {
        for d in first..=today {
            let n = draw_size(s.sample_a_day, clean);
            sizes.insert(d, n);
            // A day is clean only when its draw was read whole with nothing found: a day that drew nothing was not
            // read at all, so it breaks the run of three just as a finding does.
            let drawn_today = members(d, n);
            clean = if !drawn_today.is_empty() && drawn_today.iter().all(|l| l.read && l.found_ms.is_none()) { clean + 1 } else { 0 };
        }
    }
    out.today = members(today, sizes.get(&today).copied().unwrap_or(s.sample_a_day));
    let yesterday = today.saturating_sub(1);
    out.yesterday = members(yesterday, sizes.get(&yesterday).copied().unwrap_or(s.sample_a_day));
    for d in today.saturating_sub(6)..=today {
        for l in members(d, sizes.get(&d).copied().unwrap_or(s.sample_a_day)) {
            out.week_read += usize::from(l.read);
            out.week_found += usize::from(l.found_ms.is_some());
        }
    }
    out
}

/// What this reader may be given, in order: never a change of its own family; then, when the project's `unread.second` names this family, the landings of the last week by the families it reads as well that no seat of this family has answered.
pub fn offers(count: &Count, s: &Settings, reader: &str, now_ms: u64) -> Result<Vec<Offer>, Fault> {
    let family = s.family(reader).ok_or_else(|| Fault(format!("the family of {reader:?} is not known. Next: name it in unread.families of the project's settings")))?;
    let owed: Vec<&Change> = count.unread.iter().filter(|c| s.family(&c.seat) != Some(family)).collect();
    let Some(seconds) = s.second.get(family).filter(|seconds| !seconds.is_empty()) else {
        return Ok(owed.iter().map(|c| (c.id.clone(), c.commits.clone())).collect());
    };
    let have: HashSet<Oid> = owed.iter().map(|c| c.id.clone()).collect();
    let mut second: Vec<&Landing> = count
        .landings
        .iter()
        .filter(|l| {
            now_ms.saturating_sub(l.came_ms) <= 7 * DAY_MS
                && s.family(&l.seat) != Some(family)
                && seconds.iter().any(|g| s.family(&l.seat) == Some(g.as_str()))
                && !l.answered_by.iter().any(|f| f == family)
                && !have.contains(&l.id)
        })
        .collect();
    second.sort_by(|a, b| b.came_ms.cmp(&a.came_ms).then_with(|| b.id.as_str().cmp(a.id.as_str())));
    let split = owed.iter().rposition(|c| c.rank == 0).map_or(0, |i| i + 1);
    let mut merged: Vec<Offer> = Vec::with_capacity(owed.len() + second.len());
    merged.extend(owed[..split].iter().map(|c| (c.id.clone(), c.commits.clone())));
    merged.extend(second.into_iter().map(|l| (l.id.clone(), l.commits.clone())));
    merged.extend(owed[split..].iter().map(|c| (c.id.clone(), c.commits.clone())));
    Ok(merged)
}

/// The one line for the board. Only the first rank is owed a reading and the rest is a sample of the day, so the
/// line names those two numbers and never a total: "unread, 1,476 of 2,410" is no debt and is not shown as one.
pub fn line(count: &Count, s: &Settings, project: &str, now_ms: u64) -> String {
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
    let first = count.unread.iter().filter(|c| c.rank == 0).count();
    let oldest_first = oldest(&mut count.unread.iter().filter(|c| c.rank == 0));
    let sample = sample(count, s, project, now_ms);
    let unread_of = |of: &[&Landing]| of.iter().filter(|l| !l.read).count();
    let sampled = if s.sample_a_day == 0 {
        String::new()
    } else {
        format!(
            "; sample today {} of {} unread, yesterday {} of {}; last 7 days: read {}, found {}",
            unread_of(&sample.today),
            sample.today.len(),
            unread_of(&sample.yesterday),
            sample.yesterday.len(),
            sample.week_read,
            sample.week_found
        )
    };
    format!("{engine}; first rank unread: {first}{oldest_first}; {}; {in_hand} in hand{sampled}", per_rank.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn a_finding_read_after_folds_once() {
        let dir = std::env::temp_dir().join(format!("unread-flagged-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("proj.jsonl");
        let oid = |n: u64| Oid::try_from(format!("{n:040x}")).expect("a test oid");
        let rows = vec![
            Entry::new(1, 1_000, Event::ReadAfter { change: oid(31), commits: vec![oid(32)], by: "seat-c".to_owned(), family: "fam-c".to_owned(), fix: Some(oid(33)), why: "found a bug".to_owned() }),
            Entry::new(2, 2_000, Event::ReadAfter { change: oid(34), commits: vec![], by: "seat-d".to_owned(), family: "fam-d".to_owned(), fix: None, why: String::new() }),
        ];
        {
            let mut f = std::fs::File::create(&log_path).unwrap();
            for e in &rows {
                writeln!(f, "{}", serde_json::to_string(e).unwrap()).unwrap();
            }
        }
        let folded = flagged_rows(&log_path).unwrap();
        assert_eq!(folded.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2], "each row folds once, in log order");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
