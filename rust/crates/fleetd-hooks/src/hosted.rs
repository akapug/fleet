
mod prior_art;
pub mod selection;

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::Value;

use self::selection::{AuthenticatedHook, SelectionError, ServerSelection, UnsettledSelection};
use crate::effects::is_not_moved;
use crate::{
    Call, EvaluationError, Event, Fault, HostedHost, Judgment, Line, Object, PinnedManifest,
    RuleAnswer, RuleVerdict, SnapshotId, Verdict,
};

pub const DEFAULT_REFUSAL_MAX_CHARS: usize = 1600;
pub const DEFAULT_PRIOR_ART_SWEEP: &str = "tools/prior-art <keywords>";
const PRIOR_ART_SWEEP_ELSEWHERE: &str = "`git log origin/HEAD -i --grep=<words>` names the earlier work on the topic, \
`git log -S <name> -- <path>` the attempts that failed before today's code";
/// The missing-line checks whose answer the prior-art sweep finds (`rules/class_brief.ts` PRIOR_ART_LINE, HISTORY_LINE).
const PRIOR_ART_CHECKS: &[&str] = &["prior-art", "prior-art-history"];
pub const DEFAULT_BYPASS_PREFIX: &str = "bypass:";

pub const MUTATING_RUNGS: &[&str] = &[
    "force-push",
    "credential-read",
    "pkill-pattern",
    "owner-door",
    "public-push",
    "file-write",
    "shared-checkout",
    "stash-lane",
    "actions",
    "pane-typing",
    "seat-attribution",
];

/// The tools that write a file by name.
pub(crate) const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// The shell tools whose command can write a file or run a mutating command.
const SHELL_TOOLS: &[&str] = &["Bash", "Monitor"];

/// Whether a rule that gave no answer leaves the other rules to judge the call: the run goes on, and the composer notes
/// the rule that failed. Its own `cannot_decide` and its raise always do. On a write or shell call about to run
/// (`PreToolUse` of [`EDIT_TOOLS`] or [`SHELL_TOOLS`]) so does every other fault, a wall, a step or memory limit or a
/// fact that did not read among them: the call's only other answer is none, and an unanswered write or command runs
/// past the rules that would refuse it. The failed rule itself never refuses (setting `hooks.refuse_on_cannot_decide`).
/// A call past its own deadline ends the run.
fn leaves_the_others(event: Event, tool: Option<&str>, fault: Fault, why: &str) -> bool {
    matches!(fault, Fault::Threw | Fault::Rule)
        || (event == Event::PreToolUse
            && tool.is_some_and(|tool| EDIT_TOOLS.contains(&tool) || SHELL_TOOLS.contains(&tool))
            && !why.starts_with(crate::apart::LATE))
}

/// Settings-driven options for the single whole-hook answer composer ([`compose_answers`]).
#[derive(Clone, Debug)]
pub struct ComposeOptions {
    /// Resolved `hub_cost.summary_chars`; zero disables generated summaries.
    pub summary_chars: usize,
    /// Resolved `judge.refusal_max_chars`; zero disables refusal truncation.
    pub refusal_max_chars: usize,
    /// Resolved `judge.capacity_rungs` whose thrown errors allow with a note.
    pub capacity_rungs: Vec<String>,
    /// Resolved `friction.bypass_prefix` used in unsettled/capacity notes.
    pub bypass_prefix: String,
    /// When false, an allow verdict requires whole-hook coverage proof (`Coverage::WholeHook`).
    pub whole_hook_coverage: bool,
    pub apply_capacity_mutating_exceptions: bool,
    /// What a rule's deferral means for the call ([`crate::deferral`]).
    pub deferral: crate::deferral::DeferralPolicy,
    /// Resolved `classbrief.prior_art_sweep`: the command a refusal missing a PRIOR-ART line names; empty names none.
    pub prior_art_sweep: String,
    /// Whether a brief that lacks class-brief lines is held (`classbrief.mode=refuse`, a choice a host makes) or, as shipped,
    /// starts with those lines beside it as a note: nothing outside the author's own turn is at risk in a brief's form.
    pub brief_lines_hold: bool,
    /// Resolved `judge.pa_equivalents`, `judge.pa_equivalent_rules` and `classbrief.pa_angle` ([`crate::pa_hint`]).
    pub pa: crate::pa_hint::PaHints,
    /// Whether the answer may change what the call runs (`crate::adapters::may_change_input`). When false a rule's change is
    /// left out, and its note, which tells of that change, with it.
    pub may_change_input: bool,
}

