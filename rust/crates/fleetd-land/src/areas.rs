//! Every area of a project has a clock too: when it was last read as a whole, and what landed in it since.
//!
//! An area is a part of the project (`Project::parts`: a crate, a package, a folder). Each change is right alone and the whole
//! rots all the same: the same thing twice, a part nobody calls, what a merge lost. So the standing process asks one reader
//! for the area that is owed the most, one area at a time and seldom ([Areas::due]), and `fleet land heads` names it. That
//! somebody has read it is `Event::Reread`, also when nothing was found. Nothing waits for any of this.

use crate::kinds::Oid;
use crate::log::{Entry, Event};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// What one change did in one area, and the log's number of its landing.
#[derive(Debug, Clone)]
struct Change {
    seq: u64,
    at_ms: u64,
    author: String,
    paths: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Area {
    pub folder: String,
    /// The head it was last read whole at, and when. None: never.
    pub read: Option<(Oid, u64)>,
    /// What touched it since then.
    unread: Vec<Change>,
}

impl Area {
    pub fn changes(&self) -> usize {
        self.unread.len()
    }
    pub fn files(&self) -> usize {
        self.unread.iter().flat_map(|c| &c.paths).collect::<BTreeSet<_>>().len()
    }
    /// How many of those changes each wrote. Many hands that did not see each other are where doubles come from.
    pub fn authors(&self) -> BTreeMap<&str, usize> {
        let mut all = BTreeMap::new();
        for c in &self.unread {
            *all.entry(c.author.as_str()).or_insert(0) += 1;
        }
        all
    }
    /// Who wrote the most of what is unread.
    pub fn main_author(&self) -> Option<&str> {
        self.authors().into_iter().max_by_key(|(_, n)| *n).map(|(who, _)| who)
    }
    /// The ages of its unread changes, added up: much change and long unread both count, and an area nobody touched owes nothing.
    pub fn owed_ms(&self, now_ms: u64) -> u64 {
        self.unread.iter().fold(0, |sum, c| sum.saturating_add(now_ms.saturating_sub(c.at_ms)))
    }
}

/// The one question that is open, or the last one that was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub area: String,
    pub seat: String,
    pub at_ms: u64,
    /// Who was asked before for this one and did not answer.
    #[serde(default)]
    pub passed: Vec<String>,
}

/// The areas as the log tells them, taken a row at a time, so that nothing is read twice.
#[derive(Debug, Default)]
pub struct Areas {
    all: BTreeMap<String, Area>,
    /// The number of the last landing of each commit of main: a reading counts up to what its reader saw.
    landed: HashMap<Oid, u64>,
    head: Option<Oid>,
    /// Who wrote or read something here, and when last.
    seen: BTreeMap<String, u64>,
}

/// A seat's name without what the door adds to it.
fn name(by: &str) -> &str {
    by.split(' ').next().unwrap_or(by)
}

impl Areas {
    pub fn take(&mut self, entry: &Entry) {
        match &entry.event {
            Event::Landed(l) => {
                self.landed.insert(l.place.commit.clone(), entry.seq);
                self.head = Some(l.place.commit.clone());
                self.seen.insert(name(&l.author).to_owned(), entry.at_ms);
                // A file belongs to the longest part above it, of those its own change named.
                let mut touched: BTreeMap<&str, Vec<String>> = BTreeMap::new();
                for path in &l.touched.paths {
                    let above = |f: &&String| path.strip_prefix(f.as_str()).is_some_and(|rest| rest.starts_with('/'));
                    if let Some(folder) = l.touched.parts.iter().filter(above).max_by_key(|f| f.len()) {
                        touched.entry(folder).or_default().push(path.clone());
                    }
                }
                for (folder, paths) in touched {
                    let area = self.all.entry(folder.to_owned()).or_insert_with(|| Area { folder: folder.to_owned(), ..Area::default() });
                    area.unread.push(Change { seq: entry.seq, at_ms: entry.at_ms, author: name(&l.author).to_owned(), paths });
                }
            }
            Event::Reread { area, commit, by } => {
                self.seen.insert(name(by).to_owned(), entry.at_ms);
                // What landed after the commit that was read, while it was read, is not read.
                let upto = self.landed.get(commit).copied().unwrap_or(entry.seq);
                if let Some(a) = self.all.get_mut(area) {
                    a.read = Some((commit.clone(), entry.at_ms));
                    a.unread.retain(|c| c.seq > upto);
                }
            }
            Event::Read { by,.. } | Event::ReadAfter { by, .. } => {
                self.seen.insert(name(by).to_owned(), entry.at_ms);
            }
            _ => {}
        }
    }

    /// The area owed the most. None: nothing landed in any since it was read.
    pub fn owed(&self, now_ms: u64) -> Option<&Area> {
        self.all.values().filter(|a| !a.unread.is_empty()).max_by_key(|a| a.owed_ms(now_ms))
    }

    /// Every area that holds changes, the owed by the most first.
    fn owed_by_the_most(&self, now_ms: u64) -> Vec<&Area> {
        let mut all: Vec<&Area> = self.all.values().filter(|a| !a.unread.is_empty()).collect();
        all.sort_by_key(|a| std::cmp::Reverse(a.owed_ms(now_ms)));
        all
    }

