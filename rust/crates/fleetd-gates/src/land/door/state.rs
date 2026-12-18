//! Pure replayable land door state machine: queue ordering, kept verdicts, compose
//! verification, strict C1 publish validation, crash-after-publish reconciliation,
//! culprit ejection, and wait metrics.

use super::journal::{AgreementRef, DoorEvent, PublishIntent, PublishOutcome, SelectionOutcome};
use super::plan::{derive_reversible, derive_speculative_depth, DoorSettings, KeptVerdict};
use std::collections::BTreeMap;
use std::fmt;

const RED_RATE_WINDOW: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum TicketPriority {
    P0 = 0,
    Normal = 1,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TicketStatus {
    AwaitingAgreement,
    Ready,
    Published { compose_id: String, commit: String },
    Ejected { reason: String },
    Withdrawn { reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ticket {
    pub ticket_id: String,
    pub tip: String,
    pub priority: TicketPriority,
    pub queued_at: u64,
    pub touched_paths: Vec<String>,
    pub reversible: bool,
    pub agreement: Option<AgreementRef>,
    pub status: TicketStatus,
    pub parked_by: Option<String>,
    /// The waiter's builder's own green full-gate fab job id for this tip (the Bash door's
    /// `builder_gate <job>` ticket line, scripts/land:2715). Carried, not executed here: the
    /// Rust door cannot run `fab job get`, so the Bash door's builder_gate_check consumes it.
    /// `None` when the ticket names no builder gate.
    pub builder_gate: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ComposeStatus {
    Verifying,
    Verified,
    RetryScheduled {
        selection_id: String,
        attempt: u32,
        reason: String,
    },
    ParkedUnanswered {
        selection_id: String,
        reason: String,
    },
    FailedRed {
        failed_selection: String,
        detail: String,
    },
    Published,
    CasMoved {
        observed_base: String,
    },
    Aborted {
        reason: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Compose {
    pub compose_id: String,
    pub ticket_ids: Vec<String>,
    pub base_commit: String,
    pub composed_commit: String,
    pub composed_commit_first_parent: String,
    pub composed_tree: String,
    pub required_selections: Vec<String>,
    pub selection_digests: BTreeMap<String, (String, String)>,
    pub outcomes: BTreeMap<String, SelectionOutcome>,
    pub unanswered_attempts: BTreeMap<String, u32>,
    pub status: ComposeStatus,
    pub started_at: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LandMeasurement {
    pub ticket_id: String,
    pub compose_id: String,
    pub door_wait_s: u64,
    pub published_at: u64,
    pub parked_by: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewOwedEntry {
    pub ticket_id: String,
    pub compose_id: String,
    pub commit: String,
    pub owed_at: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DoorMetricsSummary {
    pub published_count: usize,
    pub ejected_count: usize,
    pub recent_red_rate: f64,
    pub wait_p50_s: Option<u64>,
    pub wait_p90_s: Option<u64>,
    pub within_wait_targets: bool,
    pub parked_tickets: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PublishValidationError {
    DoorHalted(String),
    UnknownCompose(String),
    NotVerified { compose_id: String },
    AgreementRequired { ticket_id: String },
    UnknownTicket { ticket_id: String },
    CommitMismatch { expected: String, actual: String },
    ParentMismatch { expected_base: String, actual_first_parent: String },
    TreeMismatch { verified_tree: String, intent_tree: String },
}

impl fmt::Display for PublishValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for PublishValidationError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PublishReconciliation {
    AlreadyPublished { events: Vec<DoorEvent> },
    CasMoved { events: Vec<DoorEvent> },
    SafeToRetry { intent: PublishIntent },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DoorState {
    pub settings: DoorSettings,
    pub tickets: BTreeMap<String, Ticket>,
    pub composes: BTreeMap<String, Compose>,
    pub kept_verdicts: Vec<KeptVerdict>,
    pub pending_publish_intent: Option<PublishIntent>,
    pub measurements: Vec<LandMeasurement>,
    pub reviews_owed: Vec<ReviewOwedEntry>,
    pub compose_outcomes: Vec<bool>,
}

impl DoorState {
    pub fn new(settings: DoorSettings) -> Self {
        Self {
            settings,
            tickets: BTreeMap::new(),
            composes: BTreeMap::new(),
            kept_verdicts: Vec::new(),
            pending_publish_intent: None,
            measurements: Vec::new(),
            reviews_owed: Vec::new(),
            compose_outcomes: Vec::new(),
        }
    }

    pub fn replay(settings: DoorSettings, events: &[DoorEvent]) -> Self {
        let mut state = Self::new(settings);
        for event in events {
            state.apply(event);
        }
        state
    }

    pub fn apply(&mut self, event: &DoorEvent) {
        match event {
            DoorEvent::TicketSubmitted {
                ticket_id,
                tip,
                priority,
                queued_at,
                touched_paths,
                touches_prior_commit_pin,
                caller_declared_irreversible,
                agreement,
                builder_gate,
            } => {
                let reversible = derive_reversible(
                    touched_paths,
                    *touches_prior_commit_pin,
                    *caller_declared_irreversible,
                    &self.settings,
                );
                let has_agreement = agreement.as_ref().is_some_and(valid_agreement);
                let status = if reversible || has_agreement {
                    TicketStatus::Ready
                } else {
                    TicketStatus::AwaitingAgreement
                };
                let priority = if priority.eq_ignore_ascii_case(&self.settings.p0_priority) {
                    TicketPriority::P0
                } else {
                    TicketPriority::Normal
                };
                self.tickets.insert(
                    ticket_id.clone(),
                    Ticket {
                        ticket_id: ticket_id.clone(),
                        tip: tip.clone(),
                        priority,
                        queued_at: *queued_at,
                        touched_paths: touched_paths.clone(),
                        reversible,
                        agreement: agreement.clone(),
                        status,
                        parked_by: None,
                        builder_gate: builder_gate.clone(),
                    },
                );
            }
            DoorEvent::AgreementRecorded {
                ticket_id,
                agreement,
                ..
            } => {
                if valid_agreement(agreement) {
                    if let Some(ticket) = self.tickets.get_mut(ticket_id) {
                        ticket.agreement = Some(agreement.clone());
                        if ticket.status == TicketStatus::AwaitingAgreement {
                            ticket.status = TicketStatus::Ready;
                        }
                    }
                }
            }
            DoorEvent::TicketWithdrawn {
                ticket_id, reason, ..
            } => {
                if let Some(ticket) = self.tickets.get_mut(ticket_id) {
                    if !matches!(ticket.status, TicketStatus::Published { .. }) {
                        ticket.status = TicketStatus::Withdrawn {
                            reason: reason.clone(),
                        };
                        ticket.parked_by = None;
                    }
                }
            }
            DoorEvent::ComposeStarted {
                compose_id,
                ticket_ids,
                base_commit,
                composed_commit,
                composed_commit_first_parent,
                composed_tree,
                required_selections,
                selection_digests,
                at,
            } => {
                self.composes.insert(
                    compose_id.clone(),
                    Compose {
                        compose_id: compose_id.clone(),
                        ticket_ids: ticket_ids.clone(),
                        base_commit: base_commit.clone(),
                        composed_commit: composed_commit.clone(),
                        composed_commit_first_parent: composed_commit_first_parent.clone(),
                        composed_tree: composed_tree.clone(),
                        required_selections: required_selections.clone(),
                        selection_digests: selection_digests.clone(),
                        outcomes: BTreeMap::new(),
                        unanswered_attempts: BTreeMap::new(),
                        status: ComposeStatus::Verifying,
                        started_at: *at,
                    },
                );
            }
            DoorEvent::SelectionFinished {
                compose_id,
                selection_id,
                outcome,
                ..
            } => {
                self.apply_selection_finished(compose_id, selection_id, outcome);
            }
            DoorEvent::PublishIntentWritten { intent } => {
                self.pending_publish_intent = Some(intent.clone());
            }
            DoorEvent::PublishAttempted {
                compose_id, result, ..
            } => {
                self.apply_publish_attempted(compose_id, result);
            }
            DoorEvent::TicketEjected {
                ticket_id, reason, ..
            } => {
                if let Some(ticket) = self.tickets.get_mut(ticket_id) {
                    ticket.status = TicketStatus::Ejected {
                        reason: reason.clone(),
                    };
                    ticket.parked_by = None;
                }
            }
            DoorEvent::LandMeasured {
                ticket_id,
                compose_id,
                door_wait_s,
                published_at,
                parked_by,
            } => {
                self.measurements.push(LandMeasurement {
                    ticket_id: ticket_id.clone(),
                    compose_id: compose_id.clone(),
                    door_wait_s: *door_wait_s,
                    published_at: *published_at,
                    parked_by: parked_by.clone(),
                });
            }
            DoorEvent::ReviewOwed {
                ticket_id,
                compose_id,
                commit,
                owed_at,
            } => {
                self.reviews_owed.push(ReviewOwedEntry {
                    ticket_id: ticket_id.clone(),
                    compose_id: compose_id.clone(),
                    commit: commit.clone(),
                    owed_at: *owed_at,
                });
            }
            DoorEvent::DoorHalted { reason, .. } => {
                self.settings.halted_reason = reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .map(str::to_owned);
            }
        }
    }

    fn apply_selection_finished(
        &mut self,
        compose_id: &str,
        selection_id: &str,
        outcome: &SelectionOutcome,
    ) {
        let mut record_kept = None;
        let mut park_tickets: Option<(Vec<String>, String)> = None;
        let mut completed_outcome: Option<bool> = None;

        if let Some(compose) = self.composes.get_mut(compose_id) {
            let was_terminal = matches!(
                compose.status,
                ComposeStatus::Verified | ComposeStatus::FailedRed { .. } | ComposeStatus::Published
            );
            compose
                .outcomes
                .insert(selection_id.to_owned(), outcome.clone());

            match outcome {
                SelectionOutcome::Green { job_id } => {
                    if let Some((input_digest, gate_env_digest)) =
                        compose.selection_digests.get(selection_id)
                    {
                        record_kept = Some(KeptVerdict {
                            selection_id: selection_id.to_owned(),
                            input_digest: input_digest.clone(),
                            gate_env_digest: gate_env_digest.clone(),
                            job_id: job_id.clone(),
                        });
                    }
                    if all_required_verified(compose) {
                        compose.status = ComposeStatus::Verified;
                        if !was_terminal {
                            completed_outcome = Some(false);
                        }
                    }
                }
                SelectionOutcome::Reused { .. } => {
                    if all_required_verified(compose) {
                        compose.status = ComposeStatus::Verified;
                        if !was_terminal {
                            completed_outcome = Some(false);
                        }
                    }
                }
                SelectionOutcome::Unanswered { reason } => {
                    let attempts = compose
                        .unanswered_attempts
                        .entry(selection_id.to_owned())
                        .or_insert(0);
                    *attempts = attempts.saturating_add(1);
                    let attempt_count = *attempts;
                    if attempt_count <= self.settings.unanswered_retries {
                        compose.status = ComposeStatus::RetryScheduled {
                            selection_id: selection_id.to_owned(),
                            attempt: attempt_count,
                            reason: reason.clone(),
                        };
                    } else {
                        compose.status = ComposeStatus::ParkedUnanswered {
                            selection_id: selection_id.to_owned(),
                            reason: reason.clone(),
                        };
                        park_tickets = Some((
                            compose.ticket_ids.clone(),
                            format!("unanswered:{selection_id}:{reason}"),
                        ));
                    }
                }
                SelectionOutcome::Red { detail, .. } => {
                    compose.status = ComposeStatus::FailedRed {
                        failed_selection: selection_id.to_owned(),
                        detail: detail.clone(),
                    };
                    if !was_terminal {
                        completed_outcome = Some(true);
                    }
                }
            }
        }

        if let Some(verdict) = record_kept {
            self.upsert_kept_verdict(verdict);
        }
        if let Some(is_red) = completed_outcome {
            self.compose_outcomes.push(is_red);
        }
        if let Some((ticket_ids, parked_by)) = park_tickets {
            for ticket_id in ticket_ids {
                if let Some(ticket) = self.tickets.get_mut(&ticket_id) {
                    if ticket.status == TicketStatus::Ready {
                        ticket.parked_by = Some(parked_by.clone());
                    }
                }
            }
        }
    }

    fn apply_publish_attempted(&mut self, compose_id: &str, result: &PublishOutcome) {
        if self
            .pending_publish_intent
            .as_ref()
            .is_some_and(|i| i.compose_id == compose_id)
        {
            self.pending_publish_intent = None;
        }
        let Some((ticket_ids, commit)) = self.composes.get_mut(compose_id).map(|compose| {
            compose.status = match result {
                PublishOutcome::Published { .. } => ComposeStatus::Published,
                PublishOutcome::CasMoved { observed_base } => ComposeStatus::CasMoved {
                    observed_base: observed_base.clone(),
                },
                PublishOutcome::Failed { reason } => ComposeStatus::Aborted {
                    reason: reason.clone(),
                },
            };
            (compose.ticket_ids.clone(), compose.composed_commit.clone())
        }) else {
            return;
        };

        match result {
            PublishOutcome::Published { .. } => {
                for ticket_id in ticket_ids {
                    if let Some(ticket) = self.tickets.get_mut(&ticket_id) {
                        ticket.status = TicketStatus::Published {
                            compose_id: compose_id.to_owned(),
                            commit: commit.clone(),
                        };
                        ticket.parked_by = None;
                    }
                }
            }
            PublishOutcome::CasMoved { .. } => {
                for ticket_id in ticket_ids {
                    if let Some(ticket) = self.tickets.get_mut(&ticket_id) {
                        if !matches!(
                            ticket.status,
                            TicketStatus::Published { .. }
                                | TicketStatus::Ejected { .. }
                                | TicketStatus::Withdrawn { .. }
                        ) {
                            ticket.status = if ticket.reversible
                                || ticket.agreement.as_ref().is_some_and(valid_agreement)
                            {
                                TicketStatus::Ready
                            } else {
                                TicketStatus::AwaitingAgreement
                            };
                        }
                    }
                }
            }
            PublishOutcome::Failed { .. } => {}
        }
    }

    fn upsert_kept_verdict(&mut self, verdict: KeptVerdict) {
        if let Some(existing) = self.kept_verdicts.iter_mut().find(|v| {
            v.selection_id == verdict.selection_id
                && v.input_digest == verdict.input_digest
                && v.gate_env_digest == verdict.gate_env_digest
        }) {
            existing.job_id = verdict.job_id;
        } else {
            self.kept_verdicts.push(verdict);
        }
    }

    /// Ready tickets ordered strictly by `(priority: P0 > Normal, queued_at, ticket_id)`.
    pub fn ready_queue(&self) -> Vec<&Ticket> {
        let mut ready: Vec<&Ticket> = self
            .tickets
            .values()
            .filter(|t| t.status == TicketStatus::Ready)
            .collect();
        ready.sort_by(|a, b| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.queued_at.cmp(&b.queued_at))
                .then_with(|| a.ticket_id.cmp(&b.ticket_id))
        });
        ready
    }

    /// Top ready ticket IDs up to the derived speculative depth.
    pub fn next_speculative_batch(&self) -> Vec<String> {
        let ready = self.ready_queue();
        let depth = derive_speculative_depth(ready.len(), self.recent_red_rate(), &self.settings);
        ready
            .into_iter()
            .take(depth)
            .map(|t| t.ticket_id.clone())
            .collect()
    }

    pub fn recent_red_rate(&self) -> f64 {
        if self.compose_outcomes.is_empty() {
            return 0.0;
        }
        let start = self.compose_outcomes.len().saturating_sub(RED_RATE_WINDOW);
        let window = &self.compose_outcomes[start..];
        let reds = window.iter().filter(|&&is_red| is_red).count();
        reds as f64 / window.len() as f64
    }

    /// Strict C1 pre-publish validation: requires open door, verified compose (every required
    /// selection Green or Reused), agreement on non-reversible tickets, exact first-parent match
    /// against `expected_base`, and exact tree match against the verified tree.
    pub fn validate_publish(
        &self,
        intent: &PublishIntent,
        composed_commit_first_parent: &str,
    ) -> Result<(), PublishValidationError> {
        if let Some(reason) = &self.settings.halted_reason {
            return Err(PublishValidationError::DoorHalted(reason.clone()));
        }
        let compose = self
            .composes
            .get(&intent.compose_id)
            .ok_or_else(|| PublishValidationError::UnknownCompose(intent.compose_id.clone()))?;
        if compose.status != ComposeStatus::Verified || !all_required_verified(compose) {
            return Err(PublishValidationError::NotVerified {
                compose_id: intent.compose_id.clone(),
            });
        }
        for ticket_id in compose.ticket_ids.iter().chain(&intent.ticket_ids) {
            let ticket = self
                .tickets
                .get(ticket_id)
                .ok_or_else(|| PublishValidationError::UnknownTicket {
                    ticket_id: ticket_id.clone(),
                })?;
            if !ticket.reversible && !ticket.agreement.as_ref().is_some_and(valid_agreement) {
                return Err(PublishValidationError::AgreementRequired {
                    ticket_id: ticket_id.clone(),
                });
            }
        }
        if intent.composed_commit != compose.composed_commit {
            return Err(PublishValidationError::CommitMismatch {
                expected: compose.composed_commit.clone(),
                actual: intent.composed_commit.clone(),
            });
        }
        if composed_commit_first_parent != intent.expected_base {
            return Err(PublishValidationError::ParentMismatch {
                expected_base: intent.expected_base.clone(),
                actual_first_parent: composed_commit_first_parent.to_owned(),
            });
        }
        if intent.composed_tree != compose.composed_tree {
            return Err(PublishValidationError::TreeMismatch {
                verified_tree: compose.composed_tree.clone(),
                intent_tree: intent.composed_tree.clone(),
            });
        }
        Ok(())
    }

    /// Reconcile an unsettled `PublishIntent` on startup/recovery against `live_main`.
    pub fn reconcile_publish_intent(
        &self,
        live_main: &str,
        commit_is_ancestor_of_live_main: bool,
        now_s: u64,
    ) -> Option<PublishReconciliation> {
        let intent = self.pending_publish_intent.as_ref()?;
        if live_main == intent.composed_commit || commit_is_ancestor_of_live_main {
            let mut events = Vec::with_capacity(1 + intent.ticket_ids.len() * 2);
            events.push(DoorEvent::PublishAttempted {
                compose_id: intent.compose_id.clone(),
                result: PublishOutcome::Published {
                    new_main: live_main.to_owned(),
                },
                at: now_s,
            });
            for ticket_id in &intent.ticket_ids {
                if let Some(ticket) = self.tickets.get(ticket_id) {
                    events.push(DoorEvent::LandMeasured {
                        ticket_id: ticket_id.clone(),
                        compose_id: intent.compose_id.clone(),
                        door_wait_s: now_s.saturating_sub(ticket.queued_at),
                        published_at: now_s,
                        parked_by: ticket.parked_by.clone(),
                    });
                    if ticket.reversible {
                        events.push(DoorEvent::ReviewOwed {
                            ticket_id: ticket_id.clone(),
                            compose_id: intent.compose_id.clone(),
                            commit: intent.composed_commit.clone(),
                            owed_at: now_s,
                        });
                    }
                }
            }
            Some(PublishReconciliation::AlreadyPublished { events })
        } else if live_main != intent.expected_base {
            Some(PublishReconciliation::CasMoved {
                events: vec![DoorEvent::PublishAttempted {
                    compose_id: intent.compose_id.clone(),
                    result: PublishOutcome::CasMoved {
                        observed_base: live_main.to_owned(),
                    },
                    at: now_s,
                }],
            })
        } else {
            Some(PublishReconciliation::SafeToRetry {
                intent: intent.clone(),
            })
        }
    }

    pub fn metrics_summary(&self) -> DoorMetricsSummary {
        let published_count = self
            .tickets
            .values()
            .filter(|t| matches!(t.status, TicketStatus::Published { .. }))
            .count();
        let ejected_count = self
            .tickets
            .values()
            .filter(|t| matches!(t.status, TicketStatus::Ejected { .. }))
            .count();
        let mut waits: Vec<u64> = self.measurements.iter().map(|m| m.door_wait_s).collect();
        waits.sort_unstable();
        let wait_p50_s = percentile(&waits, 0.50);
        let wait_p90_s = percentile(&waits, 0.90);
        let within_wait_targets = wait_p50_s.is_none_or(|v| v <= self.settings.wait_p50_target_s)
            && wait_p90_s.is_none_or(|v| v <= self.settings.wait_p90_target_s);
        let parked_tickets = self
            .tickets
            .iter()
            .filter_map(|(id, t)| t.parked_by.as_ref().map(|p| (id.clone(), p.clone())))
            .collect();
        DoorMetricsSummary {
            published_count,
            ejected_count,
            recent_red_rate: self.recent_red_rate(),
            wait_p50_s,
            wait_p90_s,
            within_wait_targets,
            parked_tickets,
        }
    }
}

fn valid_agreement(a: &AgreementRef) -> bool {
    !a.id.trim().is_empty() && !a.reviewer_family.trim().is_empty()
}

fn all_required_verified(compose: &Compose) -> bool {
    !compose.required_selections.is_empty()
        && compose.required_selections.iter().all(|sel| {
            compose
                .outcomes
                .get(sel)
                .is_some_and(SelectionOutcome::is_verified)
        })
}

fn percentile(sorted: &[u64], p: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((p * sorted.len() as f64).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    Some(sorted[rank])
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn validate_publish_refuses_omitted_irreversible_compose_ticket_without_agreement() {
        let mut state = DoorState::new(DoorSettings::default());
        let base = "a".repeat(40);
        let tip = "1".repeat(40);
        let composed = "4".repeat(40);
        let tree = "5".repeat(40);

        state.apply(&DoorEvent::TicketSubmitted {
            ticket_id: "t-irrev".to_owned(),
            tip,
            priority: "normal".to_owned(),
            queued_at: 10,
            touched_paths: vec!["checks/settings.json".to_owned()],
            touches_prior_commit_pin: false,
            caller_declared_irreversible: false,
            agreement: None,
            builder_gate: None,
        });
        state.apply(&DoorEvent::ComposeStarted {
            compose_id: "c-1".to_owned(),
            ticket_ids: vec!["t-irrev".to_owned()],
            base_commit: base.clone(),
            composed_commit: composed.clone(),
            composed_commit_first_parent: base.clone(),
            composed_tree: tree.clone(),
            required_selections: vec!["rust".to_owned()],
            selection_digests: BTreeMap::from([(
                "rust".to_owned(),
                ("dig".to_owned(), "env".to_owned()),
            )]),
            at: 20,
        });
        state.apply(&DoorEvent::SelectionFinished {
            compose_id: "c-1".to_owned(),
            selection_id: "rust".to_owned(),
            outcome: SelectionOutcome::Green {
                job_id: "job_1".to_owned(),
            },
            at: 30,
        });

        let omitted_intent = PublishIntent {
            compose_id: "c-1".to_owned(),
            ticket_ids: Vec::new(),
            expected_base: base.clone(),
            composed_commit: composed,
            composed_tree: tree,
            written_at: 40,
        };
        assert_eq!(
            state.validate_publish(&omitted_intent, &base),
            Err(PublishValidationError::AgreementRequired {
                ticket_id: "t-irrev".to_owned(),
            })
        );
    }
}
