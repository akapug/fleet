//! Duty 6: hooks engine + rule host (TS rules kept).
//!
//! The decision seam accepts a whole-hook judgment or an unresolved evaluation.
//! The bound hosted adapter separately selects a hosted batch from server policy;
//! batch answers do not settle the hook. See `docs/duty6-hooks.md` for the Gen3 source map.
//!
//! Unsafe code is denied everywhere here. The exception is the QuickJS embedding (`quickjs`): each FFI function or
//! block is allowed alone and says why.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use fleetd_infra::json;
use serde_json::{Map, Value};

pub mod adapters;
pub mod deferral;
pub mod afterpool;
pub mod apart;
pub mod calibrate;
pub mod chains;
pub mod chatdelivery;
pub mod door_store;
pub mod duty;
pub mod effects;
pub mod facts;
pub mod friction;
pub mod friction_record;
pub mod holds;
pub mod host;
pub mod hosted;
pub mod hubcost;
pub mod inject;
pub mod pinned;
pub mod pinnedlane;
pub mod ownerbackfill;
pub mod pa_hint;
pub mod powercompact;
pub mod prompt_hold;
mod prompt_lanes;
mod published;
pub mod quickjs;
pub mod sessionstart;
pub mod settle;
pub mod strip;
pub mod tailmeter;
pub mod throughput;
pub mod transcript_tail;
pub mod verbs;
#[cfg(test)]
mod hook_p95_cure_tests;

pub use chatdelivery::{BoundaryAsk, BoundaryOutcome, BoundaryPass, ChatBoundary, ChatSeam};
pub use duty::{EventObserver, HooksDuty, Observed, Observer, SliceTurn};
pub use sessionstart::{EnrolledSeat, JoinAsk, Joined, KeySeat, SessionStartSeam, SessionStartSeams};
pub use fleetd_infra::shell as shellread;

pub use host::{
    content_digest, Compiled, Descriptor, Effect, Engine, FactHost, Fault, HostError, HostedChain,
    HostedHost, Line, PinnedManifest, PinnedRule, RuleAnswer, RuleVerdict, RunReport,
    ScriptOutcome, SnapshotId,
};

/// The duty this crate owns, as PLAN.md names it.
pub const DUTY: &str = "hooks engine + rule host (TS rules kept)";

/// The crate's process-wide memos no duty holds, for the front's heap census.
pub fn heap_census() -> Vec<fleetd_infra::heap::Reading> {
    let mut out = facts::state_claim::census();
    out.extend(facts::mood::census());
    out.extend(facts::git::nodes_census());
    out.extend(powercompact::census());
    out.extend(settle::directives::census());
    out.extend(settle::firelog::census());
    out.extend(settle::owner_provenance::census());
    out.extend(settle::ownerask::census());
    out.extend(settle::ownerwords::census());
    out.extend(transcript_tail::census());
    out.extend(facts::seat::census());
    out.extend(facts::refocus_goal::census());
    out.extend(facts::ownerwords::census());
    out.extend(facts::capacity_hubcost::census());
    out.extend(published::census());
    out
}

/// Canonical event roots. Vendor spellings are normalized by the adapter, not here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    Stop,
    StopFailure,
    SessionStart,
    SubagentStart,
    SubagentStop,
    PreCompact,
    PostCompact,
    SessionEnd,
}

impl Event {
    pub const ALL: [Self; 12] = [
        Self::UserPromptSubmit,
        Self::PreToolUse,
        Self::PostToolUse,
        Self::PostToolUseFailure,
        Self::Stop,
        Self::StopFailure,
        Self::SessionStart,
        Self::SubagentStart,
        Self::SubagentStop,
        Self::PreCompact,
        Self::PostCompact,
        Self::SessionEnd,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::PostToolUseFailure => "PostToolUseFailure",
            Self::Stop => "Stop",
            Self::StopFailure => "StopFailure",
            Self::SessionStart => "SessionStart",
            Self::SubagentStart => "SubagentStart",
            Self::SubagentStop => "SubagentStop",
            Self::PreCompact => "PreCompact",
            Self::PostCompact => "PostCompact",
            Self::SessionEnd => "SessionEnd",
        }
    }

    /// Gen3 events whose policy refusal is rendered as a harness gate.
    pub const fn is_gate(self) -> bool {
        matches!(self, Self::PreToolUse | Self::Stop)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnknownEvent;

impl FromStr for Event {
    type Err = UnknownEvent;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|event| event.as_str() == name)
            .ok_or(UnknownEvent)
    }
}

pub type Object = Map<String, Value>;

use facts::truthy;

#[derive(Debug)]
pub enum InputError {
    Payload(json::Error),
    EventMismatch,
}

