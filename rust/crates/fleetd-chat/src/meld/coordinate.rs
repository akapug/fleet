//! The coordinate meld kind: `fleet chat meld invite PEERS TOPIC --kind coordinate` opens a meeting room
//! whose only close is each invited seat's plain DONE — no MELD OUTCOME block, no agreement record. The kind rides the
//! seed's NORMS stamp as ` kind=coordinate`, so every process that reads the room (the door's say/recv/status, the
//! stall wake, the hooks' owed list) sees it without a side table.
//!
//! What the kind changes, and only this:
//! - `done_refusal` never refuses a plain DONE (meeting.rs `coordinate_life` reads DONE as the whole answer).
//! - `lifecycle` closes the room `closed` when every invited party has posted DONE, instead of reading agreement.
//! - a stall wake owes only the parties still owing DONE — a seat that already closed is never nudged, and YIELD or
//!   HOLD excuse nobody (DONE is the only answer the kind counts).
//! - the room stamps its own stall/abandon bounds (`meld.coordinate_*`), not `meeting.*`'s.

use super::meeting;

/// The kind word the NORMS stamp carries (` kind=coordinate`).
pub const KIND: &str = "coordinate";
/// `meld.coordinate_stall_m`: minutes quiet before a coordinate meld's first stall wake is due (stamped at invite).
pub const SETTING_STALL: &str = "meld.coordinate_stall_m";
/// `meld.coordinate_abandon_h`: hours quiet before a coordinate meld reads abandoned.
pub const SETTING_ABANDON: &str = "meld.coordinate_abandon_h";

/// `is_coordinate(seed)` — the seed's NORMS stamp carries ` kind=coordinate`.
pub fn is_coordinate(seed: &str) -> bool {
    meeting::norms_search(seed).and_then(|m| m.kind).as_deref() == Some(KIND)
}