impl Default for ComposeOptions {
    fn default() -> Self {
        Self {
            summary_chars: 0,
            refusal_max_chars: DEFAULT_REFUSAL_MAX_CHARS,
            capacity_rungs: vec!["subagent-cap".into()],
            bypass_prefix: DEFAULT_BYPASS_PREFIX.into(),
            whole_hook_coverage: true,
            apply_capacity_mutating_exceptions: true,
            deferral: crate::deferral::DeferralPolicy::from_settings(&Default::default()),
            prior_art_sweep: DEFAULT_PRIOR_ART_SWEEP.into(),
            brief_lines_hold: false,
            pa: crate::pa_hint::PaHints::shipped(),
            may_change_input: true,
        }
    }
}

type Result<T> = std::result::Result<T, EvaluationError>;

/// What the host makes of each answer as it arrives, and the refusal the rule is to be asked past, if one.
pub(crate) type Answering<'a> = &'a mut dyn FnMut(&mut RuleAnswer) -> Option<String>;

pub type RungTiming = (String, f64, u64);

/// The adapter's borrow of one loaded, immutable host snapshot. The
/// trusted caller supplies the manifest and engine identity independently of
/// that host. This is a typed, in-process boundary, not a wire attestation.
pub struct BoundHostedHost<'a> {
    host: &'a HostedHost,
    manifest: &'a PinnedManifest,
    snapshot: SnapshotId,
}

impl<'a> BoundHostedHost<'a> {
    pub fn bind(
        host: &'a HostedHost,
        manifest: &'a PinnedManifest,
        expected_engine: &str,
    ) -> Result<Self> {
        let bound = Self {
            host,
            manifest,
            snapshot: manifest.snapshot_id(expected_engine),
        };
        bound.check_snapshot()?;
        Ok(bound)
    }

    fn check_snapshot(&self) -> Result<()> {
        if self.host.snapshot_id() != &self.snapshot {
            return Err(EvaluationError::Uncertain(
                "loaded hosted snapshot does not match the caller's manifest and engine".into(),
            ));
        }
        Ok(())
    }

