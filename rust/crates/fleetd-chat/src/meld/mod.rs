
pub mod block;
pub mod cases;
pub mod converge;
pub mod coordinate;
mod door;
pub(crate) use door::is_pair;
pub mod meeting;
pub mod review;
pub mod standing;

pub(crate) use door::MELD_UNTIL;
pub use door::{dissent_lines, meeting_ended, owed_melds, invite_ref, OwedMeld, VERB_FLAGS};
pub(crate) use door::is_closed_room;
pub use door::{answer, block_of, finished, invite_converge_blind, seed_epoch, standing_pair, heard_first_in, rapid_commit_check, rapid_melds_lines, rapid_wait, unheard, usage, ConvergeInvite, Request, Watch, EXIT_ABORT, EXIT_NOTHING, MARKERS};

/// The meld door's process-wide memos, for the front's heap census.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    door::census()
}
