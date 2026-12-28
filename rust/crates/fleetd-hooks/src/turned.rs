//! A hook guard's refusal as the owner's `judge.guard_modes` has it (fleetd_infra::guardmodes): a hosted rule's answer here,
//! a native refusal at its own place in chains/evaluate.rs by the same [`GuardModes::stands`].

use fleetd_infra::guardmodes::{self, GuardModes, TurnedDown};

use crate::deferral::{self, DeferralPolicy};
use crate::host::{Fault, RuleAnswer, RuleVerdict};
use crate::Event;

/// Whether he turned down the guard `row` answers for, by its rule or the part it names.
pub(crate) fn named(modes: &GuardModes, row: &RuleAnswer) -> bool {
    let part = match &row.verdict {
        RuleVerdict::Refuse { name, .. } | RuleVerdict::Missing { name, .. } => name.as_deref(),
        _ => None,
    };
    modes.names(&guardmodes::id(&row.id, part))
}

/// Take out of `row` what the owner turned down: a refusal, missing lines (whole, or one line by its check's name), or a
/// "could not judge" that would refuse here. What is left of the answer says nothing; the note, if any, is in `turned`.
///
/// A rule file stops at its first refusal, so one he turned down may hide another of its names: the id that comes back is
/// the refusal the rule is to be asked past (`Facts.passed_over`). An id comes back once, and is counted once: a rule that
/// gives the same refusal again has nothing else to say.
pub(crate) fn answer(modes: &GuardModes, row: &mut RuleAnswer, event: Event, tool: Option<&str>, policy: &DeferralPolicy, turned: &mut Vec<TurnedDown>) -> Option<String> {
    let refused = matches!(row.verdict, RuleVerdict::Refuse { .. });
    let rule = row.id.as_str();
    let (name, reason) = match &mut row.verdict {
        RuleVerdict::Refuse { reason, name, .. } => (name.as_deref(), reason.clone()),
        RuleVerdict::Missing { lines, name, .. } => {
            if !modes.names(&guardmodes::id(rule, name.as_deref())) {
                let owed = lines.len();
                lines.retain(|line| modes.stands(&guardmodes::id(rule, Some(&line.check)), line.why.clone(), turned).is_some());
                if owed == 0 || !lines.is_empty() {
                    return None;
                }
                row.verdict = RuleVerdict::Abstain;
                row.effects.clear();
                return None;
            }
            (name.as_deref(), lines.iter().map(|line| line.why.as_str()).collect::<Vec<_>>().join(" "))
        }
        RuleVerdict::CannotDecide { .. } => {
            let answers = std::slice::from_ref(&*row);
            let deferred = deferral::refusal(&deferral::deferrals(answers, event, tool, policy));
            let reason = deferred.or_else(|| match &row.verdict {
                RuleVerdict::CannotDecide { fault: Fault::Rule, why } if !deferral::undecided(answers, event, tool, policy).is_empty() => {
                    Some(deferral::undecided_refusal(rule, why))
                }
                _ => None,
            });
            (None, reason?)
        }
        _ => return None,
    };
    let id = guardmodes::id(rule, name);
    let before = turned.len();
    if modes.stands(&id, reason, turned).is_some() {
        return None;
    }
    row.verdict = RuleVerdict::Abstain;
    row.effects.clear();
    if turned[..before].iter().any(|down| down.id == id) {
        turned.truncate(before);
        return None;
    }
    refused.then_some(id)
}