    /// Resolve and run a hosted batch in the server's configured order.
    pub fn run<'call>(
        &mut self,
        context: &AuthenticatedHook<'call>,
        config: &ServerSelection<'_>,
    ) -> Result<CheckedHostedBatch<'call>> {
        let mut facts = self.host.call_facts(context.call);
        self.run_inner(context, config, false, None, &mut facts)
            .map(|(batch, _)| batch)
    }

    pub fn run_for_settlement<'call>(
        &self,
        context: &AuthenticatedHook<'call>,
        config: &ServerSelection<'_>,
    ) -> Result<(CheckedHostedBatch<'call>, Vec<RungTiming>)> {
        let mut facts = self.host.call_facts(context.call);
        self.run_inner(context, config, true, None, &mut facts)
    }

    pub fn run_for_settlement_answering<'call>(
        &self,
        context: &AuthenticatedHook<'call>,
        config: &ServerSelection<'_>,
        facts: &mut Box<dyn crate::host::FactHost>,
        answer: Answering<'_>,
    ) -> Result<(CheckedHostedBatch<'call>, Vec<RungTiming>)> {
        self.run_inner(context, config, true, Some(answer), facts)
    }

    fn check_descriptors(
        &self,
        ids: &[&str],
        phases: &[&str],
        event: &str,
        tool: Option<&str>,
    ) -> Result<()> {
        for &id in ids {
            let issue = match self.host.descriptor(id).filter(|_| self.manifest.digest(id).is_some()) {
                Some(d) if d.id == id && phases.contains(&d.phase.as_str()) && d.reads(event, tool) => continue,
                Some(_) => UnsettledSelection::DescriptorMismatch(id.into()),
                None => UnsettledSelection::DescriptorUnavailable(id.into()),
            };
            return Err(EvaluationError::Selection(SelectionError::Unsettled(issue)));
        }
        Ok(())
    }

    pub fn run_settle(&self, call: &Call, ids: &[&str], facts: &mut Box<dyn crate::host::FactHost>) -> Result<Vec<RuleAnswer>> {
        self.check_snapshot()?;
        let tool = call.payload().get("tool_name").and_then(serde_json::Value::as_str);
        self.check_descriptors(ids, &["settle"], call.event().as_str(), tool)?;
        let mut rows = Vec::with_capacity(ids.len());
        self.host
            .run_selected(call, ids, facts, crate::host::Hold::SETTLEMENT, &mut |row, _, _| {
                rows.push(row);
                true
            })
            .map_err(|err| EvaluationError::Failed(format!("hosted settle run: {err}")))?;
        self.check_snapshot()?;
        if rows.len() != ids.len() || rows.iter().zip(ids).any(|(row, id)| row.id != *id) {
            return Err(EvaluationError::Missing("hosted settle run did not answer every pack".into()));
        }
        Ok(rows)
    }

    fn run_inner<'call>(
        &self,
        context: &AuthenticatedHook<'call>,
        config: &ServerSelection<'_>,
        allow_effects: bool,
        mut answer: Option<Answering<'_>>,
        facts: &mut Box<dyn crate::host::FactHost>,
    ) -> Result<(CheckedHostedBatch<'call>, Vec<RungTiming>)> {
        self.check_snapshot()?;
        let expected_ids = config.resolve(context).map_err(EvaluationError::Selection)?;
        let call = context.call;
        self.check_descriptors(&expected_ids, &["preflight", "judge"], call.event().as_str(), context.tool)?;

        let mut rows = Vec::with_capacity(expected_ids.len());
        let mut timings = Vec::with_capacity(expected_ids.len());
        let mut failure = None;
        let hold = if allow_effects { crate::host::Hold::SETTLEMENT } else { crate::host::Hold::STRICT };
        // The call as the next rules are asked it, and what the rule being asked again took so far.
        let (mut asked, mut spent) = (None::<Call>, (0.0, 0u64));
        let (from, report) = loop {
            let from = rows.len();
            let mut past = None;
            let report = self
                .host
                // The sink ends the run on a refusal, a host failure (but for a write: leaves_the_others), and (settling no
                // effects) on any CannotDecide or effect.
                .run_selected(asked.as_ref().unwrap_or(call), &expected_ids[from..], facts, hold, &mut |mut row, wall, read_bytes| {
                    // A rung's time is its rule's wall where it ran, and what the host's own answer to it took here.
                    let answered = Instant::now();
                    past = answer.as_mut().and_then(|answer| answer(&mut row));
                    spent.0 += (wall + answered.elapsed()).as_secs_f64() * 1000.0;
                    spent.1 += read_bytes;
                    let at = rows.len();
                    failure = if expected_ids.get(at).copied() != Some(row.id.as_str()) {
                        Some(EvaluationError::Uncertain(format!("unexpected hosted rule {:?} at position {at}", row.id)))
                    } else if !allow_effects && !row.effects.is_empty() {
                        Some(EvaluationError::Uncertain("hosted effects require settlement".into()))
                    } else if let RuleVerdict::CannotDecide { why, fault } = &row.verdict {
                        // A rule's `not_moved:` deferral (fault Rule) is its own answer: the run goes on to every other rule.
                        if allow_effects && leaves_the_others(call.event(), context.tool, *fault, why) {
                            None
                        } else {
                            Some(unresolved(&row.id, fault.name(), why))
                        }
                    } else {
                        None
                    };
                    if failure.is_some() || past.is_some() {
                        return false;
                    }
                    let (elapsed, read_bytes) = std::mem::take(&mut spent);
                    timings.push((row.id.clone(), elapsed, read_bytes));
                    let stop = matches!(row.verdict, RuleVerdict::Refuse { .. });
                    rows.push(row);
                    !stop
                })
                .map_err(|err| EvaluationError::Failed(format!("hosted run: {err}")))?;
            if let Some(error) = failure.take() {
                return Err(error);
            }
            match past {
                Some(id) => asked = Some(asked.as_ref().unwrap_or(call).past(id)),
                None => break (from, report),
            }
        };

        self.check_snapshot()?;
        let terminal = rows.last().filter(|row| matches!(row.verdict, RuleVerdict::Refuse { .. }));
        if report.ran != rows.len() - from || report.stopped.as_deref() != terminal.map(|row| row.id.as_str()) {
            return Err(EvaluationError::Uncertain("hosted run report does not match its answers".into()));
        }
        if terminal.is_none() && rows.len() != expected_ids.len() {
            return Err(EvaluationError::Missing("hosted run did not exhaust the caller's selection".into()));
        }
        Ok((CheckedHostedBatch { call, snapshot: self.snapshot.clone(), rows }, timings))
    }
}

