//! Duty 6: hooks engine + rule host (TS rules kept).
//!
//! Unsafe code is denied everywhere here. The exception is the QuickJS embedding (`quickjs`): each FFI function or
//! block is allowed alone and says why.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde_json::{Map, Value};

#[cfg(test)]
#[path = "../../../testsupport/census_row.rs"]
mod census_row;
/// The rule wall the crate's own tests run under: the file of tests/suite.rs, which names this crate from outside.
#[cfg(test)]
extern crate self as fleetd_hooks;
#[cfg(test)]
#[path = "../../../testsupport/rulewall.rs"]
mod rulewall;
// The one wait for an event (rust/testsupport/wait.rs); `testwait` is this crate's own module for the unit tests under
// src/, so each file reaches it as `crate::testwait` instead of loading a second copy of the file by path.
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
mod testwait;
pub mod adapters;
pub mod aftlog;
pub mod answer_limit;
pub mod deferral;
pub mod afterpool;
pub mod apart;
mod askedpane;
mod away_ending;
pub mod calibrate;
pub mod chains;
pub mod chatdelivery;
pub mod door_index;
pub mod door_store;
pub mod duty;
pub mod editcheck;
pub mod effects;
pub mod facts;
pub(crate) mod fireobserve;
mod lookup;
pub mod friction;
pub mod friction_record;
mod ghosttip;
mod guard_life;
pub mod turnnote;
mod heldwall;
pub mod helper;
pub mod holds;
pub mod hooktext;
pub mod host;
pub mod hosted;
pub mod hubcost;
pub mod idle_answers;
pub mod inject;
pub mod localread;
mod inject_format;
pub mod payload;
pub mod pinned;
pub mod pinnedlane;
pub mod plancases;
pub mod owner_turn_pass;
pub mod ownerbackfill;
pub mod history;
pub mod pa_hint;
mod panecustody;
mod peerenv;
pub mod powercompact;
pub mod prompt_hold;
mod prompt_lanes;
mod selfsense;
#[cfg(test)]
mod selfsense_tests;
mod published;
pub mod quickjs;
mod refusaltell;
pub mod secondtime;
pub mod sessionstart;
pub mod settle;
pub(crate) mod static_notes;
pub mod spawnreserve;
pub mod strip;
pub mod tailmeter;
pub mod transcript_tail;
mod turned;
pub mod verbs;
pub mod watchrenew;
#[cfg(test)]
mod away_inject_27_tests;
#[cfg(test)]
#[path = "test_call.rs"]
mod call;
#[cfg(test)]
mod hook_p95_cure_tests;
#[cfg(test)]
mod timer_turn_tests;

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
    out.extend(transcript_tail::census());
    out.push(adapters::checkpoint_census());
    out.extend(facts::seat::census());
    out.extend(facts::refocus_goal::census());
    out.extend(facts::ownerwords::census());
    out.extend(facts::capacity_hubcost::census());
    out.extend(published::census());
    out.extend(friction::census());
    out.extend(verbs::census());
    out.extend(pa_hint::census());
    out.extend(aftlog::census());
    out.push(watchrenew::census());
    out
}

/// The stamps that mark a call as not the seat's own: a subagent, a helper, a sidechain or a machine envelope.
pub(crate) const MACHINE_STAMPS: [&str; 7] = ["agent_id", "agentId", "agent_type", "isSidechain", "isMeta", "isSynthetic", "isCompactSummary"];

