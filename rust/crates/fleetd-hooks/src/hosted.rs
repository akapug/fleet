//! Bind a hosted batch to the server's configured selection and pinned host,
//! or decode the legacy Gen3 envelope. Neither path applies effects.

pub mod selection;

use std::time::Instant;

use fleetd_infra::json;
use serde_json::Value;

use self::selection::{AuthenticatedHook, SelectionError, ServerSelection, UnsettledSelection};
use crate::effects::is_not_moved;
use crate::{
    Call, EvaluationError, Event, Fault, HostedHost, Judgment, Line, Object, PinnedManifest,
    RuleAnswer, RuleVerdict, SnapshotId, Verdict,
};

/// Default character cap for composed brief-lines refusals (`judge.refusal_max_chars`, Gen3 `judge.py:165`).
pub const DEFAULT_REFUSAL_MAX_CHARS: usize = 1600;
/// Default sweep a brief-lines refusal names beside a missing PRIOR-ART line (`classbrief.prior_art_sweep`, gen5-only).
pub const DEFAULT_PRIOR_ART_SWEEP: &str = "tools/prior-art <keywords>";
/// The missing-line checks whose answer the prior-art sweep finds (`rules/class_brief.ts` PRIOR_ART_LINE, HISTORY_LINE).
const PRIOR_ART_CHECKS: &[&str] = &["prior-art", "prior-art-history"];
/// Default friction bypass prefix (`friction.bypass_prefix`, Gen3 `friction.py:81`).
pub const DEFAULT_BYPASS_PREFIX: &str = "bypass:";

/// Gen3 security/mutating guard rungs (`judge.py:335-339`): never opened by `judge.capacity_rungs`;
/// a raise or `CANT_TELL` becomes an unsettled note rather than a refusal.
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

/// Whether a rule that gave no answer leaves the other rules to judge the call: the run goes on, and the composer notes
/// the rule that failed. Its own `cannot_decide` and its raise always do. On a write about to run (PreToolUse of
/// [`EDIT_TOOLS`]) so does every other fault, a wall, a step or memory limit or a fact that did not read among them:
/// the call's only other answer is none, and an unanswered write runs past the rules that would refuse it. The failed
/// rule itself never refuses (setting `hooks.refuse_on_cannot_decide`). A call past its own deadline ends the run.
fn leaves_the_others(event: Event, tool: Option<&str>, fault: Fault, why: &str) -> bool {
    matches!(fault, Fault::Threw | Fault::Rule)
        || (event == Event::PreToolUse
            && tool.is_some_and(|tool| EDIT_TOOLS.contains(&tool))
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
    /// When true, apply Gen3 `judge.py:405-423` capacity/mutating `CannotDecide` exceptions, and answer a rule's
    /// `not_moved:` deferral per rule by [`Self::deferral`] (false: the legacy envelope, where it is unresolved).
    pub apply_capacity_mutating_exceptions: bool,
    /// What a rule's deferral means for the call ([`crate::deferral`]).
    pub deferral: crate::deferral::DeferralPolicy,
    /// Resolved `classbrief.prior_art_sweep`: the command a refusal missing a PRIOR-ART line names; empty names none.
    pub prior_art_sweep: String,
    /// Resolved `judge.pa_equivalents`, `judge.pa_equivalent_rules` and `classbrief.pa_angle` ([`crate::pa_hint`]).
    pub pa: crate::pa_hint::PaHints,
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
            pa: crate::pa_hint::PaHints::shipped(),
        }
    }
}

