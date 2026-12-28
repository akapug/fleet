//! One crate, one owner. Each module below owns one duty and nothing beside it; a later lane lands a
//! module on top of this spine without reshaping it. The shared vocabulary every module uses —
//! [`Error`], [`Fact`] / [`Facts`], [`SeatRecord`] — lives here so the modules agree on one shape.

#![forbid(unsafe_code)]

#[cfg(test)]
#[path = "../../../testsupport/census_row.rs"]
mod census_row;
pub mod admission;
pub mod agy_signin;
pub mod atrest;
pub mod autocompact;
pub mod backlog;
pub mod best;
pub mod agentmint;
pub mod bodies;
pub mod bootproof;
pub mod carry;
pub mod carryoptin;
pub mod now;
pub mod oldcopy;
pub mod openrows;
pub mod census;
mod climbnews;
pub mod census_cache;
pub mod accountpage;
pub mod cliprompt;
pub mod clock;
pub mod corpus;
pub mod cvsource;
pub(crate) mod desk;
pub mod devincensus;
pub mod devinlive;
pub mod devinstore;
pub mod opencodestore;
#[path = "duty/mod.rs"]
pub mod duty;
pub mod enrolstamp;
pub mod exemptions;
pub mod expert_fork;
pub mod experts;
pub mod facemirror;
pub mod facts;
pub mod fold;
pub mod foldaudit;
pub mod foldfresh;
pub mod foldresume;
pub mod foldnotice;
pub mod foldchild;
pub mod foldprocess;
pub mod foldjob;
pub mod foldcarry;
pub mod foldplace;
pub mod foldswitch;
pub mod foldverify;
pub mod foldwithdraw;
pub mod freezer;
pub mod gather;
pub mod guest;
pub mod told;
pub mod health;
pub mod harnessver;
pub mod health_read;
pub mod healthtick;
pub mod goalrearm;
pub mod goalrefresh;
pub mod guide;
pub mod harnesskeys;
mod hangrestart;
pub mod handstop;
pub mod helperdoor;
pub mod home;
pub mod isolated_exec;
pub mod seathome;
pub mod host;
pub mod hostprojects;
pub mod identity;
pub mod kaomoji_id;
pub mod keycheck;
pub mod lead;
pub mod lifecycle;
pub mod nodedrain;
pub mod notes;
pub mod orcaroll;
pub mod panewake_watches;
pub mod panequota;
pub mod panetail;
pub mod profiles;
pub mod recipe;
pub mod record;
pub mod relaunchqueue;
pub mod relaunchstop;
pub mod relaunchwatch;
pub mod roles;
pub mod rehome;
pub mod rename;
pub mod seatdots;
pub mod seatevents;
pub mod seatmem;
pub mod seatwords;
pub mod seathooks;
pub mod realms;
pub mod nothingleft;
pub mod reservepark;
pub mod restlive;
pub mod restweekly;
pub mod seed;
pub mod served;
pub mod settled;
pub mod session_cli;
pub mod sessions;
pub mod sessions_catalog;
pub mod mcp;
pub mod mcpuse;
pub mod memoryproj;
pub mod mood;
pub mod tiers;
pub mod moodsub;
pub mod projection;
pub mod proxy;
pub mod proxytriple;
pub mod pytext;
pub(crate) mod seattree;
pub mod standin;
pub mod state;
pub mod team;
pub mod toolmix;
pub mod turnings;
pub mod vendor_trust;
pub mod versionlag;
pub mod wake;
pub mod waketick;
pub mod walldoor;
pub mod wallfront;
pub mod fleet;
pub mod fleetdrain;
pub mod who;
pub mod working;

use std::fmt;

/// The crate's process-wide memos no duty holds, for the front's heap census: the pty leaders per Orca daemon log and
/// the stat-stamped Claude identity cache.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = host::leaders::census();
    out.extend(host::ratelimits::census());
    out.extend(reservepark::census());
    out.extend(gather::census());
    out.extend(who::census());
    out.extend(working::census());
    out.extend(carry::census());
    out.extend(exemptions::census());
    out.extend(devinstore::census());
    out.extend(devinlive::census());
    out.extend(opencodestore::census());
    out.extend(identity::census());
    out
}

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "seats, identity, sessions/fold";

pub use duty::{start_writes, CapacityFoldFn, DefaultGrantsFn, SeatsDuty};