    /// The line of `fleet land heads`.
    pub fn line(&self, now_ms: u64) -> Option<String> {
        let waiting = self.all.values().filter(|a| !a.unread.is_empty()).count();
        let most = self.owed(now_ms).map_or("none".into(), |a| format!("{} ({} changes in {} files)", a.folder, a.changes(), a.files()));
        let last = self.all.values().filter_map(|a| a.read.as_ref().map(|(_, at)| (*at, &a.folder))).max();
        let last = last.map_or("never".into(), |(at, folder)| format!("{folder}, {} h ago", now_ms.saturating_sub(at) / 3_600_000));
        (!self.all.is_empty()).then(|| format!("areas: {waiting} hold changes nobody read whole; owed the most: {most}; last read: {last}"))
    }

    /// Who may be asked for this area, the best first: at work here within `window_ms`, not the one who wrote the most of it,
    /// not asked already, and of another family than that one where the families are known. The family `pairs` names for it
    /// comes first.
    pub fn readers(&self, area: &Area, passed: &[String], now_ms: u64, window_ms: u64, family: &dyn Fn(&str) -> Option<String>, pairs: &[String]) -> Vec<String> {
        let wrote = area.main_author();
        let theirs = wrote.and_then(family);
        let paired = theirs.as_deref().and_then(|t| pairs.iter().filter_map(|p| p.split_once('=')).find(|(from, _)| *from == t).map(|(_, to)| to));
        let mut all: Vec<(bool, String, &str)> = self
            .seen
            .iter()
            .filter(|(seat, at)| Some(seat.as_str()) != wrote && !passed.contains(seat) && now_ms.saturating_sub(**at) <= window_ms)
            .filter_map(|(seat, _)| {
                let own = family(seat)?;
                (Some(&own) != theirs.as_ref()).then(|| (Some(own.as_str()) != paired, fleetd_infra::crypto::sha256_hex(format!("{}:{seat}", area.folder).as_bytes()), seat.as_str()))
            })
            .collect();
        all.sort();
        all.into_iter().map(|(_, _, seat)| seat.to_owned()).collect()
    }

    /// The question to ask now, if one is owed. While one is open nothing else is asked; unanswered after `deadline_ms` it goes
    /// to the next reader, and round again when all were asked. The next area comes `every_ms` after the last question.
    /// `pick` names the reader of an area, past those given.
    pub fn due(&self, last: Option<&Ask>, now_ms: u64, every_ms: u64, deadline_ms: u64, pick: &mut dyn FnMut(&Area, &[String]) -> Option<String>) -> Option<Ask> {
        let answered = |a: &Ask, area: &Area| area.read.as_ref().is_some_and(|(_, at)| *at >= a.at_ms);
        let open = last.and_then(|a| Some((a, self.all.get(&a.area).filter(|area| !answered(a, area))?)));
        let (first, mut passed) = match open {
            Some((a, _)) if now_ms < a.at_ms.saturating_add(deadline_ms) => return None,
            Some((a, area)) => (area, a.passed.iter().chain([&a.seat]).cloned().collect()),
            None if last.is_some_and(|a| now_ms < a.at_ms.saturating_add(every_ms)) => return None,
            None => (self.owed(now_ms)?, Vec::new()),
        };
        // One reader of one area, past those given: one reader alone is asked again, and then the round goes on.
        // The round is the old body of `due`, unchanged: past every reader it resets `passed` to the last one asked and
        // asks again, and with a single reader left it asks that reader alone.
        let mut asked = |area: &Area, passed: &mut Vec<String>| -> Option<String> {
            let mut seat = pick(area, passed);
            if seat.is_none() {
                *passed = passed.pop().into_iter().collect();
                seat = pick(area, passed);
            }
            // One reader alone is asked again.
            if seat.is_none() {
                passed.clear();
                seat = pick(area, passed);
            }
            seat
        };
        if let Some(seat) = asked(first, &mut passed) {
            return Some(Ask { area: first.folder.clone(), seat, at_ms: now_ms, passed });
        }
        // The one owed the most has nobody who may answer now: go on to the next that holds changes, owed by the most too.
        let others: Vec<&Area> = self.owed_by_the_most(now_ms).into_iter().filter(|a| a.folder != first.folder).collect();
        let mut passed = Vec::new();
        let found = others.into_iter().find_map(|area| asked(area, &mut passed).map(|seat| (area, seat)));
        found.map(|(area, seat)| Ask { area: area.folder.clone(), seat, at_ms: now_ms, passed })
    }

    /// The words of the question.
    pub fn question(&self, ask: &Ask) -> Option<String> {
        let (area, head) = (self.all.get(&ask.area)?, self.head.as_ref()?);
        let read = if area.read.is_some() { "since it was last read" } else { "and nobody has read it as a whole yet" };
        Some(format!(
            "read the area {0} as a whole. {1} changes in {2} files by {3} authors landed in it {read}. The question is about the area as it stands, not about those changes: what is in it twice; what has two ways to do one thing; which file has grown past what one reader holds; what nobody calls any more; what would be simpler if it were built again. Answer with: fleet land read {4} --area {0} \"...\" (or the newer commit of main you read), and where there is something to do, name in the answer the task row or the lane you made for it. \"nothing\" is a fine answer. Nothing waits for this.",
            area.folder, area.changes(), area.files(), area.authors().len(), &head.as_str()[..12]
        ))
    }
}
