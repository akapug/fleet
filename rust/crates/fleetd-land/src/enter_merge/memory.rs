//! What `enter` was told before and need not start a git for again: the history between two fixed commits.

use super::{held, Merger, Said};
use crate::kinds::Oid;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// So many answers, the oldest out first. A longer one than [LONGEST] bytes is asked again instead.
const KEPT: usize = 4096;
const LONGEST: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Asked {
    /// Empty: the second commit holds the first.
    Reached,
    /// The landing that brought the first into the second. Empty: none.
    Brought,
    /// The commits under the first that the second has not.
    Above,
}

type Key = (Asked, Oid, Oid);

#[derive(Default)]
pub(super) struct History {
    all: HashMap<Key, Arc<str>>,
    order: VecDeque<Key>,
    /// Counts the times all was forgotten: an answer asked before that is not kept after it.
    era: u64,
}

impl History {
    pub(super) fn forget(&mut self) {
        (self.all, self.order) = Default::default();
        self.era += 1;
    }

    fn keep(&mut self, era: u64, key: Key, said: &str) {
        if era != self.era || said.len() > LONGEST || self.all.insert(key.clone(), said.into()).is_some() {
            return;
        }
        self.order.push_back(key);
        if self.order.len() > KEPT {
            if let Some(oldest) = self.order.pop_front() {
                self.all.remove(&oldest);
            }
        }
    }
}

impl Merger {
    /// What `git` says of two full ids, kept from the first answer it gave. An error is never kept.
    pub(crate) fn remembered(&self, asked: Asked, a: &Oid, b: &Oid, git: impl FnOnce() -> Said<String>) -> Said<String> {
        let key = (asked, a.clone(), b.clone());
        let era = {
            let history = held(&self.history);
            if let Some(said) = history.all.get(&key) {
                return Ok(said.to_string());
            }
            history.era
        };
        let said = git()?;
        // Where main takes one commit a change, a graft gives a commit one more parent, also one that another process
        // wrote: what is reached stays reached, what was not may be by now, and which landing was the first to reach it can
        // become an earlier one.
        let stays = !self.squash || (asked != Asked::Brought && said.is_empty());
        if stays {
            held(&self.history).keep(era, key, &said);
        }
        Ok(said)
    }
}
