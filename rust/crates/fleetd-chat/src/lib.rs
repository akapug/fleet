
// Shipped code forbids unsafe; the unit tests deny it, so the memory teeth's counting allocator (fleetd-infra
// tests/support/teeth.rs, `#[allow(unsafe_code)]` on its one impl) can be their allocator.
#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "chat + melds";

pub mod ackbreakglass;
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
mod agreement_pub;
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
mod landing;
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
pub mod names;
pub mod nativejoin;
pub mod needs_act;
pub mod owedasks;
pub mod owner_cards;
pub mod owneraway;
pub mod ownerclock;
mod owedindex;
mod outboundguard;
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
pub mod roster;
pub mod rotate;
pub mod flushwatch;
pub mod rotate_flush;
pub mod rowindex;
pub mod rows;
pub mod search;
mod search_cache;
pub mod settings;
mod span_index;
pub mod statkey;
pub mod stopread;
mod sendcheck;
mod shaguard;
pub mod store;
pub mod tags;
pub mod types;
pub mod wait;
pub mod wake;
pub mod wordre;
pub mod whose;

/// The crate's process-wide memos no duty holds (each module's statics), for the front's heap census. The rooms held
/// parsed and the row-id index parses are the chat duty's (`ChatDuty::census`), which reads their budgets.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = ackop_cache::census();
    out.extend(activity::census());
    out.extend(askedbefore::census());
    out.extend(boundary::census());
    out.extend(cursor::census());
    out.extend(delivery::census());
    out.extend(machinekey::census());
    out.extend(meld::census());
    // The compiled urgency lists (their patterns are not walked: a list's text is its key).
    out.extend(needs_act::COMPILED.get().map(|map| {
        fleetd_infra::heap::Reading::new("chat.needs_act.compiled", "needs_act.rs:COMPILED", "65 lists, cleared whole")
            .bound(65)
            .read(map, |r, held| r.entries(held.len()).bytes(held.keys().map(String::capacity).sum::<usize>() as u64))
    }));
    out.extend(owedasks::census());
    out.extend(owedindex::census());
    out.extend(owner_cards::census());
    out.extend(pending::census());
    out.extend(reachsaid::census());
    out.extend(roster::census());
    out.extend(rotate::census());
    out.extend(rotate_flush::census());
    out.extend(search_cache::census());
    out.extend(settings::census());
    out.extend(span_index::census());
    out.extend(stopread::census());
    out.extend(store::census());
    out.extend(wake::census());
    out
}

pub use ackop_cache::withdrawn as owner_words_withdrawn;
pub use duty::{chat_pending_writes, chat_post_prepare_writes, ChatDuty, SERVED_OPS};
pub use error::{ChatError, Result, RC_CLEAN, RC_FINDING, RC_UNKNOWN};
pub use store::ChatStore;
pub use types::{
    ChatRow, FlushMark, FlushReport, InMemorySearchIndex, Ksig,
    Redaction, RestoreReport,
    RetentionReport, RoomSummary, RosterEntry, SearchHit, SearchIndex, SeatRenameRecord,
    SigVerdict, VerifyRowResult, VerifySummary,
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