/// The adapter's canonical event and normalized payload for one host evaluation.
#[derive(Clone, Debug)]
pub struct Call {
    event: Event,
    payload: Object,
    peer_environ: Option<PeerEnviron>,
    /// A SessionStart's caller, read natively from the whole peer environment before the call is evaluated
    /// ([`sessionstart::Caller`]); the `sessionstart.answer` fact reads it, hosted code sees only what that fact answers.
    session_caller: Option<std::sync::Arc<sessionstart::Caller>>,
    /// The caller's harness words (`settle::prompt::HARNESS_WORDS`), for the prompt ledger's row only: never a fact.
    harness_words: PeerEnviron,
    /// A live Stop's reads record (`settle::stopreads`): its fact readers tap what they answer into it.
    stop_reads: Option<std::sync::Arc<settle::stopreads::ReadsRec>>,
    /// After-work a fact reader stages for this call (gen3's `caller.after` from inside a fact, as `compaction.for_hook`
    /// marks a carried fold consumed): it rides the answer's settlement and runs only once the answer has left.
    staged: std::sync::Arc<std::sync::Mutex<Vec<effects::ValidatedEffect>>>,
    /// The seat and harness session the front proved for this call's key ([`Bound`]); none for an unsigned client.
    bound: Option<Bound>,
    /// The hook call's wall deadline from the duty, when bounded.
    deadline: Option<std::time::Instant>,
    /// The kernel-attested pid of the hook client (the front's SO_PEERCRED read), the `caller.lineage` fact's root.
    caller_pid: Option<i32>,
    /// This call's own number, process-wide ([`Call::seq`]).
    seq: u64,
}

/// One proved caller binding: the seat the front's key proof names (`caller.name`, held only beside a `seat_id`) and the
/// session its identity is enrolled under (`caller.session_id`). Never the roster's chat session and never a declared
/// seat: those are claims, this is what the key proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    pub seat: String,
    pub session: Option<String>,
}

#[derive(Clone)]
struct PeerEnviron(BTreeMap<String, String>);

impl fmt::Debug for PeerEnviron {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PeerEnviron(<redacted>)")
    }
}

impl Call {
    pub fn decode(event: Event, payload: &[u8]) -> Result<Self, InputError> {
        let payload: Object = json::decode(payload).map_err(InputError::Payload)?;
        // A falsy name (null, "", false, 0, [], {}) is no name: gen3 reads it as the call's PreToolUse
        // (fleetd-rulehost/src/facts.rs Scalars::from_payload, `truthy`), and its fixture case
        // payload/empty-event-is-pretooluse refuses through the rule. Only a name that says another event mismatches.
        if let Some(name) = payload.get("hook_event_name").filter(|name| truthy(name)) {
            if name.as_str() != Some(event.as_str()) {
                return Err(InputError::EventMismatch);
            }
        }
        Ok(Self {
            event,
            payload,
            peer_environ: None,
            session_caller: None,
            harness_words: PeerEnviron(BTreeMap::new()),
            stop_reads: None,
            staged: Default::default(),
            bound: None,
            deadline: None,
            caller_pid: None,
            seq: NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        })
    }

    /// This hook call's number, unique in the process and shared by its clones: an engine that keeps a script world
    /// between rules reads it to tell the next rule of the same call from the first rule of another.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Selected policy facts from the front's per-call process read, not the tool payload.
    /// Do not expose the rest of the peer environment to hosted code or fact traces.
    pub(crate) fn with_peer_environ(mut self, env: &Object) -> Self {
        const KEYS: &[&str] = &[
            "HOME",
            "XDG_CONFIG_HOME",
            "GH_CONFIG_DIR",
            "FLEET_CHAT_NAME",
            "MELD_CHAT_NAME",
            // The seat a launch declares beside its chat name (gen3 `fleetd/seats/identity.py`: "its FLEET_SEAT or
            // FLEET_CHAT_NAME env"); the fact readers' seat resolution reads it (facts/seat.rs `seat_of`), as the
            // PreCompact enrichment already does through the same name in `harness_words`.
            "FLEET_SEAT",
            // The seat's declared role (e.g. `lead`, `hubkeeper`), read by hub-load-guard.
            "FLEET_SEAT_ROLE",
            // The chat duty's own folder when a launch names it (gen3 chatread/_home.py), read by the chat-dir facts.
            "FLEET_CHAT_DIR",
            // A Stop's primary room (gen3 `room_of_payload`): the launch's room, else the checkout PWD names.
            "FLEET_CHAT_ROOM",
            "MELD_CHAT_ROOM",
            "PWD",
            // A power-compact seat's own opt-in (gen3 powercompact.enabled reads it from the caller, crate::powercompact).
            "FLEET_POWER_COMPACT",
            // The caller's command search path: gen3-fence resolves a bare `fab` on it, as the shell will, to tell gen3's
            // client from gen5's (rules/gen3_fence.ts). A list of directories, no credential.
            "PATH",
        ];
        self.peer_environ = Some(PeerEnviron(
            KEYS.iter()
                .filter_map(|&key| {
                    env.get(key)
                        .and_then(Value::as_str)
                        .map(|value| (key.to_owned(), value.to_owned()))
                })
                .collect(),
        ));
        for &key in crate::settle::prompt::HARNESS_WORDS.iter().chain(["FLEET_POWER_COMPACT", "FLEET_SEAT"].iter()) {
            if let Some(value) = env.get(key).and_then(Value::as_str) {
                self.harness_words.0.insert(key.to_owned(), value.to_owned());
            }
        }
        self
    }

