//! How fast changes land, read from the log alone: how many wait and since when, how many landed in the last hour, and
//! the time half of the day's changes took from ask to main.

use crate::desk::branch_of;
use crate::kinds::{ChangeId, Fault};
use crate::log::{Entry, Event, Tail};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

const HOUR_MS: u64 = 3_600_000;
/// A log with no entry for this long is no source: its numbers would say how it was, not how it is.
const SILENT_MS: u64 = 24 * HOUR_MS;
const DAYS: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pace {
    /// Changes asked for and not answered, and when the oldest of them was asked.
    pub waiting: u64,
    pub oldest_asked_ms: Option<u64>,
    /// Changes put on main in the last hour, by an ask and by a push past the landing system.
    pub landed_1h: u64,
    pub pushed_1h: u64,
    /// Half of the last 24 hours' asked changes were on main within this. None: none landed.
    pub half_ms: Option<u64>,
    /// The same of each UTC day before today on which one landed, as days since 1970, oldest first.
    pub half_days: Vec<(u64, u64)>,
}

/// Compact incremental pace accumulator shared inside `heads::CachedHeads` and `pace::Reader`.
#[derive(Debug, Default)]
pub(crate) struct PaceState {
    last_ms: u64,
    open: BTreeMap<String, (ChangeId, u64)>,
    /// When, and how long after its ask. None: nobody asked for it.
    landed: VecDeque<(u64, Option<u64>)>,
    /// By day, how long after its ask each change of the last DAYS days was on main.
    days: BTreeMap<u64, Vec<u64>>,
}

impl PaceState {
    pub(crate) fn take(&mut self, row: &Entry) {
        let (at_ms, event) = (row.at_ms, &row.event);
        self.last_ms = at_ms;
        let asked = event.answers().and_then(|id| self.answered(id));
        match event {
            Event::Asked(c) if c.through.is_none() => {
                drop(self.open.insert(branch_of(&c.id).to_owned(), (c.id.clone(), c.asked_at_ms)));
            }
            Event::Landed(l) if l.undoes.is_none() => {
                let took = asked.map(|at| at_ms.saturating_sub(at));
                self.landed.push_back((at_ms, took));
                while self.landed.front().is_some_and(|(at, _)| at_ms.saturating_sub(*at) >= 2 * SILENT_MS) {
                    self.landed.pop_front();
                }
                self.days.entry(at_ms / SILENT_MS).or_default().extend(took);
                while self.days.len() > DAYS {
                    self.days.pop_first();
                }
            }
            _ => {}
        }
    }

    pub(crate) fn snapshot(&self, path: &Path, now_ms: u64) -> Result<Pace, Fault> {
        let fault = |e: String| Fault(format!("no source: {e}"));
        if now_ms.saturating_sub(self.last_ms) >= SILENT_MS {
            return Err(fault(format!("{}: no entry for a day", path.display())));
        }
        let recent = || self.landed.iter().filter(|(at, _)| now_ms.saturating_sub(*at) < SILENT_MS);
        let hour = |asked: bool| recent().filter(|(at, took)| now_ms.saturating_sub(*at) < HOUR_MS && took.is_some() == asked).count() as u64;
        Ok(Pace {
            waiting: self.open.len() as u64,
            oldest_asked_ms: self.open.values().map(|(_, at)| *at).min(),
            landed_1h: hour(true),
            pushed_1h: hour(false),
            half_ms: half(recent().filter_map(|(_, took)| *took).collect()),
            half_days: self.days.range(..now_ms / SILENT_MS).filter_map(|(day, took)| Some((*day, half(took.clone())?))).collect(),
        })
    }

    pub(crate) fn approx_bytes(&self) -> u64 {
        std::mem::size_of::<Self>() as u64
            + (self.open.len() * std::mem::size_of::<(String, (ChangeId, u64))>()) as u64
            + (self.landed.capacity() * std::mem::size_of::<(u64, Option<u64>)>()) as u64
            + self.days.values().map(|v| (v.capacity() * std::mem::size_of::<u64>()) as u64).sum::<u64>()
    }

    fn answered(&mut self, id: &ChangeId) -> Option<u64> {
        let branch = branch_of(id);
        self.open.get(branch).filter(|(open, _)| open == id)?;
        self.open.remove(branch).map(|(_, at)| at)
    }
}

/// Follows one log: a look reads only what was written since the last.
#[derive(Debug, Default)]
pub struct Reader {
    tail: Tail,
    state: PaceState,
}

impl Reader {
    pub fn read(&mut self, path: &Path, now_ms: u64) -> Result<Pace, Fault> {
        if !path.extension().is_some_and(|x| x == "zst") {
            return crate::heads::pace(path, now_ms);
        }
        let fault = |e: String| Fault(format!("no source: {e}"));
        let (anew, rows) = self.tail.rows(path).map_err(|Fault(e)| fault(e))?;
        if anew {
            self.state = PaceState::default();
        }
        rows.iter().for_each(|row| self.state.take(row));
        self.state.snapshot(path, now_ms)
    }
}

fn half(mut took: Vec<u64>) -> Option<u64> {
    took.sort_unstable();
    took.get(took.len().saturating_sub(1) / 2).copied()
}
