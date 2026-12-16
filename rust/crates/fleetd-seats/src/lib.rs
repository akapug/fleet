//! Duty 2: seats, identity, sessions/fold — the gen5 `fleetd-seats` crate.
//!
//! The cut, the per-module budgets and the behaviour checks are in `duties/02-seats/MAP.md`
//! (`lane/duty2-seats-map`, section 4); the ground rules are `PLAN.md` and `DECISIONS.md`.
//! The crate budget is `checks/budgets.json` (duty 2, 25,000 normalized lines).
//!
//! One crate, one owner. Each module below owns one duty and nothing beside it; a later lane lands a
//! module on top of this spine without reshaping it. The shared vocabulary every module uses —
//! [`Error`], [`Fact`] / [`Facts`], [`SeatRecord`] — lives here so the modules agree on one shape.
//!
//! `state` is implemented in this slice. Every other module is declared with its behaviour and its
//! budget and marked `slice 2`: its lane builds it, this spine does not stub it with fake success.

#![forbid(unsafe_code)]

pub mod admission;
pub mod atrest;
pub mod autocompact;
pub mod backlog;
pub mod agentmint;
pub mod bodies;
pub mod carry;
pub mod census;
pub mod census_cache;
pub mod cliprompt;
pub mod clock;
pub mod corpus;
pub mod cvsource;
pub mod devinstore;
#[path = "duty/mod.rs"]
pub mod duty;
pub mod trustdialog;
pub mod enrolstamp;
pub mod exemptions;
pub mod experts;
pub mod facts;
pub mod fold;
pub mod foldresume;
pub mod foldnotice;
pub mod foldchild;
pub mod foldprocess;
pub mod foldjob;
pub mod foldcarry;
pub mod foldplace;
pub mod foldswitch;
pub mod foldverify;
pub mod freezer;
pub mod gather;
pub mod health;
pub mod harnessver;
pub mod health_read;
pub mod healthtick;
pub mod goalrearm;
pub mod guide;
pub mod harnesskeys;
pub mod home;
pub mod host;
pub mod hostprojects;
pub mod identity;
pub mod kaomoji_id;
pub mod keycheck;
pub mod lead;
pub mod lifecycle;
pub mod nodedrain;
pub mod notes;
pub mod panewake_watches;
pub mod panequota;
pub mod panetail;
pub mod recipe;
pub mod record;
pub mod relaunchqueue;
pub mod relaunchstop;
pub mod roles;
pub mod rehome;
pub mod rename;
pub mod seatevents;
pub mod seatmem;
pub mod seathooks;
pub mod reservepark;
pub mod restlive;
pub mod seatvalue;
pub mod seed;
pub mod session_cli;
pub mod sessions;
pub mod mcp;
pub mod mcpuse;
pub mod memoryproj;
pub mod mood;
pub mod moodsub;
pub mod projection;
pub mod proxy;
pub mod proxytriple;
pub mod pytext;
pub(crate) mod seattree;
pub mod state;
pub mod team;
pub mod toolmix;
pub mod vendor_trust;
pub mod versionlag;
pub mod wake;
pub mod waketick;
pub mod walldoor;
pub mod wallfront;
pub mod wallpark;
pub mod wallparksrc;
pub mod wallturn;
pub mod seatwords;
pub mod fleet;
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
///
/// `Unknown` is the whole point: an instrument that did not answer says so, and the rule treats it
/// as unresolved — never as a `false` or an empty string. `Word` carries a measured word (`"running"`,
/// `"mid"`, `"kept"`, …); `Bool` a measured boolean. The state rule reads truthiness and identity
/// off these exactly as gen3's `state.py` reads its Python values (where `"Unknown"` is a truthy
/// string), so the port matches behaviour, not intent.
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
    ///
    /// `Unknown` stands for the string `"Unknown"`, which is non-empty and therefore truthy. This is
    /// deliberate: gen3's rule tests `if facts.frozen:` / `if facts.coordinator:` *before* it tests
    /// each fact for `UNKNOWN`, so an unread freeze or coordinator reads as held (Frozen / Unattended).
    /// The port keeps that behaviour; a reader that "fixed" it would drift from the judge.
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
///
/// UNKNOWN FIELDS ROUND-TRIP. gen5 reads and rewrites gen3's records at cutover, and a field the
/// struct does not name (a `boot_id`, an `onboarding_proof`, a field a later gen3 wrote) must survive
/// the read/write unchanged — dropping it is data loss, and dropping an `attest_*` field breaks a
/// signed chain (DECISIONS.md "Unknown fields round-trip"). `rest` is that flattened remainder; the
/// proof is `tests/roundtrip_unknown.rs`, not this comment.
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
    /// Read a record from its on-disk bytes at the real gen3 shape, unknown fields into [`rest`].
    ///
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_is_truthy_like_the_python_sentinel() {
        // gen3 tests `if facts.frozen:` before `== UNKNOWN`, so an unread fact reads as held.
        assert!(Fact::Unknown.truthy());
        assert!(!Fact::Bool(false).truthy());
        assert!(Fact::Bool(true).truthy());
        assert!(!Fact::word("").truthy());
        assert!(Fact::word("running").truthy());
    }

    #[test]
    fn seen_renders_like_python_repr() {
        assert_eq!(Fact::Unknown.to_string(), "Unknown");
        assert_eq!(Fact::Bool(true).to_string(), "True");
        assert_eq!(Fact::Bool(false).to_string(), "False");
        assert_eq!(Fact::word("mid").to_string(), "mid");
    }
}
