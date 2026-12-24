//! Every area of a project has a clock too: when it was last read as a whole, and what landed in it since.
//!
//! An area is a part of the project (`Project::parts`: a crate, a package, a folder). Each change is right alone and the whole
//! rots all the same: the same thing twice, a part nobody calls, what a merge lost. So a reader takes the area that is owed
//! the most, asks those three questions of it whole, and lands what it removes and joins like any other change. That it has
//! read it is `Event::Reread`, also when it found nothing.

use crate::kinds::Oid;
use crate::log::{Entry, Event};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Area {
    pub folder: String,
    /// The head it was last read whole at, and when. None: never.
    pub read: Option<(Oid, u64)>,
    /// When each change that touched it since then landed.
    pub landed_ms: Vec<u64>,
    pub paths: BTreeSet<String>,
    /// Who wrote them. Many hands that did not see each other are where doubles come from.
    pub authors: BTreeSet<String>,
}

impl Area {
    /// The ages of its unread changes, added up: much change and long unread both count, and an area nobody touched owes nothing.
    pub fn owed_ms(&self, now_ms: u64) -> u64 {
        self.landed_ms.iter().fold(0, |sum, at| sum.saturating_add(now_ms.saturating_sub(*at)))
    }
}

/// The areas of `folders` as the log tells them, the one owed the most first. A file belongs to the longest folder above it.
pub fn areas(folders: &[String], log: &[Entry], now_ms: u64) -> Vec<Area> {
    let mut all: BTreeMap<&str, Area> = folders.iter().map(|f| (f.as_str(), Area { folder: f.clone(), ..Area::default() })).collect();
    let home = |path: &str| {
        let above = |f: &&String| path.strip_prefix(f.as_str()).is_some_and(|rest| rest.starts_with('/'));
        folders.iter().filter(above).max_by_key(|f| f.len()).map(String::as_str)
    };
    // By area: how far into the log its last reading goes. What landed after the commit that was read, while it was read, is not read.
    let mut read: BTreeMap<&str, usize> = BTreeMap::new();
    for (n, entry) in log.iter().enumerate() {
        let Event::Reread { area, commit, .. } = &entry.event else { continue };
        let head = log[..n].iter().rposition(|e| matches!(&e.event, Event::Landed(l) if l.place.commit == *commit));
        read.insert(area, head.unwrap_or(n));
        if let Some(a) = all.get_mut(area.as_str()) {
            a.read = Some((commit.clone(), entry.at_ms));
        }
    }
    for (n, entry) in log.iter().enumerate() {
        let Event::Landed(l) = &entry.event else { continue };
        let mut touched: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
        for path in &l.touched.paths {
            if let Some(folder) = home(path).filter(|f| read.get(f).is_none_or(|to| n > *to)) {
                touched.entry(folder).or_default().push(path);
            }
        }
        for (folder, paths) in touched {
            let area = all.entry(folder).or_default();
            area.landed_ms.push(entry.at_ms);
            area.paths.extend(paths.into_iter().cloned());
            area.authors.insert(l.author.clone());
        }
    }
    let mut all: Vec<Area> = all.into_values().collect();
    all.sort_by_key(|a| std::cmp::Reverse(a.owed_ms(now_ms)));
    all
}
