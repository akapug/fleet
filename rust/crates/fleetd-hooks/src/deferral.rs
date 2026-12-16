//! What a rule that cannot answer a call means for the call (gen5 HARM-1 cure 1, harm1-corpus/1).
//!
//! A rule answers `cannot_decide` with a `not_moved:<cause>` reason when a fact it judges by is missing (gen3 handed such
//! a call whole to its Python front). Gen5 has no front behind it, so one rule's deferral never silences the call: every
//! other rule still runs and its verdict stands, a refusal anywhere first. The deferring rule itself is read from the
//! settings, never from a list here:
//!
//! - it REFUSES, naming itself and the missing fact, where it is deny-capable at this spot: its id is in neither
//!   `judge.advisory_rungs` (rules whose answer is only ever a note) nor `judge.capacity_rungs` (a cap that cannot read
//!   never refuses, owner 11-15), and the event (`Event` or `Event:Tool`) is in `judge.deferral_refuses_on`, the gate
//!   events whose call has not run yet. A new rule is deny-capable until a setting says otherwise.
//! - everywhere else it is skipped: the call goes on with a note naming it, and the step table counts
//!   `(advisory-skip)/<rung>/<cause>`.
//!
//! Either way the deferral is counted (`hook.stats` `not_moved` by cause, `not_moved_rules` by rule). Never an `ask`: a
//! headless seat runs with permissions bypassed, so an ask would stall it.
//!
//! A rule's own `cannot_decide` that is not a deferral (it ran, read the call, and could not tell: the shell parser left
//! part of the command unread, a push target the shell has yet to expand) is unsettled, never a refusal (owner 12-02),
//! except for a collective protection: a rule named in `hooks.refuse_on_cannot_decide` (a guard whose harm reaches past
//! the turn: a forced trunk push, a public push, a credential read) refuses it on the same gate events, naming the
//! rule, why it could not read the call, and the readable form. Only the rule's own verdict (fault `rule`) refuses: a
//! rule that raised, ran past its wall or step budget, or a host that did not answer is an infrastructure failure and
//! never denies. An empty list is the rollback to note-and-count for every rule.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::chains::{OwnedOn, OwnedSelectionDescriptor};
use crate::effects::is_not_moved;
use crate::host::{Fault, RuleAnswer, RuleVerdict};
use crate::Event;

/// Rules whose answer is a note at most: their deferral is skipped, never a refusal.
pub const ADVISORY_RUNGS_KEY: &str = "judge.advisory_rungs";
/// The events (`Event` or `Event:Tool`) where a deny-capable rule's deferral refuses the call.
pub const REFUSES_ON_KEY: &str = "judge.deferral_refuses_on";
/// The rules whose own failure never refuses (`judge.capacity_rungs`, shared with the composer's raise exception).
pub const CAPACITY_RUNGS_KEY: &str = "judge.capacity_rungs";
/// The collective protections whose own `cannot_decide` refuses on a gate event (meta e729172b, 12-08).
pub const REFUSE_ON_CANNOT_DECIDE_KEY: &str = "hooks.refuse_on_cannot_decide";

/// The settings that say what a deferral means, read once per call from the effective settings (catalog defaults under
/// them, so an unset key reads the shipped default, never a list in this file).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeferralPolicy {
    pub advisory: Vec<String>,
    pub refuses_on: Vec<String>,
    pub capacity: Vec<String>,
    /// `hooks.refuse_on_cannot_decide`: the rules whose own `cannot_decide` refuses where a deferral would.
    pub undecided: Vec<String>,
}

fn words(settings: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    settings
        .get(key)
        .or_else(|| crate::facts::catalog_default(key))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn spot_matches(spots: &[String], event: Event, tool: Option<&str>) -> bool {
    let ev = event.as_str();
    let whole = tool.map(|t| format!("{ev}:{t}"));
    spots.iter().any(|s| s == ev || whole.as_deref() == Some(s.as_str()))
}

impl DeferralPolicy {
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        Self {
            advisory: words(settings, ADVISORY_RUNGS_KEY),
            refuses_on: words(settings, REFUSES_ON_KEY),
            capacity: words(settings, CAPACITY_RUNGS_KEY),
            undecided: words(settings, REFUSE_ON_CANNOT_DECIDE_KEY),
        }
    }

    /// Whether `rung`'s own `cannot_decide` (fault `rule`, not a `not_moved:` deferral) refuses a call at
    /// `(event, tool)`: it is a listed collective protection and the spot is a gate event. One lookup in a list of a few
    /// names per verdict, only for a verdict that could not decide.
    pub fn refuses_undecided(&self, rung: &str, event: Event, tool: Option<&str>) -> bool {
        self.undecided.iter().any(|r| r == rung) && spot_matches(&self.refuses_on, event, tool)
    }

    /// Whether `rung`'s deferral refuses a call at `(event, tool)`.
    pub fn refuses(&self, rung: &str, event: Event, tool: Option<&str>) -> bool {
        !self.advisory.iter().any(|r| r == rung)
            && !self.capacity.iter().any(|r| r == rung)
            && spot_matches(&self.refuses_on, event, tool)
    }
}