/// A typed handoff for only the hosted batch: a checked full selection or its
/// explicitly refused prefix. This does not establish whole-hook coverage, fact
/// parity, a final judgment, or permission to run a rewrite or an effect.
pub struct CheckedHostedBatch<'call> {
    call: &'call Call,
    snapshot: SnapshotId,
    rows: Vec<RuleAnswer>,
}

impl<'call> CheckedHostedBatch<'call> {
    pub fn call(&self) -> &'call Call {
        self.call
    }

    pub fn snapshot_id(&self) -> &SnapshotId {
        &self.snapshot
    }

    pub fn answers(&self) -> &[RuleAnswer] {
        &self.rows
    }
}

pub fn cap_refusal(text: &str, max_chars: usize) -> String {
    if max_chars == 0 || text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    let trimmed = match cut.rfind('\n') {
        Some(pos) => &cut[..pos],
        None => &cut,
    };
    format!("{trimmed}\n\u{2026}")
}

pub fn command_summary(command: &str, summary_chars: usize) -> String {
    if summary_chars == 0 {
        return String::new();
    }
    let Some(first) = command
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
    else {
        return String::new();
    };
    if first.chars().count() <= summary_chars {
        first.to_owned()
    } else {
        let keep = summary_chars.saturating_sub(1).max(1);
        let cut: String = first.chars().take(keep).collect();
        format!("{}\u{2026}", cut.trim_end())
    }
}

pub fn compose_answers(
    call: &Call,
    answers: &[RuleAnswer],
    options: &ComposeOptions,
) -> Result<(Judgment, Option<&'static str>)> {
    let tool = call.payload().get("tool_name").and_then(Value::as_str);
    let mut comp = Composition { event: Some(call.event()), ..Composition::default() };
    for answer in answers {
        if comp.refusal.is_some() {
            break;
        }
        comp.record(answer, tool, options)?;
    }
    comp.finish(call, options)
}

/// The rule whose missing lines are a note unless the host's `classbrief.mode` is `refuse`.
pub(crate) const CLASS_BRIEF: &str = "class-brief";

/// How a brief's missing lines are said: as the refusal, beside another rule's refusal, or as a note on a spawn that goes on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Said {
    Refused,
    BesideRefusal,
    Noted,
}

