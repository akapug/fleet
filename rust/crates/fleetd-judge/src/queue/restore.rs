use std::collections::BTreeSet;

use super::{Ownership, Queue, Slot, Terminal, Tip};

/// An in-memory projection for exactly one destination. Includes all retained
/// slots, even terminal ones. This is not a file, a journal, or a proof.
#[derive(Clone, Copy, Debug)]
pub struct Checkpoint<'a> { pub destination: &'a str, pub slots: &'a [CheckpointSlot<'a>] }

/// `terminal: None` is a verified nonterminal slot, not an unread terminal outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckpointSlot<'a> { pub tip: &'a Tip, pub position: usize, pub attempt: &'a str, pub generation: u64, pub terminal: Option<Terminal> }

/// Maximum retained slots and bytes for each destination or owner-attempt identity.
#[derive(Clone, Copy, Debug)]
pub struct RestoreLimits { pub slots: usize, pub identity_bytes: usize }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RestoreError {
    MissingAuthority, MissingIdentity, DestinationMismatch, LimitExceeded,
    DuplicatePosition, DuplicateTip, PositionGap, StaleGeneration, SnapshotMismatch,
}

impl Queue {
    /// Reconstruct a queue only if the complete checkpoint agrees with a fresh,
    /// independently verified view of the existing authority. The caller must
    /// hold that read and resumption at the same serialization boundary. A
    /// second copy of the checkpoint cannot serve as current authority.
    ///
    /// No source is read here. If the adapter cannot independently establish
    /// the complete current view, it must pass `None`, not an empty snapshot.
    pub fn restore(
        destination: &str, checkpoint: Checkpoint<'_>, verified_current: Option<Checkpoint<'_>>, limits: RestoreLimits,
    ) -> Result<Self, RestoreError> {
        let verified = verified_current.ok_or(RestoreError::MissingAuthority)?;
        let (saved, current) = (ordered(destination, checkpoint, limits)?, ordered(destination, verified, limits)?);
        if saved.len() != current.len() { return Err(RestoreError::SnapshotMismatch); }
        for (saved, current) in saved.iter().zip(current) {
            if saved.tip == current.tip && saved.generation < current.generation { return Err(RestoreError::StaleGeneration); }
            if *saved != current { return Err(RestoreError::SnapshotMismatch); }
        }
        let slots = saved.into_iter().map(|row| Slot {
            owner: Ownership { destination: destination.into(), tip: row.tip.clone(), attempt: row.attempt.into(), generation: row.generation },
            position: row.position, terminal: row.terminal,
        }).collect();
        Ok(Self { destination: destination.into(), slots })
    }
}

fn ordered<'a>(destination: &str, checkpoint: Checkpoint<'a>, limits: RestoreLimits) -> Result<Vec<&'a CheckpointSlot<'a>>, RestoreError> {
    if destination.len() > limits.identity_bytes || checkpoint.destination.len() > limits.identity_bytes || checkpoint.slots.len() > limits.slots {
        return Err(RestoreError::LimitExceeded);
    }
    if checkpoint.destination != destination { return Err(RestoreError::DestinationMismatch); }
    if destination.is_empty() || checkpoint.slots.iter().any(|r| r.attempt.is_empty()) { return Err(RestoreError::MissingIdentity); }
    if checkpoint.slots.iter().any(|r| r.attempt.len() > limits.identity_bytes) { return Err(RestoreError::LimitExceeded); }
    let mut rows: Vec<_> = checkpoint.slots.iter().collect();
    rows.sort_unstable_by_key(|r| r.position);
    if rows.windows(2).any(|p| p[0].position == p[1].position) { return Err(RestoreError::DuplicatePosition); }
    let mut tips = BTreeSet::new();
    for (position, row) in rows.iter().enumerate() {
        if row.position != position { return Err(RestoreError::PositionGap); }
        if !tips.insert(row.tip.as_str()) { return Err(RestoreError::DuplicateTip); }
    }
    Ok(rows)
}