/// The stamps that mark a prompt as a machine envelope, not a real prompt: a sidechain result, a meta or synthetic message, a compaction summary.
pub(crate) const MACHINE_ENVELOPE_STAMPS: [&str; 4] = ["isSidechain", "isMeta", "isSynthetic", "isCompactSummary"];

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

    pub const fn is_gate(self) -> bool {
        matches!(self, Self::PreToolUse | Self::Stop)
    }

    /// The events whose answer renders its notes as `additionalContext`, the one list every reader holds
    /// (adapters.rs `is_context_event`, chains.rs's delivery gate, the answer carry). A Stop is NOT one of them:
    /// its harness reads no context, so a note written at the turn's end waits in the session's carry
    /// (crate::answer_limit) for the next prompt or tool answer to hand over, once.
    pub const fn renders_notes(self) -> bool {
        matches!(
            self,
            Self::PreToolUse
                | Self::PostToolUse
                | Self::PostToolUseFailure
                | Self::SubagentStart
                | Self::SessionStart
                | Self::UserPromptSubmit
        )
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
    EventMismatch,
}

/// The adapter's canonical event and normalized payload for one host evaluation.
#[derive(Clone, Debug)]
pub struct Call {
    event: Event,
    payload: payload::Payload,
    peer_environ: Option<PeerEnviron>,
    /// A SessionStart's caller, read natively from the whole peer environment before the call is evaluated
    /// ([`sessionstart::Caller`]); the `sessionstart.answer` fact reads it, hosted code sees only what that fact answers.
    session_caller: Option<std::sync::Arc<sessionstart::Caller>>,
    /// The caller's harness words (`settle::prompt::HARNESS_WORDS`), for the prompt ledger's row only: never a fact.
    harness_words: PeerEnviron,
    /// A live Stop's reads record (`settle::stopreads`): its fact readers tap what they answer into it.
    stop_reads: Option<std::sync::Arc<settle::stopreads::ReadsRec>>,
    staged: std::sync::Arc<std::sync::Mutex<Vec<effects::ValidatedEffect>>>,
    /// The seat and harness session the front proved for this call's key ([`Bound`]); none for an unsigned client.
    bound: Option<Bound>,
    /// The hook call's wall deadline from the duty, when bounded.
    deadline: Option<std::time::Instant>,
    /// The kernel-attested pid of the hook client (the front's SO_PEERCRED read), the `caller.lineage` fact's root.
    caller_pid: Option<i32>,
    /// Wall-clock unix seconds when this hook call arrived at `HooksDuty::handle_policy` (before rule/fact latency).
    asked_at: Option<f64>,
    /// The helper this call speaks for where its program's payload names none ([`helper::of`]).
    helper: Option<String>,
    /// The vendor adapter that normalized this call (`"devin"`, `"agy"`, ...), or `None` for canonical Claude spellings.
    adapter: Option<&'static str>,
    /// This call's own number, process-wide ([`Call::seq`]).
    seq: u64,
    /// The guards the owner turned down, and those of them it was already refused by (rules/host.d.ts `Facts`).
    turned_down: Vec<String>,
    passed_over: Vec<String>,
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
    /// The call over a payload already read, which it shares and never copies.
    pub fn new(event: Event, payload: impl Into<payload::Payload>) -> Result<Self, InputError> {
        let payload = payload.into();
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
            helper: None,
            adapter: None,
            staged: Default::default(),
            bound: None,
            deadline: None,
            caller_pid: None,
            asked_at: None,
            seq: NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            turned_down: Vec::new(),
            passed_over: Vec::new(),
        })
    }

    /// This hook call's number, unique in the process and shared by its clones: an engine that keeps a script world
    /// between rules reads it to tell the next rule of the same call from the first rule of another.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Selected policy facts from the front's per-call process read, not the tool payload.
    /// Do not expose the rest of the peer environment to hosted code or fact traces: [`peerenv`] holds the names.
    pub(crate) fn with_peer_environ(mut self, env: &Object) -> Self {
        self.peer_environ = Some(PeerEnviron(
            peerenv::HANDED.iter()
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

    /// The call speaks for the helper `id` ([`helper::of`]).
    pub(crate) fn with_helper(mut self, id: String) -> Self {
        self.helper = Some(id);
        self
    }

    /// The helper this call speaks for, when it is one (`Main`/`Untold` callers read None).
    pub(crate) fn helper(&self) -> Option<&str> {
        self.helper.as_deref()
    }

    /// The payload the hosted rules and their facts read: the call's own, with a helper's id where they look for it.
    pub(crate) fn rule_payload(&self) -> payload::Payload {
        let mut payload = self.payload.clone();
        if let Some(id) = &self.helper {
            payload.insert("agent_id".into(), Value::String(id.clone()));
        }
        payload
    }

    /// The vendor adapter that spoke the call names its harness when the caller's environment did not
    /// or carried only the generic `vendor-cli` transport label.
    pub(crate) fn with_adapter(mut self, name: &'static str) -> Self {
        self.adapter = Some(name);
        let cur = self.harness_words.0.get("FLEET_AGENT_HARNESS").map(|h| h.trim());
        if cur.is_none_or(|h| h.is_empty() || h.eq_ignore_ascii_case("vendor-cli")) {
            self.harness_words.0.insert("FLEET_AGENT_HARNESS".to_owned(), name.to_owned());
        }
        self
    }

    pub(crate) fn adapter(&self) -> Option<&'static str> {
        self.adapter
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

    /// The call as his rules are asked it when he turned a guard down: `turned_down` are all he named.
    pub(crate) fn with_turned_down(mut self, ids: Vec<String>) -> Self { self.turned_down = ids; self }
    /// The call as a rule is asked it again, past its refusal by the guard `id` ([`crate::turned`]). It is a call of its
    /// own number: a script world hands a rule the scalars of the number it was last begun with.
    pub(crate) fn past(&self, id: String) -> Self {
        let mut next = self.clone();
        next.passed_over.push(id);
        next.seq = NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        next
    }
    /// What a rule is told of the owner's word, by name; nothing at all while he turned no guard down.
    pub(crate) fn guards_down(&self) -> impl Iterator<Item = (&'static str, &Vec<String>)> {
        [("turned_down", &self.turned_down), ("passed_over", &self.passed_over)].into_iter().filter(|(_, ids)| !ids.is_empty())
    }

    /// The call with `tool_input.command` replaced for pre-judge rewrite evaluation (every rung still judges it).
    pub(crate) fn with_command(&self, command: String) -> Self {
        let mut next = self.clone();
        let mut map = (*self.payload).clone();
        if let Some(input) = map.get_mut("tool_input").and_then(serde_json::Value::as_object_mut) {
            input.insert("command".into(), serde_json::Value::String(command));
        }
        next.payload = map.into();
        next
    }
    pub(crate) fn deadline(&self) -> Option<std::time::Instant> { self.deadline }
    pub(crate) fn with_caller_pid(mut self, pid: Option<i32>) -> Self { self.caller_pid = pid.filter(|p| *p > 0); self }
    pub(crate) fn caller_pid(&self) -> Option<i32> { self.caller_pid }
    pub(crate) fn with_asked_at(mut self, at: Option<f64>) -> Self { self.asked_at = at.filter(|t| t.is_finite() && *t > 0.0); self }
    pub(crate) fn asked_at(&self) -> Option<f64> { self.asked_at }

    /// The after-work this call's fact readers staged, taken once.
    pub(crate) fn take_staged(&self) -> Vec<effects::ValidatedEffect> {
        self.staged.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
    }

    pub fn event(&self) -> Event {
        self.event
    }

    pub fn payload(&self) -> &payload::Payload {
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

pub fn mount_beat_passes(bones: &fleetd_bones::Bones, global: &std::path::Path) -> Result<(), String> {
    history::mount_beat(bones, global)?;
    editcheck::mount_beat(bones, global)?;
    Ok(())
}

/// The unit tests' allocator: System's, counting each thread's heap high water for the ledger-stream memory teeth.
#[cfg(test)]
#[path = "../../fleetd-infra/tests/support/teeth.rs"]
mod teeth;
#[cfg(test)]
#[global_allocator]
static PEAK: teeth::PeakCounting = teeth::PeakCounting;