#[derive(Default)]
struct Composition {
    event: Option<Event>,
    refusal: Option<String>,
    /// The rule whose refusal stands (`refusal`).
    refused_by: Option<String>,
    /// The rules that deferred (`not_moved:`), each refusing or skipped ([`crate::deferral`]).
    deferred: Vec<crate::deferral::Deferral>,
    /// The refusals of listed collective protections that could not decide (`hooks.refuse_on_cannot_decide`).
    undecided: Vec<String>,
    missing: bool,
    /// The lines a class-brief answer names while they do not hold the call ([`ComposeOptions::brief_lines_hold`]).
    hinted: Option<Box<Composition>>,
    notes: Vec<String>,
    lines: Vec<Line>,
    also: Vec<String>,
    switches: Vec<String>,
    prefix: String,
    wrappers: String,
    fields: Object,
    command: Option<String>,
    /// The rule whose wrapper prefix admitted the call as heavy (the hub-cost measuring trap), when it is one of
    /// `judge.pa_equivalent_rules`: its `git grep` may run as the assistant grep ([`crate::pa_hint::PaHints::grep_rewrite`]).
    heavy_by: Option<String>,
}

impl Composition {
    fn record(
        &mut self,
        answer: &RuleAnswer,
        tool: Option<&str>,
        options: &ComposeOptions,
    ) -> Result<()> {
        match &answer.verdict {
            RuleVerdict::Abstain => {}
            RuleVerdict::Refuse { reason, .. } => {
                if self.refusal.is_none() {
                    self.refusal = Some(reason.clone());
                    self.refused_by = Some(answer.id.clone());
                }
            }
            RuleVerdict::Missing {
                lines,
                also,
                switches,
                ..
            } => {
                let owed = if answer.id == CLASS_BRIEF && !options.brief_lines_hold {
                    self.hinted.get_or_insert_with(Box::default)
                } else {
                    self.missing = true;
                    &mut *self
                };
                for line in lines {
                    unique(&mut owed.lines, line.clone());
                }
                for item in also {
                    unique(&mut owed.also, item.clone());
                }
                for item in switches {
                    unique(&mut owed.switches, item.clone());
                }
            }
            RuleVerdict::Note { text } => {
                if !text.is_empty() {
                    self.notes.push(text.clone());
                }
            }
            RuleVerdict::Prefix { .. } if !options.may_change_input => {}
            RuleVerdict::Rewrite { fields, command, prefix, .. }
                if !options.may_change_input && (!fields.is_empty() || command.is_some() || !prefix.is_empty()) => {}
            RuleVerdict::Prefix { text } => {
                self.prefix.push_str(text);
            }
            RuleVerdict::Rewrite {
                fields,
                command,
                prefix,
                note,
                prefix_takes_arg,
            } => {
                self.fields.extend(fields.clone());
                if let Some(cmd) = command {
                    self.command = Some(cmd.clone());
                }
                if *prefix_takes_arg && !prefix.is_empty() {
                    self.wrappers.push_str(prefix);
                    if self.heavy_by.is_none() && options.pa.rules.iter().any(|r| r == &answer.id) {
                        self.heavy_by = Some(answer.id.clone());
                    }
                } else {
                    self.prefix.push_str(prefix);
                }
                if let Some(text) = note.as_deref().filter(|s| !s.is_empty()) {
                    self.notes.push(text.to_owned());
                }
            }
            RuleVerdict::CannotDecide { why, fault } => {
                if !options.apply_capacity_mutating_exceptions {
                    return Err(unresolved(&answer.id, fault.name(), why));
                }
                if is_not_moved(&answer.verdict) {
                    let refuses = self.event.is_some_and(|ev| options.deferral.refuses(&answer.id, ev, tool));
                    self.deferred.push(crate::deferral::Deferral {
                        rule: answer.id.clone(),
                        cause: crate::deferral::deferral_cause(why),
                        detail: crate::deferral::deferral_detail(why),
                        refuses,
                    });
                    return Ok(());
                }
                let id = answer.id.as_str();
                let is_mutating = MUTATING_RUNGS.contains(&id);
                let is_capacity = options.capacity_rungs.iter().any(|r| r == id);
                let is_edit_tool = tool.is_some_and(|t| EDIT_TOOLS.contains(&t));
                let unsettled_note = |cause: &str| {
                    format!(
                        "[fleet argv-guard] NOTE: {id} could not settle this call ({cause}); call allowed, an unsettled guard never refuses. Counted as {}guard-unsettled.{id}.",
                        options.bypass_prefix
                    )
                };
                match fault {
                    Fault::Threw => {
                        if !is_mutating && is_capacity {
                            let exc = exception_class(why);
                            self.notes.push(format!(
                                "[fleet argv-guard] NOTE: {id} could not check this call (it raised {exc}); call allowed, a capacity guard that cannot read never refuses. Counted as {}cant-tell.{id}.",
                                options.bypass_prefix
                            ));
                        } else if is_mutating || is_edit_tool {
                            self.notes.push(unsettled_note("rung-raised"));
                        }
                    }
                    Fault::Rule => {
                        if self.event.is_some_and(|ev| options.deferral.refuses_undecided(id, ev, tool)) {
                            self.undecided.push(crate::deferral::undecided_refusal(id, why));
                        } else if is_mutating {
                            self.notes.push(unsettled_note("cannot-decide"));
                        }
                    }
                    fault if self.event.is_some_and(|ev| leaves_the_others(ev, tool, *fault, why)) => {
                        if !(id == "hub-cost" && *fault == Fault::FactUnresolved && why.contains("exceeds cap")) {
                            self.notes.push(unsettled_note(&format!("{}: {why}", fault.name())));
                        }
                    }
                    _ => return Err(unresolved(id, fault.name(), why)),
                }
            }
        }
        Ok(())
    }

