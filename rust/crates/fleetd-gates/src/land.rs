//! Duty 4's land: the queue of one destination (this file: pure transitions; the caller resolves the tip, checks
//! admission and observes the owner), and the resident land service that drives it (`lander`, served to the front as
//! `LandDuty`, git through `git`'s long-lived helpers). One duty, one crate: DECISIONS.md "One module owns a duty".

use std::str::FromStr;

mod custody;
pub mod door;
pub mod duty;
pub mod git;
pub mod hook_evidence;
pub mod lander;
pub mod live;
pub mod ports;
pub mod pushhook;
pub mod pushtests;
mod restore;
pub mod rung;
pub use duty::LandDuty;
pub use restore::{Checkpoint, CheckpointSlot, RestoreError, RestoreLimits};

/// A resolved, full Git object ID (SHA-1 or SHA-256), never a ref or prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Tip(String);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidTip;

impl FromStr for Tip {
    type Err = InvalidTip;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let ok = matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        ok.then(|| Self(value.into())).ok_or(InvalidTip)
    }
}

impl Tip {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Identifies one generation of ownership. A fence, not an authorization token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ownership {
    destination: String,
    tip: Tip,
    attempt: String,
    generation: u64,
}

impl Ownership {
    /// The caller's identity for the owning attempt, including its incarnation.
    pub fn attempt(&self) -> &str {
        &self.attempt
    }

    /// The ownership generation fence: zero at admission, bumped on adoption.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Liveness {
    Alive,
    Dead,
    Unknown,
}

/// The result of observing this exact generation, not the requester's liveness.
pub struct Observation<'a> {
    pub owner: &'a Ownership,
    pub liveness: Liveness,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Terminal {
    Landed,
    Refused,
    Failed,
    Cancelled,
    Withdrawn,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Slot {
    owner: Ownership,
    position: usize,
    terminal: Option<Terminal>,
}

impl Slot {
    pub fn tip(&self) -> &Tip {
        &self.owner.tip
    }

    pub fn owner(&self) -> &Ownership {
        &self.owner
    }

    /// Zero-based insertion order; does not change on attach, adopt or finish.
    pub fn position(&self) -> usize {
        self.position
    }

    pub fn terminal(&self) -> Option<Terminal> {
        self.terminal
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Admission<'a> {
    Queued(&'a Slot),
    Attached(&'a Slot),
    Adopted(&'a Slot),
    Settled(&'a Slot),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FinishError {
    NotQueued,
    StaleOwner,
    AlreadyTerminal(Terminal),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitError {
    /// The queue destination or the attempt identity is empty. Recovery treats
    /// both as missing, so the live queue must never hold one.
    MissingIdentity,
}

/// One queue per canonical project/repository/target identity. Its owner must
/// serialize transitions and retain the history for the lifetime of this queue.
#[derive(Debug)]
pub struct Queue {
    destination: String,
    slots: Vec<Slot>,
}

impl Queue {
    pub fn new(destination: impl Into<String>) -> Self {
        Self { destination: destination.into(), slots: Vec::new() }
    }

    pub fn get(&self, tip: &Tip) -> Option<&Slot> {
        self.slots.iter().find(|slot| slot.tip() == tip)
    }

    /// Every retained slot in position order, including terminal ones.
    pub fn slots(&self) -> impl Iterator<Item = &Slot> {
        self.slots.iter()
    }

    pub fn waiting(&self) -> impl Iterator<Item = &Slot> {
        self.slots.iter().filter(|slot| slot.terminal.is_none())
    }

    /// Submit an admitted attempt. Only a positive death observation for the
    /// current owner can transfer a pending slot. No observation means unknown.
    /// An empty destination or attempt identity is refused: restore treats
    /// both as missing, so a live queue holding one could never be recovered.
    pub fn submit(
        &mut self,
        tip: Tip,
        attempt: impl Into<String>,
        observed: Option<Observation<'_>>,
    ) -> Result<Admission<'_>, SubmitError> {
        let attempt = attempt.into();
        if self.destination.is_empty() || attempt.is_empty() {
            return Err(SubmitError::MissingIdentity);
        }
        if let Some(index) = self.slots.iter().position(|slot| *slot.tip() == tip) {
            let slot = &mut self.slots[index];
            if slot.terminal.is_some() {
                return Ok(Admission::Settled(slot));
            }
            if let Some(Observation { owner, liveness: Liveness::Dead }) = observed {
                if *owner == slot.owner {
                    if let Some(generation) = slot.owner.generation.checked_add(1) {
                        slot.owner.attempt = attempt;
                        slot.owner.generation = generation;
                        return Ok(Admission::Adopted(slot));
                    }
                }
            }
            return Ok(Admission::Attached(slot));
        }

        let position = self.slots.len();
        self.slots.push(Slot {
            owner: Ownership { destination: self.destination.clone(), tip, attempt, generation: 0 },
            position,
            terminal: None,
        });
        Ok(Admission::Queued(&self.slots[position]))
    }

    /// Record an externally established terminal outcome. Repeating the same
    /// outcome with the same owner is a no-op; conflicting outcomes are refused.
    pub fn finish(&mut self, owner: &Ownership, outcome: Terminal) -> Result<(), FinishError> {
        let slot = self.slots.iter_mut().find(|slot| slot.tip() == &owner.tip).ok_or(FinishError::NotQueued)?;
        if slot.owner != *owner {
            return Err(FinishError::StaleOwner);
        }
        if let Some(existing) = slot.terminal {
            return if existing == outcome { Ok(()) } else { Err(FinishError::AlreadyTerminal(existing)) };
        }
        slot.terminal = Some(outcome);
        Ok(())
    }
}
