//! Whom a version refuses that the version before it served. The version on trial serves the real ones, so they are
//! the trial. The front's recorder keeps this small table beside its hour files, one row for each form of call and
//! class of caller, never a value; the trial and the watch after it ask it [`look`]. No hour file is read here.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// The table's file in the recorder's folder.
pub const TABLE: &str = "callers.json";
/// Rows kept, the longest unseen going first, and how long one nobody makes any more stays.
pub const ROWS_MAX: usize = 4000;
const UNSEEN_S: u64 = 14 * 86_400;
/// How often a call passed before, and how often it is refused now, for the refusal to be the version's and no slip.
const PASSED: u64 = 3;
const REFUSED: u64 = 2;
/// Callers one line names.
const NAMED: usize = 5;

/// One form of call by one class of caller: [passed, refused] under the versions before, and under the newest one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    pub before: [u64; 2],
    pub version: String,
    /// When the process that counted for `version` started: a front that hands over ends its calls beside the next one's.
    pub since: u64,
    pub now: [u64; 2],
    pub passed_at: u64,
    pub refused_at: u64,
    /// The refusals of the last version were left out of `before`, and nobody has passed since.
    #[serde(default)]
    pub left_out: bool,
}

impl Count {
    fn newly_refused(&self) -> bool { self.before[0] >= PASSED && self.before[1] == 0 && self.now[1] >= REFUSED && self.now[0] == 0 }

    fn take(&mut self, new: &Count, own: bool) {
        let older = new.version != self.version && new.since < self.since;
        if new.version != self.version && !older {
            // A version that refused one of our services went back for it. Its refusals are not the norm the next one is held to,
            // unless the one put back refuses the service too: then no version is to blame, and none is held for it again.
            self.left_out = own && self.newly_refused() && !self.left_out;
            if !self.left_out { add(&mut self.before, self.now); }
            (self.version, self.now) = (new.version.clone(), [0, 0]);
        }
        add(if older { &mut self.before } else { &mut self.now }, new.now);
        self.left_out &= new.now[0] == 0;
        self.since = self.since.max(new.since);
        self.passed_at = self.passed_at.max(new.passed_at);
        self.refused_at = self.refused_at.max(new.refused_at);
    }
}

fn add(to: &mut [u64; 2], more: [u64; 2]) { for (a, b) in to.iter_mut().zip(more) { *a = a.saturating_add(b); } }

/// The table, or the calls one front counted since it last wrote.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Callers {
    /// The version that wrote it last, and when that process started.
    pub version: String,
    pub since: u64,
    pub rows: BTreeMap<String, Count>,
}

impl Callers {
    pub fn new(version: String, since: u64) -> Self { Self { version, since, rows: BTreeMap::new() } }

    /// Count one answered call of `by`, the caller's unit. Past [`ROWS_MAX`] no new row begins before the next write.
    pub fn count(&mut self, by: &str, form: &str, refused: bool, at: u64) {
        let key = format!("{by}{SAYS}{form}");
        if self.rows.len() >= ROWS_MAX && !self.rows.contains_key(&key) { return; }
        let row = self.rows.entry(key).or_insert_with(|| Count { version: self.version.clone(), since: self.since, ..Count::default() });
        row.now[usize::from(refused)] += 1;
        *(if refused { &mut row.refused_at } else { &mut row.passed_at }) = at;
    }

    /// Add what was counted to the table in `folder`, and forget it here once it is written. Two fronts write during a handover,
    /// so the folder is locked; one that finds it locked keeps its counts for its next write.
    pub fn save(&mut self, folder: &Path, at: u64) -> io::Result<()> {
        let _lock = fleetd_infra::fs::LockGuard::dir_until(folder, Instant::now() + Duration::from_millis(50), Duration::from_millis(5))?;
        let path = folder.join(TABLE);
        // One that does not read is begun again: it is a count, and the look says UNKNOWN meanwhile.
        let mut table = read(&path).unwrap_or_default();
        for (key, new) in &self.rows {
            table.rows.entry(key.clone()).or_insert_with(|| Count { version: new.version.clone(), ..Count::default() }).take(new, own_service(key));
        }
        if self.since >= table.since { (table.version, table.since) = (self.version.clone(), self.since); }
        let seen = |c: &Count| c.passed_at.max(c.refused_at);
        table.rows.retain(|_, c| seen(c).saturating_add(UNSEEN_S) > at);
        if table.rows.len() > ROWS_MAX {
            let mut ages: Vec<u64> = table.rows.values().map(seen).collect();
            ages.sort_unstable();
            let past = ages[ages.len() - ROWS_MAX - 1];
            table.rows.retain(|_, c| seen(c) > past);
        }
        let text = serde_json::to_vec(&table).map_err(io::Error::other)?;
        fleetd_infra::fs::replace_unsynced(&path, &text, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| io::Error::other(e.to_string()))?;
        self.rows.clear();
        Ok(())
    }
}

/// Between the caller and the form in a row's key; no unit name holds it.
const SAYS: &str = " calls ";

/// One of our own services made the call. A pane that an agent types in is a unit too, and none of them.
fn own_service(key: &str) -> bool {
    key.split_once(SAYS).is_some_and(|(by, _)| by.ends_with(".service") && !by.starts_with("fleet-headless-pane"))
}

fn read(path: &Path) -> Result<Callers, String> {
    let raw = fleetd_infra::fs::read_regular(path).map_err(|e| e.to_string())?;
    serde_json::from_slice(&raw).map_err(|e| e.to_string())
}

/// What the table says of the version that serves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Look {
    /// It refuses one of our own services: it does not go live, or goes back.
    pub breach: Option<String>,
    /// It refuses somebody else, or the table did not read: said, and nothing is held for it.
    pub note: Option<String>,
}

/// Who that passed before is refused by `version` since `from`, and never passes.
pub fn look(path: &Path, version: &str, from: u64) -> Look {
    let unknown = |why: String| Look { breach: None, note: Some(format!("whom it newly refuses is UNKNOWN: {why}")) };
    let table = match read(path) {
        Ok(table) if table.version == version => table,
        Ok(_) => return unknown("the front has not written its table of callers yet".to_owned()),
        Err(why) => return unknown(format!("the front's table of callers did not read ({why})")),
    };
    let new = table.rows.iter().filter(|(_, c)| c.version == version && c.refused_at >= from && c.newly_refused());
    let (own, others): (Vec<_>, Vec<_>) = new.partition(|(key, _)| own_service(key));
    let said = |rows: Vec<(&String, &Count)>, who: &str| (!rows.is_empty()).then(|| {
        let named: Vec<String> = rows.iter().take(NAMED).map(|(key, c)| format!("{key} (passed {} times before, refused {} times now)", c.before[0], c.now[1])).collect();
        let more = if rows.len() > NAMED { format!(" and {} more", rows.len() - NAMED) } else { String::new() };
        format!("it refuses {who} that the versions before it served: {}{more}", named.join(", "))
    });
    Look { breach: said(own, "our own service"), note: said(others, "a caller") }
}