    fn finish(mut self, call: &Call, options: &ComposeOptions) -> Result<(Judgment, Option<&'static str>)> {
        // A rule's refusal or missing lines stand first; only then does a deny-capable deferral refuse, and a skipped one
        // leaves its note.
        let deferral_refusal = crate::deferral::refusal(&self.deferred);
        let deferral_refusal = match (deferral_refusal, self.undecided.is_empty()) {
            (held, true) => held,
            (held, false) => Some(held.into_iter().chain(self.undecided.drain(..)).collect::<Vec<_>>().join("\n")),
        };
        self.notes.extend(self.deferred.iter().filter(|d| !d.refuses).filter_map(crate::deferral::note_if_loud));
        if let Some(hinted) = self.hinted.take() {
            if self.refusal.is_some() || self.missing {
                // Another rule holds this spawn: the brief's lines ride its one retry, not a note on a helper that started.
                self.missing = true;
                hinted.lines.into_iter().for_each(|line| unique(&mut self.lines, line));
                hinted.also.into_iter().for_each(|item| unique(&mut self.also, item));
                hinted.switches.into_iter().for_each(|item| unique(&mut self.switches, item));
            } else if deferral_refusal.is_none() {
                self.notes.push(cap_refusal(&hinted.missing_reason(Said::Noted, call, options), options.refusal_max_chars));
            }
        }
        let mut rewrote = None;
        let verdict = if let Some(ref reason) = self.refusal {
            // A hub-heavy call's refusal names the configured pa call that does its job off the hub (crate::pa_hint).
            let pa = self
                .refused_by
                .as_deref()
                .filter(|_| self.event == Some(Event::PreToolUse))
                .and_then(|rule| options.pa.for_refusal(rule, call.payload(), reason));
            let reason = match pa {
                Some(line) => format!("{reason}\n{line}"),
                None => reason.clone(),
            };
            let reason = if self.missing {
                let full = format!(
                    "{reason}\n{}",
                    self.missing_reason(Said::BesideRefusal, call, options)
                );
                cap_refusal(&full, options.refusal_max_chars)
            } else {
                reason
            };
            Verdict::Refuse { reason }
        } else if self.missing {
            let mut checks = Vec::new();
            for line in &self.lines {
                unique(&mut checks, line.check.clone());
            }
            let reason = cap_refusal(&self.missing_reason(Said::Refused, call, options), options.refusal_max_chars);
            Verdict::Missing { reason, checks }
        } else if let Some(reason) = deferral_refusal {
            Verdict::Refuse { reason }
        } else if !options.whole_hook_coverage {
            return Err(EvaluationError::Uncertain(
                "hosted batch does not prove the whole hook".into(),
            ));
        } else {
            // A heavy `git grep` a hub-cost rule admitted runs as the assistant grep inside the same trap (crate::pa_hint),
            // unless a rule already rewrote the command itself.
            let path = call.peer_environ().and_then(|env| env.get("PATH")).map(String::as_str);
            let pa = match (&self.heavy_by, &self.command) {
                (Some(rule), None) if self.event == Some(Event::PreToolUse) => {
                    options.pa.grep_rewrite(rule, call.payload(), path)
                }
                _ => None,
            };
            if let Some(command) = pa {
                self.command = Some(command);
                rewrote = Some(crate::pa_hint::GREP_REWRITE_RUNG);
            }
            Verdict::Allow {
                updated_input: self.updated_input(call, options.summary_chars)?,
            }
        };
        Ok((
            Judgment {
                verdict,
                notes: self.notes,
            },
            rewrote,
        ))
    }