/// A crate error that keeps three answers apart, because they are never the same answer.
///
/// A negative result and an unreadable one are different facts: a seat that is *not there* is not a
/// seat whose record *would not read*, and neither is a *refused* act. Collapsing any two of these is
/// the failure class this project keeps hitting (a surface that cannot say UNKNOWN), so they are three
/// distinct variants and no `unwrap_or` may turn an `Unreadable` into an ordinary answer. In
/// particular, an unreadable capability grant is [`Error::Refused`] at the caller — never a grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A deliberate no: authority, policy or a fence refused the act. Distinct from not-found.
    Refused(String),
    /// A read failed: I/O, decode, or a record that would not parse. The answer is UNKNOWN, not empty.
    Unreadable(String),
    /// The thing is absent: no record, no file, no row. An answer, not an error to hide.
    NotFound(String),
}

impl Error {
    /// A refusal, naming what refused and why.
    pub fn refused(why: impl Into<String>) -> Self {
        Error::Refused(why.into())
    }

    /// A read that could not be resolved, naming the reason.
    pub fn unreadable(why: impl Into<String>) -> Self {
        Error::Unreadable(why.into())
    }

    /// An absence, naming what is absent.
    pub fn not_found(what: impl Into<String>) -> Self {
        Error::NotFound(what.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Refused(why) => write!(f, "refused: {why}"),
            Error::Unreadable(why) => write!(f, "unreadable: {why}"),
            Error::NotFound(what) => write!(f, "not found: {what}"),
        }
    }
}

impl std::error::Error for Error {}

/// One measured fact: read to a value, or not read at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fact {
    /// No instrument read this fact.
    Unknown,
    /// A measured boolean.
    Bool(bool),
    /// A measured word.
    Word(String),
}

impl Fact {
    /// A measured word.
    pub fn word(word: impl Into<String>) -> Self {
        Fact::Word(word.into())
    }

    /// Did an instrument read this fact? `Unknown` did not.
    pub fn is_read(&self) -> bool {
        !matches!(self, Fact::Unknown)
    }

    /// Python truthiness of the fact's value, as `state.py` reads it.
    pub fn truthy(&self) -> bool {
        match self {
            Fact::Unknown => true,
            Fact::Bool(flag) => *flag,
            Fact::Word(word) => !word.is_empty(),
        }
    }

    /// The measured word, when this fact is a word.
    pub fn as_word(&self) -> Option<&str> {
        match self {
            Fact::Word(word) => Some(word),
            _ => None,
        }
    }
}

impl fmt::Display for Fact {
    /// Renders exactly as Python's `repr` of the value would in `seen` (the audit trail the rule
    /// carries): `Unknown`, `True`, `False`, or the bare word.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fact::Unknown => f.write_str("Unknown"),
            Fact::Bool(true) => f.write_str("True"),
            Fact::Bool(false) => f.write_str("False"),
            Fact::Word(word) => f.write_str(word),
        }
    }
}

impl From<bool> for Fact {
    fn from(flag: bool) -> Self {
        Fact::Bool(flag)
    }
}

impl From<&str> for Fact {
    fn from(word: &str) -> Self {
        Fact::Word(word.to_owned())
    }
}

impl From<String> for Fact {
    fn from(word: String) -> Self {
        Fact::Word(word)
    }
}

/// A seat record: the typed core of `<state>/seats/<seat>.json`, plus every field this crate does not
/// model carried through unchanged.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SeatRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_home: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_sh: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_pid: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated: Option<f64>,
    /// Every field this struct does not model, carried through unchanged on the next write.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

impl SeatRecord {
    /// Uses `fleetd-infra`'s typed JSON (the base crate owns JSON); a decode failure is
    /// [`Error::Unreadable`], never an empty record — an unreadable record is not an absent one.
    ///
    /// [`rest`]: SeatRecord::rest
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        fleetd_infra::json::decode::<SeatRecord>(bytes)
            .map_err(|err| Error::unreadable(err.to_string()))
    }

    /// Serialize a record for its on-disk write, carrying [`rest`] (the unknown fields) unchanged.
    ///
    /// [`rest`]: SeatRecord::rest
    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        fleetd_infra::json::encode(self).map_err(|err| Error::unreadable(err.to_string()))
    }
}

// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
pub(crate) mod testwait;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_is_truthy_like_the_python_sentinel() {
        assert!(Fact::Unknown.truthy());
        assert!(!Fact::Bool(false).truthy());
        assert!(Fact::Bool(true).truthy());
        assert!(!Fact::word("").truthy());
        assert!(Fact::word("running").truthy());
    }
}