/// One rule's deferral of one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deferral {
    pub rule: String,
    /// The cause token: what `not_moved:<cause>[:...]` names.
    pub cause: String,
    /// Whether it refuses the call (deny-capable here) or is skipped with a note.
    pub refuses: bool,
}

/// The deferrals among a call's answers, in chain order.
pub fn deferrals(answers: &[RuleAnswer], event: Event, tool: Option<&str>, policy: &DeferralPolicy) -> Vec<Deferral> {
    answers
        .iter()
        .filter_map(|a| match &a.verdict {
            RuleVerdict::CannotDecide { why, .. } if is_not_moved(&a.verdict) => Some(Deferral {
                rule: a.id.clone(),
                cause: deferral_cause(why),
                refuses: policy.refuses(&a.id, event, tool),
            }),
            _ => None,
        })
        .collect()
}

/// The refusal the deny-capable deferrals compose, one line per rule; none when no deferral refuses.
pub fn refusal(deferrals: &[Deferral]) -> Option<String> {
    let lines: Vec<String> = deferrals
        .iter()
        .filter(|d| d.refuses)
        .map(|d| {
            format!(
                "rule {rule} cannot judge: {cause} missing (not_moved:{cause}). A guard that cannot read what it judges by \
                 refuses rather than let the call run unchecked; retry once it reads again.",
                rule = d.rule,
                cause = d.cause
            )
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The rules among a call's answers whose own `cannot_decide` refuses it ([`DeferralPolicy::refuses_undecided`]), in
/// chain order. A host or engine fault (wall, steps, memory, a throw, no answer) is never among them.
pub fn undecided(answers: &[RuleAnswer], event: Event, tool: Option<&str>, policy: &DeferralPolicy) -> Vec<String> {
    answers
        .iter()
        .filter(|a| {
            matches!(&a.verdict, RuleVerdict::CannotDecide { fault: Fault::Rule, .. })
                && !is_not_moved(&a.verdict)
                && policy.refuses_undecided(&a.id, event, tool)
        })
        .map(|a| a.id.clone())
        .collect()
}

/// The refusal one listed rule's `cannot_decide` composes: the rule, why it could not read the call (the shell parser's
/// first unread reason when that is why), and the readable form.
pub fn undecided_refusal(rule: &str, why: &str) -> String {
    const UNREAD: &str = "shell unread (";
    let because = match why.find(UNREAD) {
        Some(at) => {
            let rest = &why[at + UNREAD.len()..];
            let reason = rest.rfind(')').map_or(rest, |end| &rest[..end]);
            format!("the shell parser could not read the command ({reason})")
        }
        None => format!("it could not tell what the call does ({why})"),
    };
    format!(
        "{rule} could not decide this call: {because}. It guards harm that reaches past this turn, so a call it cannot \
         read is refused, not let through. Write it as a plain command it can read: the git push, or the file read, \
         spelled out in literal words, not through a command substitution, a pipe or here-doc into a shell, eval, or a \
         variable the shell has yet to expand. (setting {REFUSE_ON_CANNOT_DECIDE_KEY})"
    )
}

/// The note a skipped deferral leaves beside the call.
pub fn note(d: &Deferral) -> String {
    format!(
        "[fleet {rule}] NOTE: {rule} could not answer this call ({cause} missing); its answer here is advice only, so the \
         call goes on without it. Counted as not_moved:{cause}.",
        rule = d.rule,
        cause = d.cause
    )
}

/// Extract the deferral cause token from a `not_moved:<cause>[:...]` detail string.
pub(crate) fn deferral_cause(why: &str) -> String {
    let rest = why.strip_prefix(crate::effects::NOT_MOVED_PREFIX).unwrap_or(why);
    let head = rest.split(':').next().unwrap_or(rest).trim();
    if head.is_empty() { "unknown".to_string() } else { head.to_string() }
}

/// Publish the loaded rung table in `hook.stats` (`rungs_table`): each rung's `on`, and `advisory` naming the spots
/// where its deferral is skipped rather than refused (absent where it refuses everywhere it reads).
pub fn rungs_table_json(descriptors: &[OwnedSelectionDescriptor], policy: &DeferralPolicy) -> Value {
    Value::Array(
        descriptors
            .iter()
            .map(|d| {
                let mut row = Map::new();
                row.insert("name".into(), json!(d.id));
                let spots: Vec<(Event, Option<&str>, String)> = d
                    .on
                    .iter()
                    .map(|o| match o {
                        OwnedOn::Event(ev) => (*ev, None, ev.as_str().to_string()),
                        OwnedOn::Tool(ev, tool) => (*ev, Some(tool.as_str()), format!("{}:{tool}", ev.as_str())),
                    })
                    .collect();
                row.insert("on".into(), Value::Array(spots.iter().map(|(_, _, s)| json!(s)).collect()));
                let advisory: Vec<Value> = spots
                    .iter()
                    .filter(|(ev, tool, _)| !policy.refuses(&d.id, *ev, *tool))
                    .map(|(_, _, s)| json!(s))
                    .collect();
                if !advisory.is_empty() {
                    row.insert("advisory".into(), Value::Array(advisory));
                }
                Value::Object(row)
            })
            .collect(),
    )
}