    fn missing_reason(&self, said: Said, call: &Call, options: &ComposeOptions) -> String {
        let beside_refusal = said == Said::BesideRefusal;
        let sweep = options.prior_art_sweep.as_str();
        let owed = |check: &str| self.lines.iter().any(|line| line.check == check);
        let corrected = prior_art::correction(call.payload(), owed("prior-art"), owed("prior-art-history"));
        let lines: Vec<&Line> = self
            .lines
            .iter()
            .filter(|line| corrected.is_none() || !PRIOR_ART_CHECKS.contains(&line.check.as_str()))
            .collect();
        let n = lines.len();
        let (suffix, pronoun) = if n == 1 { ("", "it") } else { ("s", "them") };
        // Every owed line is NAMED beside the count, and a line whose rule shipped no paste text stands in its own name,
        // so no count is ever the whole answer.
        let names = lines
            .iter()
            .map(|line| line.check.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let opens = match said {
            Said::Refused => "[fleet brief-lines] REFUSED before send: ",
            Said::BesideRefusal => "Before that retry, ",
            Said::Noted => "[fleet brief-lines] NOTE, the helper started: ",
        };
        let ask = if said == Said::Noted { "in your next brief, or send it to this helper" } else { "and send once" };
        let mut parts = Vec::new();
        if let Some(fix) = &corrected {
            parts.push(format!(
                "{opens}this brief has a PRIOR-ART line, but not in the accepted form: {}. Put this line in its place, fill each <...>, {ask}:",
                fix.wrong
            ));
            parts.push(fix.line.clone());
            if n > 0 {
                parts.push(format!("The brief also lacks {n} line{suffix}: {names}. Paste {pronoun} too:"));
            }
        } else if beside_refusal {
            parts.push(format!("{opens}the brief also lacks:"));
        } else {
            parts.push(format!("{opens}this brief lacks {n} line{suffix}: {names}. Paste {pronoun}, fill each <...>, {ask}:"));
        }
        parts.extend(lines.iter().map(|line| {
            if line.paste.is_empty() { line.check.clone() } else { line.paste.clone() }
        }));
        parts.extend(corrected.iter().map(|fix| fix.how.clone()).filter(|how| !how.is_empty()));
        if !sweep.is_empty() && lines.iter().any(|line| PRIOR_ART_CHECKS.contains(&line.check.as_str())) {
            let checkout = checkout_root(
                call.payload()
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(|cwd| Path::new(cwd).to_path_buf()),
            );
            let at_hand = checkout.is_some_and(|root| root.join("tools/prior-art").is_file());
            if at_hand {
                parts.push(format!(
                    "Sweep first: `{sweep}` (fleet checkout) lists unlanded lanes and existing crates on the topic \
                     and prints the PRIOR-ART line to paste."
                ));
            } else {
                parts.push(format!("Sweep first: {PRIOR_ART_SWEEP_ELSEWHERE}."));
            }
        }
        if !options.pa.angle.is_empty() && self.lines.iter().any(|line| line.check == "angles") {
            parts.push(options.pa.angle.clone());
        }
        parts.extend(
            lines
                .iter()
                .filter(|line| !line.why.is_empty())
                .map(|line| line.why.clone()),
        );
        parts.extend(self.also.iter().cloned());
        if !self.switches.is_empty() {
            parts.push(format!("(settings {})", self.switches.join(", ")));
        }
        parts.join("\n")
    }

    fn updated_input(&self, call: &Call, summary_chars: usize) -> Result<Option<Object>> {
        let has_prefix = !self.prefix.is_empty() || !self.wrappers.is_empty();
        if !has_prefix && self.fields.is_empty() && self.command.is_none() {
            return Ok(None);
        }
        if call.event() != Event::PreToolUse {
            return Err(EvaluationError::Uncertain(
                "hosted rewrite is not on PreToolUse".into(),
            ));
        }
        let mut updated = call
            .payload()
            .get("tool_input")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                EvaluationError::Missing("hosted rewrite has no original tool_input".into())
            })?
            .clone();
        let command = self
            .command
            .as_deref()
            .or_else(|| updated.get("command").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        updated.extend(self.fields.clone());
        let quoted;
        let tail = if !self.wrappers.is_empty() {
            quoted = fleetd_infra::shell::quote(&command);
            quoted.as_str()
        } else {
            command.as_str()
        };
        // A field set on a call that has no command (a spawn's model) leaves it with none: the harness checks the input against
        // the tool's own fields.
        if has_prefix || self.command.is_some() || updated.contains_key("command") {
            updated.insert("command".into(), Value::String(format!("{}{}{tail}", self.prefix, self.wrappers)));
        }
        let has_desc = updated
            .get("description")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty());
        if has_prefix && !has_desc {
            let summary = command_summary(&command, summary_chars);
            if !summary.is_empty() {
                updated.insert("description".into(), Value::String(summary));
            }
        }
        Ok(Some(updated))
    }
}