type Result<T> = std::result::Result<T, EvaluationError>;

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

    /// Resolve and run a hosted batch in the server's configured order. The
    /// caller owns routing and earlier whole-hook checks (such as Gen3's shell
    /// command length gate); a checked batch is not a whole-hook judgment.
    /// Rejects rules that emit effects (use [`Self::run_for_settlement`] when
    /// the caller settles effects through `EffectExecutor`).
    pub fn run<'call>(
        &mut self,
        context: &AuthenticatedHook<'call>,
        config: &ServerSelection<'_>,
    ) -> Result<CheckedHostedBatch<'call>> {
        let mut facts = self.host.call_facts(context.call);
        self.run_inner(context, config, false, None, &mut facts)
            .map(|(batch, _)| batch)
    }

    /// Resolve and run a hosted batch once, capturing both answers (including
    /// emitted effects) and per-rung wall timings so the caller can commit
    /// `Phase::Claim` effects and publish the verdict without re-evaluating rules.
    pub fn run_for_settlement<'call>(
        &self,
        context: &AuthenticatedHook<'call>,
        config: &ServerSelection<'_>,
    ) -> Result<(CheckedHostedBatch<'call>, Vec<(String, f64)>)> {
        let mut facts = self.host.call_facts(context.call);
        self.run_inner(context, config, true, None, &mut facts)
    }

    /// [`Self::run_for_settlement`] over the call's one fact host `facts` ([`HostedHost::call_facts`]), with `answer`
    /// seeing each rule's answer as it arrives, before the batch reads it: a deferral the host does natively is answered
    /// there (`crate::chatdelivery`, gen3 `native_past_deferral`), and the rules after it run as they would after any
    /// answer.
    pub fn run_for_settlement_answering<'call>(
        &self,
        context: &AuthenticatedHook<'call>,
        config: &ServerSelection<'_>,
        facts: &mut Box<dyn crate::host::FactHost>,
        answer: &mut dyn FnMut(&mut RuleAnswer),
    ) -> Result<(CheckedHostedBatch<'call>, Vec<(String, f64)>)> {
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

    /// Run the named settle packs for one call, explicitly and in the order given: the one dispatch a settle-phase rule
    /// has (gen3 rungs/mod.rs `run_settle_ids`; never a rung of the configured chain). Each must be pinned, of phase
    /// `settle` and read the call's event; the batch runs every pack, a refusal stopping nothing. The packs read the call's
    /// one fact host `facts`, the one its chain read, so a Stop builds one fact host, not one per run.
    pub fn run_settle(&self, call: &Call, ids: &[&str], facts: &mut Box<dyn crate::host::FactHost>) -> Result<Vec<RuleAnswer>> {
        self.check_snapshot()?;
        let tool = call.payload().get("tool_name").and_then(serde_json::Value::as_str);
        self.check_descriptors(ids, &["settle"], call.event().as_str(), tool)?;
        let mut rows = Vec::with_capacity(ids.len());
        self.host
            .run_selected(call, ids, facts, crate::host::Hold::SETTLEMENT, &mut |row, _| {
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
        mut answer: Option<&mut dyn FnMut(&mut RuleAnswer)>,
        facts: &mut Box<dyn crate::host::FactHost>,
    ) -> Result<(CheckedHostedBatch<'call>, Vec<(String, f64)>)> {
        self.check_snapshot()?;
        let expected_ids = config.resolve(context).map_err(EvaluationError::Selection)?;
        let call = context.call;
        // The loaded descriptor can disprove availability; it cannot choose or reorder rules.
        // Gen3 dispatches settle rules separately.
        self.check_descriptors(&expected_ids, &["preflight", "judge"], call.event().as_str(), context.tool)?;

        let mut rows = Vec::with_capacity(expected_ids.len());
        let mut timings = Vec::with_capacity(expected_ids.len());
        let mut failure = None;
        let hold = if allow_effects { crate::host::Hold::SETTLEMENT } else { crate::host::Hold::STRICT };
        let report = self
            .host
            // The sink ends the run on a refusal, a host failure (but for a write: leaves_the_others), and (settling no
            // effects) on any CannotDecide or effect.
            .run_selected(call, &expected_ids, facts, hold, &mut |mut row, wall| {
                // A rung's time is its rule's wall where it ran, and what the host's own answer to it took here.
                let answered = Instant::now();
                if let Some(answer) = answer.as_mut() {
                    answer(&mut row);
                }
                let elapsed = (wall + answered.elapsed()).as_secs_f64() * 1000.0;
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
                if failure.is_some() {
                    return false;
                }
                timings.push((row.id.clone(), elapsed));
                let stop = matches!(row.verdict, RuleVerdict::Refuse { .. });
                rows.push(row);
                !stop
            })
            .map_err(|err| EvaluationError::Failed(format!("hosted run: {err}")))?;
        if let Some(error) = failure {
            return Err(error);
        }

        self.check_snapshot()?;
        let terminal = rows.last().filter(|row| matches!(row.verdict, RuleVerdict::Refuse { .. }));
        if report.ran != rows.len() || report.stopped.as_deref() != terminal.map(|row| row.id.as_str()) {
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

/// Supplied by the trusted caller from the request and pinned snapshot, never
/// derived from the reply. The caller must bind these bytes to this exact call;
/// the Gen3 envelope carries a revision but no call identity.
pub struct ExpectedBatch<'a> {
    pub revision: u64,
    pub rule_ids: &'a [&'a str],
    pub coverage: Coverage,
    /// Resolved `hub_cost.summary_chars`; zero disables a generated summary.
    pub summary_chars: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    HostedBatchOnly,
    /// The caller has proved all required policy work for this call is covered,
    /// including checks outside the hosted batch, with no outstanding rewrites
    /// or effects. Matching IDs alone is not that proof. The current Gen5
    /// scaffold has no production caller.
    WholeHook,
}

/// Decode an already-associated Gen3 response. The C ABI envelope carries no
/// call or loaded-snapshot identity, and this function cannot establish either.
/// Do not use it to settle a Gen5 `HostedHost`; use [`BoundHostedHost`] for that
/// host's typed answers. This legacy interface remains for existing fixtures
/// and transports with their own trusted association.
pub fn decode_judgment(
    call: &Call,
    expected: ExpectedBatch<'_>,
    bytes: Option<&[u8]>,
) -> Result<Judgment> {
    let bytes = bytes
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| EvaluationError::Missing("no hosted response".into()))?;
    let reply = json::decode_strict(bytes).map_err(|err| match err {
        json::StrictDecodeError::DuplicateMember => malformed("duplicate object member"),
        json::StrictDecodeError::Json(err) => {
            EvaluationError::Failed(format!("hosted response: {err}"))
        }
    })?;
    if let Some(error) = reply.get("error") {
        shape(&reply, &["error"], &[], "host error")?;
        return Err(EvaluationError::Failed(text(error, "error")?.into()));
    }
    let reply = shape(
        &reply,
        &["answers", "effects", "facts", "revision"],
        &[],
        "host result",
    )?;
    let revision = reply["revision"]
        .as_u64()
        .ok_or_else(|| malformed("revision"))?;
    if revision != expected.revision {
        return Err(EvaluationError::Uncertain(format!(
            "host revision {revision} does not match {}",
            expected.revision
        )));
    }
    let answers = array(&reply["answers"], "answers")?;
    if answers.is_empty() {
        return Err(EvaluationError::Missing(
            "host returned no rule answers".into(),
        ));
    }
    let mut parsed_answers = Vec::with_capacity(answers.len());
    let mut saw_refusal = false;
    let mut row_effects = false;
    for (at, answer) in answers.iter().enumerate() {
        let row = shape(answer, &["id", "verdict", "effects"], &[], "answer")?;
        let id = text(&row["id"], "answer.id")?;
        if expected.rule_ids.get(at).copied() != Some(id) {
            return Err(EvaluationError::Uncertain(format!(
                "unexpected hosted rule {id:?} at position {at}"
            )));
        }
        row_effects |= !array(&row["effects"], "answer.effects")?.is_empty();
        let verdict = parse_verdict(&row["verdict"])?;
        if matches!(verdict, RuleVerdict::Refuse { .. }) {
            saw_refusal = true;
            if at + 1 != answers.len() {
                return Err(malformed("answers after terminal refusal"));
            }
        }
        parsed_answers.push(RuleAnswer {
            id: id.to_owned(),
            verdict,
            effects: Vec::new(),
        });
    }
    let effects = &reply["effects"];
    if effects.is_null() {
        return Err(EvaluationError::Uncertain(
            "host deferred the effect batch".into(),
        ));
    }
    if !array(effects, "effects")?.is_empty() || row_effects {
        return Err(EvaluationError::Uncertain(
            "hosted effects require settlement".into(),
        ));
    }
    for entry in array(&reply["facts"], "facts")? {
        let fact = shape(entry, &["name", "args"], &["value", "error"], "fact")?;
        let name = text(&fact["name"], "fact.name")?;
        match (fact.get("value"), fact.get("error")) {
            (Some(_), None) => {}
            (None, Some(error)) => {
                let why = text(error, "fact.error")?;
                return Err(EvaluationError::Uncertain(format!("fact {name}: {why}")));
            }
            _ => return Err(malformed("fact must have exactly one of value or error")),
        }
    }
    // The C ABI can stop at an explicit refusal. Every other response must
    // exhaust the plan, regardless of what its last returned rung said.
    if !saw_refusal && parsed_answers.len() != expected.rule_ids.len() {
        return Err(EvaluationError::Missing(format!(
            "missing hosted answer for {}",
            expected.rule_ids[parsed_answers.len()]
        )));
    }
    compose_answers(
        call,
        &parsed_answers,
        &ComposeOptions {
            summary_chars: expected.summary_chars,
            refusal_max_chars: DEFAULT_REFUSAL_MAX_CHARS,
            capacity_rungs: Vec::new(),
            bypass_prefix: DEFAULT_BYPASS_PREFIX.into(),
            whole_hook_coverage: expected.coverage == Coverage::WholeHook,
            apply_capacity_mutating_exceptions: false,
            deferral: crate::deferral::DeferralPolicy::default(),
            // The legacy envelope is gen3's own answer, composed as gen3 composed it.
            prior_art_sweep: String::new(),
            pa: crate::pa_hint::PaHints::default(),
        },
    )
    .map(|(judgment, _)| judgment)
}

/// Cap a composed refusal to `max_chars` characters, cutting at a line end where one fits
/// (Gen3 `judge.py:152-162`). Zero disables the cap.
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

/// Build the caller-visible `description` summary for a prefixed shell command
/// (Gen3 `judge.py:460-473` `_summary`). Zero disables summary generation.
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

/// The single whole-hook answer composer shared by `ProductionRuleHost` and `decode_judgment`
/// (Gen3 `judge.py:138-165, 316-330, 346-473`), and the rung the composer's own rewrite of the call counts under, if it
/// made one ([`crate::pa_hint::GREP_REWRITE_RUNG`]: a heavy `git grep` run as the configured assistant grep), for the friction ledger.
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
    notes: Vec<String>,
    lines: Vec<Line>,
    also: Vec<String>,
    switches: Vec<String>,
    prefix: String,
    /// Wrapper prefixes (`prefix_takes_arg`, gen3 `1c6dd7a9c52e`/`8b58848f1882`): composed after same-shell prefixes.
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
                self.missing = true;
                for line in lines {
                    unique(&mut self.lines, line.clone());
                }
                for item in also {
                    unique(&mut self.also, item.clone());
                }
                for item in switches {
                    unique(&mut self.switches, item.clone());
                }
            }
            RuleVerdict::Note { text } => {
                if !text.is_empty() {
                    self.notes.push(text.clone());
                }
            }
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
                        self.notes.push(unsettled_note(&format!("{}: {why}", fault.name())));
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
        self.notes.extend(self.deferred.iter().filter(|d| !d.refuses).map(crate::deferral::note));
        let mut rewrote = None;
        let verdict = if let Some(ref reason) = self.refusal {
            // A hub-heavy call's refusal names the configured pa call that does its job off the hub (crate::pa_hint).
            let pa = self
                .refused_by
                .as_deref()
                .filter(|_| self.event == Some(Event::PreToolUse))
                .and_then(|rule| options.pa.for_refusal(rule, call.payload()));
            let reason = match pa {
                Some(line) => format!("{reason}\n{line}"),
                None => reason.clone(),
            };
            let reason = if self.missing {
                let full = format!(
                    "{reason}\n{}",
                    self.missing_reason(Some("Before that retry, the brief also lacks:"), options)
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
            let reason = cap_refusal(&self.missing_reason(None, options), options.refusal_max_chars);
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
                self.notes.push(crate::pa_hint::GREP_REWRITE_NOTE.to_owned());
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

    // Port of Gen3 judge.py:compose — paste lines first so a cap cuts explanations, never a line. One gen5 addition
    // (owner 12-08 2:18pm PT, Wasted Work Syndrome): a missing PRIOR-ART line is followed, before any explanation, by the
    // one command that finds its answer, so the cap never cuts it. It lives here, not in rules/class_brief.ts, because
    // that rule's text is held to gen3's recorded answers case by case (tests/gen3_rule_parity.rs). A missing ANGLES line is
    // followed the same way by an ANGLES line whose third angle is a pa call (`classbrief.pa_angle`, 12-12).
    fn missing_reason(&self, head: Option<&str>, options: &ComposeOptions) -> String {
        let sweep = options.prior_art_sweep.as_str();
        let n = self.lines.len();
        let (suffix, pronoun) = if n == 1 { ("", "it") } else { ("s", "them") };
        let mut parts = vec![head.map(str::to_owned).unwrap_or_else(|| {
            format!("[fleet brief-lines] REFUSED before send: this brief lacks {n} line{suffix}. Paste {pronoun}, fill each <...>, and send once:")
        })];
        parts.extend(self.lines.iter().map(|line| line.paste.clone()));
        if !sweep.is_empty() && self.lines.iter().any(|line| PRIOR_ART_CHECKS.contains(&line.check.as_str())) {
            parts.push(format!(
                "Sweep first: `{sweep}` (fleet checkout) lists unlanded lanes and existing crates on the topic \
                 and prints the PRIOR-ART line to paste."
            ));
        }
        if !options.pa.angle.is_empty() && self.lines.iter().any(|line| line.check == "angles") {
            parts.push(options.pa.angle.clone());
        }
        parts.extend(
            self.lines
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
            quoted = shell_quote(&command);
            quoted.as_str()
        } else {
            command.as_str()
        };
        updated.insert("command".into(), Value::String(format!("{}{}{tail}", self.prefix, self.wrappers)));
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

fn parse_verdict(value: &Value) -> Result<RuleVerdict> {
    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("verdict.kind"))?;
    let (required, optional): (&[&str], &[&str]) = match kind {
        "abstain" => (&["kind"], &[]),
        "refuse" => (&["kind", "reason"], &["name"]),
        "missing" => (&["kind", "lines", "also", "switches"], &["name"]),
        "note" | "prefix" => (&["kind", "text"], &[]),
        "rewrite" => (
            &["kind", "fields", "prefix", "prefix_takes_arg"],
            &["command", "note"],
        ),
        "cannot_decide" => (&["kind", "why", "fault"], &[]),
        _ => return Err(malformed("unknown verdict kind")),
    };
    let row = shape(value, required, optional, "verdict")?;
    let name = optional_text(row, "name")?.map(str::to_owned);
    match kind {
        "abstain" => Ok(RuleVerdict::Abstain),
        "refuse" => Ok(RuleVerdict::Refuse {
            reason: text(&row["reason"], "reason")?.to_owned(),
            name,
        }),
        "missing" => {
            let mut lines = Vec::new();
            for item in array(&row["lines"], "lines")? {
                let item = shape(item, &["check", "paste", "why"], &[], "missing line")?;
                lines.push(Line {
                    check: text(&item["check"], "line.check")?.to_owned(),
                    paste: text(&item["paste"], "line.paste")?.to_owned(),
                    why: text(&item["why"], "line.why")?.to_owned(),
                });
            }
            Ok(RuleVerdict::Missing {
                lines,
                also: text_list(&row["also"], "also")?,
                switches: text_list(&row["switches"], "switches")?,
                name,
            })
        }
        "note" => Ok(RuleVerdict::Note {
            text: text(&row["text"], "note.text")?.to_owned(),
        }),
        "prefix" => Ok(RuleVerdict::Prefix {
            text: text(&row["text"], "prefix.text")?.to_owned(),
        }),
        "rewrite" => {
            let fields = row["fields"]
                .as_object()
                .ok_or_else(|| malformed("rewrite.fields"))?
                .clone();
            let command = optional_text(row, "command")?.map(str::to_owned);
            let prefix = text(&row["prefix"], "rewrite.prefix")?.to_owned();
            let prefix_takes_arg = row["prefix_takes_arg"]
                .as_bool()
                .ok_or_else(|| malformed("rewrite.prefix_takes_arg"))?;
            let note = optional_text(row, "note")?.map(str::to_owned);
            Ok(RuleVerdict::Rewrite {
                fields,
                command,
                prefix,
                note,
                prefix_takes_arg,
            })
        }
        "cannot_decide" => {
            let why = text(&row["why"], "cannot_decide.why")?.to_owned();
            let fault = parse_fault(text(&row["fault"], "cannot_decide.fault")?)?;
            Ok(RuleVerdict::CannotDecide { why, fault })
        }
        _ => unreachable!("verdict kind checked above"),
    }
}

fn parse_fault(name: &str) -> Result<Fault> {
    match name {
        "rule" => Ok(Fault::Rule),
        "threw" => Ok(Fault::Threw),
        "bad-verdict" => Ok(Fault::BadVerdict),
        "missing-export" => Ok(Fault::MissingExport),
        "undeclared-fact" => Ok(Fault::UndeclaredFact),
        "fact-unresolved" => Ok(Fault::FactUnresolved),
        "undeclared-effect" => Ok(Fault::UndeclaredEffect),
        "wall" => Ok(Fault::Wall),
        "steps" => Ok(Fault::Steps),
        "memory" => Ok(Fault::Memory),
        "stack" => Ok(Fault::Stack),
        "engine" => Ok(Fault::Engine),
        "unknown-rule" => Ok(Fault::UnknownRule),
        _ => Err(malformed("unknown cannot_decide fault")),
    }
}

fn exception_class(why: &str) -> &str {
    let head = why.trim().split(':').next().unwrap_or("").trim();
    if !head.is_empty() && head.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        head
    } else {
        "Error"
    }
}

fn shell_quote(command: &str) -> String {
    if !command.is_empty()
        && command
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "@%_+=:,./-".contains(ch))
    {
        command.to_owned()
    } else {
        format!("'{}'", command.replace('\'', "'\"'\"'"))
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

fn shape<'a>(
    value: &'a Value,
    required: &[&str],
    optional: &[&str],
    label: &str,
) -> Result<&'a Object> {
    let object = value.as_object().ok_or_else(|| malformed(label))?;
    if required.iter().any(|key| !object.contains_key(*key))
        || object
            .keys()
            .any(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
    {
        return Err(malformed(label));
    }
    Ok(object)
}

fn array<'a>(value: &'a Value, label: &str) -> Result<&'a [Value]> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| malformed(label))
}

fn text<'a>(value: &'a Value, label: &str) -> Result<&'a str> {
    value.as_str().ok_or_else(|| malformed(label))
}

fn text_list(value: &Value, label: &str) -> Result<Vec<String>> {
    array(value, label)?.iter().map(|item| text(item, label).map(str::to_owned)).collect()
}

fn optional_text<'a>(obj: &'a Object, field: &str) -> Result<Option<&'a str>> {
    obj.get(field).map(|value| text(value, field)).transpose()
}
