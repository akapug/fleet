
// Shipped code forbids unsafe; the unit tests deny it, so the memory teeth's counting allocator (fleetd-infra
// tests/support/teeth.rs, `#[allow(unsafe_code)]` on its one impl) can be their allocator.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "chat + melds";

pub mod ackop;
mod ackop_cache;
pub mod activity;
pub mod address;
mod rowask;
pub mod backlog_rooms;
pub mod askedbefore;
pub mod attendance;
pub mod beaconcensus;
pub mod bootsettle;
pub mod beaconpass;
pub mod agreement;
mod agreement_settings;
pub mod askdue;
pub mod beacons;
pub mod boundary;
pub mod chat_read;
pub mod chat_verbs;
mod citations;
mod citeanchor;
mod citenote;
pub mod cursor;
pub mod deafwake;
pub mod deliverable;
pub mod delivery;
pub mod doorbell;
pub mod duty;
mod emoji;
mod gitread;
mod joined_read;
pub use joined_read::reader as joined_reader;
mod landing;
mod lenient;
mod duty_ops;
pub mod error;
pub mod holdclass;
pub mod holdguard;
pub mod inbox;
pub mod keyaudit;
pub mod locate;
pub mod look;
mod lineremap;
pub mod machinekey;
pub mod meld;
pub mod members;
pub mod morning_note;
pub mod names;
pub mod nativejoin;
pub mod needs_act;
pub mod owedasks;
pub mod owner_cards;
pub mod hiscomputers;
pub mod owneraway;
pub mod ownerclock;
mod owedindex;
pub mod outboundguard;
pub mod outbox;
pub mod ownerasked;
mod ownerorder;
pub mod ownerproof;
pub mod modelstamp;
pub mod ownerread;
pub mod ownerrelay;
pub mod pasted;
pub mod pending;
pub mod positionkeep;
pub mod post;
pub mod postop;
pub mod reach;
mod reachsaid;
pub mod read;
pub mod readop;
pub mod redact;
pub mod repeatask;
mod restroute;
mod ringkeep;
pub mod rename_seam;
pub mod render;
pub mod roomname;
pub mod roster;
pub mod rotate;
pub mod flushwatch;
pub mod fleets;
pub mod rotate_flush;
pub mod rowindex;
pub mod rows;
pub mod search;
pub mod settings;
mod shared_kept;
pub mod shared_rooms;
mod span_index;
pub mod statkey;
pub mod stopread;
mod sendcheck;
mod shaguard;
pub mod store;
pub mod tags;
pub mod types;
pub mod viewer;
pub mod wait;
pub mod wake;
pub mod wordre;
pub mod whereheis;
pub mod whose;

pub use ackop_cache::withdrawn as owner_words_withdrawn;
/// The name a seat declared before a rename has now: the one reader, for a crate that reaches seats through chat.
pub use fleetd_seats::record::{current_name as current_seat_name, same_seat_name};
pub use duty::{chat_pending_writes, chat_post_prepare_writes, ChatDuty, SERVED_OPS};
pub use error::{ChatError, Result, RC_CLEAN, RC_FINDING, RC_UNKNOWN};
pub use shared_rooms::{OwnerTell, SharedRooms};
pub use store::ChatStore;
pub use types::{
    ChatRow, FlushMark, FlushReport, Ksig, Redaction, RestoreReport,
    RetentionReport, RoomSummary, RosterEntry, SeatRenameRecord, VerifyRowResult, VerifySummary,
};

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
// The one wait for an event (rust/testsupport/wait.rs); `wait` is this crate's own module.
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;
#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