/// The checkout `cwd` sits in: the nearest directory at or above it holding `.git`, resolved the way git's own
/// `--show-toplevel` resolves it (a `.git` directory names the checkout; a linked worktree's `.git` file names its
/// gitdir, whose `commondir` names the shared checkout). None when there is no checkout.
fn checkout_root(cwd: Option<PathBuf>) -> Option<PathBuf> {
    let start = cwd?;
    // show_toplevel_no_spawn reads a directory's checkout from its files with no git process, and answers the
    // canonicalized worktree root git itself would; a folder is its parent, so a path to a file reads its folder.
    fleetd_infra::revlist_cache::show_toplevel_no_spawn(&start)
}

fn exception_class(why: &str) -> &str {
    let head = why.trim().split(':').next().unwrap_or("").trim();
    if !head.is_empty() && head.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        head
    } else {
        "Error"
    }
}

fn unique<T: PartialEq>(items: &mut Vec<T>, value: T) {
    if !items.contains(&value) {
        items.push(value);
    }
}

fn unresolved(id: &str, fault: &str, why: &str) -> EvaluationError {
    let detail = format!("{id} ({fault}): {why}");
    match fault {
        "rule" | "fact-unresolved" => EvaluationError::Uncertain(detail),
        "unknown-rule" | "missing-export" => EvaluationError::Missing(detail),
        "threw" | "bad-verdict" | "undeclared-fact" | "undeclared-effect" | "wall" | "steps"
        | "memory" | "stack" | "engine" => EvaluationError::Failed(detail),
        _ => malformed("unknown cannot_decide fault"),
    }
}

fn malformed(what: &str) -> EvaluationError {
    EvaluationError::Failed(format!("malformed hosted result: {what}"))
}
