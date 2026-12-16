//! Melds (gen3 fleetd/chatread/parts/meld.py and the modules it reads): the door seats converge through, the MELD OUTCOME
//! grammar, the meeting lifecycle, the converge meld and the standing room's fold. The agreement record they close on is
//! agreement.rs.

pub mod block;
pub mod converge;
mod door;
pub mod meeting;
pub mod review;
pub mod standing;

pub use door::{owed_melds, OwedMeld};
pub use door::{answer, block_of, finished, standing_pair, heard_first, heard_first_in, rapid_commit_check, rapid_melds_lines, rapid_wait, unheard, usage, Request, Watch, EXIT_ABORT, EXIT_NOTHING, MARKERS};

/// The meld door's process-wide memos, for the front's heap census.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    door::census()
}
