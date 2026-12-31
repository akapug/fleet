//! Who has which change in hand to read it after it landed. Only the process that holds the log writes this down, so two readers
//! never get the same change; what there is to read comes from the asker, who counted it from main (unread.rs).

use crate::kinds::{Fault, Oid};
use crate::log::{Event, Log};
use std::collections::BTreeMap;

/// A change of main by its last commit, with the commits of it that nobody of another family has read.
pub type Offer = (Oid, Vec<Oid>);

#[derive(Debug, Default)]
pub struct Hands {
    read_to: u64,
    held: BTreeMap<Oid, (String, u64)>,
}

impl Hands {
    fn catch_up(&mut self, log: &dyn Log) -> Result<(), Fault> {
        for e in log.after(self.read_to, usize::MAX)? {
            self.read_to = e.seq;
            match e.event.clone() {
                Event::Reading { change, by, until_ms, .. } => drop(self.held.insert(change, (by, until_ms))),
                Event::ReadAfter { change, .. } | Event::ReadingOver { change, .. } => drop(self.held.remove(&change)),
                _ => {}
            }
        }
        Ok(())
    }

    /// Takes the first offered change nobody has in hand and records the hold. Holds whose time is over must already
    /// be released ([`over`]), so that a released change is one nobody holds.
    fn first_unheld(&mut self, log: &dyn Log, offers: &[Offer], by: &str, family: &str, until_ms: u64, now_ms: u64) -> Result<Option<Oid>, Fault> {
        let Hands { held, .. } = &*self;
        let Some((change, _)) = offers.iter().find(|(c, _)| !held.contains_key(c)) else { return Ok(None) };
        log.append(now_ms, Event::Reading { change: change.clone(), by: by.into(), family: family.into(), until_ms })?;
        self.catch_up(log)?;
        Ok(Some(change.clone()))
    }

    /// The first offered change that nobody else has in hand. A reader that asks again gets the one it has.
    pub fn take(&mut self, log: &dyn Log, offers: &[Offer], by: &str, family: &str, until_ms: u64, now_ms: u64) -> Result<Option<Oid>, Fault> {
        self.over(log, now_ms)?;
        let Hands { held, .. } = &*self;
        let mine = offers.iter().find(|(c, _)| held.get(c).is_some_and(|(who, _)| who == by));
        if let Some((change, _)) = mine {
            return Ok(Some(change.clone()));
        }
        self.first_unheld(log, offers, by, family, until_ms, now_ms)
    }

    pub fn take_more(&mut self, log: &dyn Log, offers: &[Offer], by: &str, family: &str, until_ms: u64, now_ms: u64) -> Result<Option<Oid>, Fault> {
        self.over(log, now_ms)?;
        self.first_unheld(log, offers, by, family, until_ms, now_ms)
    }

    /// Ends every hold whose time is over, so that the next reader gets the change.
    pub fn over(&mut self, log: &dyn Log, now_ms: u64) -> Result<(), Fault> {
        self.catch_up(log)?;
        let over: Vec<(Oid, String)> = self.held.iter().filter(|(_, (_, until))| *until <= now_ms).map(|(c, (by, _))| (c.clone(), by.clone())).collect();
        for (change, by) in over {
            log.append(now_ms, Event::ReadingOver { change, by })?;
        }
        self.catch_up(log)
    }
}