    /// The vendor adapter that spoke the call names its harness when the caller's environment did not
    /// or carried only the generic `vendor-cli` transport label.
    pub(crate) fn with_adapter(mut self, name: &str) -> Self {
        let cur = self.harness_words.0.get("FLEET_AGENT_HARNESS").map(|h| h.trim());
        if cur.is_none_or(|h| h.is_empty() || h.eq_ignore_ascii_case("vendor-cli")) {
            self.harness_words.0.insert("FLEET_AGENT_HARNESS".to_owned(), name.to_owned());
        }
        self
    }

    /// For canonical Claude Code hook spellings (`UserPromptSubmit`), replace the generic `vendor-cli`
    /// transport label (used by families on `claude-settings` like `pi`/`cursor`) with the speaking surface.
    pub(crate) fn with_surface(mut self, name: &str) -> Self {
        let cur = self.harness_words.0.get("FLEET_AGENT_HARNESS").map(|h| h.trim());
        if cur.is_some_and(|h| h.eq_ignore_ascii_case("vendor-cli")) {
            self.harness_words.0.insert("FLEET_AGENT_HARNESS".to_owned(), name.to_owned());
        }
        self
    }

    pub(crate) fn harness_words(&self) -> &BTreeMap<String, String> {
        &self.harness_words.0
    }

    pub(crate) fn peer_environ(&self) -> Option<&BTreeMap<String, String>> {
        self.peer_environ.as_ref().map(|peer| &peer.0)
    }

    pub(crate) fn with_session_caller(mut self, caller: sessionstart::Caller) -> Self {
        self.session_caller = Some(std::sync::Arc::new(caller));
        self
    }

    pub(crate) fn session_caller(&self) -> Option<&std::sync::Arc<sessionstart::Caller>> {
        self.session_caller.as_ref()
    }

    pub(crate) fn with_stop_reads(mut self, rec: std::sync::Arc<settle::stopreads::ReadsRec>) -> Self {
        self.stop_reads = Some(rec);
        self
    }

    pub(crate) fn stop_reads(&self) -> Option<&std::sync::Arc<settle::stopreads::ReadsRec>> {
        self.stop_reads.as_ref()
    }

    pub(crate) fn staged(&self) -> &std::sync::Arc<std::sync::Mutex<Vec<effects::ValidatedEffect>>> {
        &self.staged
    }

    /// The binding the front proved for this call's key.
    pub fn with_bound(mut self, bound: Option<Bound>) -> Self {
        self.bound = bound;
        self
    }

    pub fn bound(&self) -> Option<&Bound> {
        self.bound.as_ref()
    }

    /// The call with the instant its answer is due by: every wait its chain makes is bounded by it (crate::apart).
    pub fn with_deadline(mut self, deadline: Option<std::time::Instant>) -> Self { self.deadline = deadline; self }
    pub(crate) fn deadline(&self) -> Option<std::time::Instant> { self.deadline }
    pub(crate) fn with_caller_pid(mut self, pid: Option<i32>) -> Self { self.caller_pid = pid.filter(|p| *p > 0); self }
    pub(crate) fn caller_pid(&self) -> Option<i32> { self.caller_pid }

    /// The after-work this call's fact readers staged, taken once.
    pub(crate) fn take_staged(&self) -> Vec<effects::ValidatedEffect> {
        self.staged.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
    }

    pub fn event(&self) -> Event {
        self.event
    }

    pub fn payload(&self) -> &Object {
        &self.payload
    }
}

static NEXT_CALL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The composed answer of the whole chain, not an individual TypeScript verdict.
#[derive(Debug, PartialEq)]
pub struct Judgment {
    pub verdict: Verdict,
    pub notes: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Allow { updated_input: Option<Object> },
    Refuse { reason: String },
    Missing { reason: String, checks: Vec<String> },
}

/// An evaluation with no authoritative answer. The detail identifies the failing
/// seam (for example, which required rule was missing or could not decide).
#[derive(Debug, Eq, PartialEq)]
pub enum EvaluationError {
    Missing(String),
    Uncertain(String),
    Failed(String),
    Selection(hosted::selection::SelectionError),
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Settled(Judgment),
    Unresolved(EvaluationError),
}

impl Decision {
    pub fn allows(&self) -> bool {
        matches!(
            self,
            Self::Settled(Judgment {
                verdict: Verdict::Allow { .. },
                ..
            })
        )
    }
}

/// The single adapter to the existing hosted TypeScript policy path.
/// `Ok` means the hook has an authoritative judgment. An abstention, missing
/// answer, unresolved fact, or failed evaluation is not itself a whole-hook allow.
pub trait RuleHost {
    fn evaluate(&mut self, call: &Call) -> Result<Judgment, EvaluationError>;
}

/// Ask the host once. Preserve a refusal, unmet requirements or an unresolved
/// evaluation as such; there is no fallback host and no execution here.
pub fn decide(host: &mut dyn RuleHost, call: &Call) -> Decision {
    match host.evaluate(call) {
        Ok(judgment) => Decision::Settled(judgment),
        Err(error) => Decision::Unresolved(error),
    }
}

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
