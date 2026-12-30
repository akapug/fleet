//! What waits because the push check could not read who can see the remote ([only_blind](crate::enter_merge::only_blind)). The
//! check judged nothing, so its no is no word on a change: the ask stays open in the log, and for all that wait one is asked about
//! again, seldom. Nothing passes by this. When the check reads again each goes the whole way anew and is judged like any other.

use super::{held, Door, Record};
use crate::enter_merge::Take;
use crate::kinds::{ChangeId, Fault, Oid};
use crate::watch::NOT_IN;
use crate::words;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// So long at most between two looks whether the check reads again: a look is one dry run for all, and what waits goes in soon after
/// the sign-in is back, however seldom the engine asks again for the rest.
const AGAIN_MS: u64 = 120_000;

static NR: AtomicU64 = AtomicU64::new(0);

pub(super) struct Blind {
    why: String,
    /// The last that it could not judge: what is asked about for all.
    take: Take,
    asked_ms: u64,
    /// One of its own for each time one comes to wait.
    nr: u64,
    /// It reads again, and nobody has let go of those that wait yet.
    sees: bool,
    /// By tip, and since when.
    who: BTreeMap<ChangeId, (Oid, u64)>,
}

impl Door<'_> {
    /// Books it as one that waits. The log has it before those that wait are asked for.
    pub(super) fn waits_blind(&self, record: &Record, take: &Take, said: &str) -> Result<Fault, Fault> {
        let why = words::say_blind(said);
        self.tried(NOT_IN, &format!("{}: {why}", record.change.0))?;
        let now = self.now();
        let mut all = held(&self.blind);
        let mut who = all.take().map(|b| b.who).unwrap_or_default();
        let since = who.get(&record.change).filter(|(tip, _)| *tip == take.tip).map_or(now, |(_, since)| *since);
        who.insert(record.change.clone(), (take.tip.clone(), since));
        *all = Some(Blind { why: why.clone(), take: take.clone(), asked_ms: now, nr: NR.fetch_add(1, Ordering::Relaxed), sees: false, who });
        Ok(Fault(why))
    }

    /// Why this commit of a change waits, or with None, why anything does.
    pub(super) fn waits_for_sight(&self, who: Option<(&ChangeId, &Oid)>) -> Option<String> {
        let waits = |b: &Blind| !b.sees && who.is_none_or(|(id, tip)| b.who.get(id).is_some_and(|(at, _)| at == tip));
        let why = held(&self.blind).as_ref().filter(|b| waits(b)).map(|b| b.why.clone())?;
        (who.is_none() || !self.sees_again(AGAIN_MS)).then_some(why)
    }

    /// Whether the check reads again. It is asked once in `again_ms`, or in [AGAIN_MS] where that is longer, by one, and for all.
    pub fn sees_again(&self, again_ms: u64) -> bool {
        let (nr, take, first, why) = {
            let mut all = held(&self.blind);
            let Some(b) = all.as_mut().filter(|b| !b.sees) else { return true };
            let now = self.now();
            if now.saturating_sub(b.asked_ms) < again_ms.min(AGAIN_MS) {
                return false;
            }
            b.asked_ms = now;
            (b.nr, b.take.clone(), b.who.keys().next().map_or(String::new(), |c| c.0.clone()), b.why.clone())
        };
        if self.git.still_blind(&take) {
            // fail-open-allow: a row for whoever watches; the next look writes the next one
            let _ = self.tried(NOT_IN, &format!("{first}: {why}"));
            return false;
        }
        // One that came to wait while this look ran was turned away after it: it keeps all of them until the next look.
        held(&self.blind).as_mut().is_none_or(|b| {
            b.sees |= b.nr == nr;
            b.sees
        })
    }

    /// Those that waited are asked for again. One that found the check blind meanwhile keeps all of them.
    pub fn let_go(&self) {
        held(&self.blind).take_if(|b| b.sees);
    }

    /// What waits, and since when.
    pub fn blind_since(&self) -> BTreeMap<ChangeId, u64> {
        held(&self.blind).iter().flat_map(|b| &b.who).map(|(c, (_, since))| (c.clone(), *since)).collect()
    }
}
