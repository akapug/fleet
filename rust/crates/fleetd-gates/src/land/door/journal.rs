//! Pure JSONL event schema and codec for the land door journal (zero filesystem I/O).

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgreementRef {
    pub id: String,
    pub reviewer_family: String,
    pub digest: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SelectionOutcome {
    Green { job_id: String },
    Red { job_id: String, detail: String },
    Unanswered { reason: String },
    Reused { original_job_id: String },
}

impl SelectionOutcome {
    pub fn is_verified(&self) -> bool {
        matches!(self, Self::Green { .. } | Self::Reused { .. })
    }

    pub fn is_red(&self) -> bool {
        matches!(self, Self::Red { .. })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishIntent {
    pub compose_id: String,
    pub ticket_ids: Vec<String>,
    pub expected_base: String,
    pub composed_commit: String,
    pub composed_tree: String,
    pub written_at: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PublishOutcome {
    Published { new_main: String },
    CasMoved { observed_base: String },
    Failed { reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DoorEvent {
    TicketSubmitted {
        ticket_id: String,
        tip: String,
        priority: String,
        queued_at: u64,
        touched_paths: Vec<String>,
        touches_prior_commit_pin: bool,
        caller_declared_irreversible: bool,
        agreement: Option<AgreementRef>,
        /// The waiter's builder's own green full-gate fab job id for this tip (mirrors the Bash
        /// door's `builder_gate <job>` ticket line, scripts/land:2715, fed by LAND_BUILDER_GATE_JOB).
        /// `None` when the ticket names no builder gate.
        builder_gate: Option<String>,
    },
    AgreementRecorded {
        ticket_id: String,
        agreement: AgreementRef,
        at: u64,
    },
    TicketWithdrawn {
        ticket_id: String,
        reason: String,
        at: u64,
    },
    ComposeStarted {
        compose_id: String,
        ticket_ids: Vec<String>,
        base_commit: String,
        composed_commit: String,
        composed_commit_first_parent: String,
        composed_tree: String,
        required_selections: Vec<String>,
        selection_digests: BTreeMap<String, (String, String)>,
        at: u64,
    },
    SelectionFinished {
        compose_id: String,
        selection_id: String,
        outcome: SelectionOutcome,
        at: u64,
    },
    PublishIntentWritten {
        intent: PublishIntent,
    },
    PublishAttempted {
        compose_id: String,
        result: PublishOutcome,
        at: u64,
    },
    TicketEjected {
        ticket_id: String,
        compose_id: String,
        selection_id: String,
        reason: String,
        at: u64,
    },
    LandMeasured {
        ticket_id: String,
        compose_id: String,
        door_wait_s: u64,
        published_at: u64,
        parked_by: Option<String>,
    },
    ReviewOwed {
        ticket_id: String,
        compose_id: String,
        commit: String,
        owed_at: u64,
    },
    DoorHalted {
        reason: Option<String>,
        at: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedJournal {
    pub events: Vec<DoorEvent>,
    pub truncated_trailing_line: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JournalError {
    InvalidJson { line_number: usize, detail: String },
    MissingField { line_number: usize, field: &'static str },
    InvalidField { line_number: usize, field: &'static str, detail: String },
    UnknownKind { line_number: usize, kind: String },
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson { line_number, detail } => {
                write!(f, "journal line {line_number}: invalid json: {detail}")
            }
            Self::MissingField { line_number, field } => {
                write!(f, "journal line {line_number}: missing field {field}")
            }
            Self::InvalidField {
                line_number,
                field,
                detail,
            } => write!(f, "journal line {line_number}: invalid field {field}: {detail}"),
            Self::UnknownKind { line_number, kind } => {
                write!(f, "journal line {line_number}: unknown event kind {kind}")
            }
        }
    }
}

impl std::error::Error for JournalError {}

pub fn encode_event(event: &DoorEvent) -> String {
    serde_json::to_string(&event_to_value(event)).expect("json value serializes")
}

pub fn encode_events(events: &[DoorEvent]) -> String {
    let mut out = String::new();
    for event in events {
        out.push_str(&encode_event(event));
        out.push('\n');
    }
    out
}

pub fn decode_event(line: &str) -> Result<DoorEvent, JournalError> {
    decode_event_at(line, 1)
}

/// Parse a JSONL journal string. A torn incomplete trailing line at EOF is safely skipped
/// and returned in `truncated_trailing_line`; mid-journal corruption fails closed.
pub fn parse_jsonl(input: &str) -> Result<ParsedJournal, JournalError> {
    let non_empty: Vec<(usize, &str)> = input
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            let trimmed = line.trim();
            (!trimmed.is_empty()).then_some((idx + 1, trimmed))
        })
        .collect();

    let mut events = Vec::with_capacity(non_empty.len());
    let mut truncated_trailing_line = None;
    let last_idx = non_empty.len().saturating_sub(1);

    for (pos, &(line_number, line)) in non_empty.iter().enumerate() {
        match decode_event_at(line, line_number) {
            Ok(ev) => events.push(ev),
            Err(JournalError::InvalidJson { .. }) if pos == last_idx => {
                truncated_trailing_line = Some(line.to_owned());
            }
            Err(err) => return Err(err),
        }
    }

    Ok(ParsedJournal {
        events,
        truncated_trailing_line,
    })
}

fn agreement_to_value(a: &AgreementRef) -> Value {
    json!({
        "id": a.id,
        "reviewer_family": a.reviewer_family,
        "digest": a.digest,
    })
}

fn outcome_to_value(o: &SelectionOutcome) -> Value {
    match o {
        SelectionOutcome::Green { job_id } => json!({"status": "green", "job_id": job_id}),
        SelectionOutcome::Red { job_id, detail } => {
            json!({"status": "red", "job_id": job_id, "detail": detail})
        }
        SelectionOutcome::Unanswered { reason } => {
            json!({"status": "unanswered", "reason": reason})
        }
        SelectionOutcome::Reused { original_job_id } => {
            json!({"status": "reused", "original_job_id": original_job_id})
        }
    }
}

fn publish_outcome_to_value(o: &PublishOutcome) -> Value {
    match o {
        PublishOutcome::Published { new_main } => {
            json!({"status": "published", "new_main": new_main})
        }
        PublishOutcome::CasMoved { observed_base } => {
            json!({"status": "cas_moved", "observed_base": observed_base})
        }
        PublishOutcome::Failed { reason } => json!({"status": "failed", "reason": reason}),
    }
}

fn event_to_value(event: &DoorEvent) -> Value {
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
        } => json!({
            "kind": "ticket_submitted",
            "ticket_id": ticket_id,
            "tip": tip,
            "priority": priority,
            "queued_at": queued_at,
            "touched_paths": touched_paths,
            "touches_prior_commit_pin": touches_prior_commit_pin,
            "caller_declared_irreversible": caller_declared_irreversible,
            "agreement": agreement.as_ref().map(agreement_to_value),
            "builder_gate": builder_gate,
        }),
        DoorEvent::AgreementRecorded {
            ticket_id,
            agreement,
            at,
        } => json!({
            "kind": "agreement_recorded",
            "ticket_id": ticket_id,
            "agreement": agreement_to_value(agreement),
            "at": at,
        }),
        DoorEvent::TicketWithdrawn {
            ticket_id,
            reason,
            at,
        } => json!({
            "kind": "ticket_withdrawn",
            "ticket_id": ticket_id,
            "reason": reason,
            "at": at,
        }),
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
            let mut digests = Map::new();
            for (sel, (input_d, env_d)) in selection_digests {
                digests.insert(
                    sel.clone(),
                    json!({"input_digest": input_d, "gate_env_digest": env_d}),
                );
            }
            json!({
                "kind": "compose_started",
                "compose_id": compose_id,
                "ticket_ids": ticket_ids,
                "base_commit": base_commit,
                "composed_commit": composed_commit,
                "composed_commit_first_parent": composed_commit_first_parent,
                "composed_tree": composed_tree,
                "required_selections": required_selections,
                "selection_digests": Value::Object(digests),
                "at": at,
            })
        }
        DoorEvent::SelectionFinished {
            compose_id,
            selection_id,
            outcome,
            at,
        } => json!({
            "kind": "selection_finished",
            "compose_id": compose_id,
            "selection_id": selection_id,
            "outcome": outcome_to_value(outcome),
            "at": at,
        }),
        DoorEvent::PublishIntentWritten { intent } => json!({
            "kind": "publish_intent_written",
            "compose_id": intent.compose_id,
            "ticket_ids": intent.ticket_ids,
            "expected_base": intent.expected_base,
            "composed_commit": intent.composed_commit,
            "composed_tree": intent.composed_tree,
            "written_at": intent.written_at,
        }),
        DoorEvent::PublishAttempted {
            compose_id,
            result,
            at,
        } => json!({
            "kind": "publish_attempted",
            "compose_id": compose_id,
            "result": publish_outcome_to_value(result),
            "at": at,
        }),
        DoorEvent::TicketEjected {
            ticket_id,
            compose_id,
            selection_id,
            reason,
            at,
        } => json!({
            "kind": "ticket_ejected",
            "ticket_id": ticket_id,
            "compose_id": compose_id,
            "selection_id": selection_id,
            "reason": reason,
            "at": at,
        }),
        DoorEvent::LandMeasured {
            ticket_id,
            compose_id,
            door_wait_s,
            published_at,
            parked_by,
        } => json!({
            "kind": "land_measured",
            "ticket_id": ticket_id,
            "compose_id": compose_id,
            "door_wait_s": door_wait_s,
            "published_at": published_at,
            "parked_by": parked_by,
        }),
        DoorEvent::ReviewOwed {
            ticket_id,
            compose_id,
            commit,
            owed_at,
        } => json!({
            "kind": "review_owed",
            "ticket_id": ticket_id,
            "compose_id": compose_id,
            "commit": commit,
            "owed_at": owed_at,
        }),
        DoorEvent::DoorHalted { reason, at } => json!({
            "kind": "door_halted",
            "reason": reason,
            "at": at,
        }),
    }
}

fn decode_event_at(line: &str, ln: usize) -> Result<DoorEvent, JournalError> {
    let val: Value = serde_json::from_str(line).map_err(|e| JournalError::InvalidJson {
        line_number: ln,
        detail: e.to_string(),
    })?;
    let obj = val.as_object().ok_or_else(|| JournalError::InvalidField {
        line_number: ln,
        field: "root",
        detail: "expected JSON object".to_owned(),
    })?;
    let kind = req_str(obj, "kind", ln)?;
    match kind.as_str() {
        "ticket_submitted" => Ok(DoorEvent::TicketSubmitted {
            ticket_id: req_str(obj, "ticket_id", ln)?,
            tip: req_str(obj, "tip", ln)?,
            priority: req_str(obj, "priority", ln)?,
            queued_at: req_u64(obj, "queued_at", ln)?,
            touched_paths: req_str_vec(obj, "touched_paths", ln)?,
            touches_prior_commit_pin: req_bool(obj, "touches_prior_commit_pin", ln)?,
            caller_declared_irreversible: req_bool(obj, "caller_declared_irreversible", ln)?,
            agreement: opt_agreement(obj, "agreement", ln)?,
            builder_gate: opt_str(obj, "builder_gate", ln)?,
        }),
        "agreement_recorded" => Ok(DoorEvent::AgreementRecorded {
            ticket_id: req_str(obj, "ticket_id", ln)?,
            agreement: req_agreement(obj, "agreement", ln)?,
            at: req_u64(obj, "at", ln)?,
        }),
        "ticket_withdrawn" => Ok(DoorEvent::TicketWithdrawn {
            ticket_id: req_str(obj, "ticket_id", ln)?,
            reason: req_str(obj, "reason", ln)?,
            at: req_u64(obj, "at", ln)?,
        }),
        "compose_started" => Ok(DoorEvent::ComposeStarted {
            compose_id: req_str(obj, "compose_id", ln)?,
            ticket_ids: req_str_vec(obj, "ticket_ids", ln)?,
            base_commit: req_str(obj, "base_commit", ln)?,
            composed_commit: req_str(obj, "composed_commit", ln)?,
            composed_commit_first_parent: req_str(obj, "composed_commit_first_parent", ln)?,
            composed_tree: req_str(obj, "composed_tree", ln)?,
            required_selections: req_str_vec(obj, "required_selections", ln)?,
            selection_digests: req_digests(obj, "selection_digests", ln)?,
            at: req_u64(obj, "at", ln)?,
        }),
        "selection_finished" => Ok(DoorEvent::SelectionFinished {
            compose_id: req_str(obj, "compose_id", ln)?,
            selection_id: req_str(obj, "selection_id", ln)?,
            outcome: req_outcome(obj, "outcome", ln)?,
            at: req_u64(obj, "at", ln)?,
        }),
        "publish_intent_written" => Ok(DoorEvent::PublishIntentWritten {
            intent: PublishIntent {
                compose_id: req_str(obj, "compose_id", ln)?,
                ticket_ids: req_str_vec(obj, "ticket_ids", ln)?,
                expected_base: req_str(obj, "expected_base", ln)?,
                composed_commit: req_str(obj, "composed_commit", ln)?,
                composed_tree: req_str(obj, "composed_tree", ln)?,
                written_at: req_u64(obj, "written_at", ln)?,
            },
        }),
        "publish_attempted" => Ok(DoorEvent::PublishAttempted {
            compose_id: req_str(obj, "compose_id", ln)?,
            result: req_publish_outcome(obj, "result", ln)?,
            at: req_u64(obj, "at", ln)?,
        }),
        "ticket_ejected" => Ok(DoorEvent::TicketEjected {
            ticket_id: req_str(obj, "ticket_id", ln)?,
            compose_id: req_str(obj, "compose_id", ln)?,
            selection_id: req_str(obj, "selection_id", ln)?,
            reason: req_str(obj, "reason", ln)?,
            at: req_u64(obj, "at", ln)?,
        }),
        "land_measured" => Ok(DoorEvent::LandMeasured {
            ticket_id: req_str(obj, "ticket_id", ln)?,
            compose_id: req_str(obj, "compose_id", ln)?,
            door_wait_s: req_u64(obj, "door_wait_s", ln)?,
            published_at: req_u64(obj, "published_at", ln)?,
            parked_by: opt_str(obj, "parked_by", ln)?,
        }),
        "review_owed" => Ok(DoorEvent::ReviewOwed {
            ticket_id: req_str(obj, "ticket_id", ln)?,
            compose_id: req_str(obj, "compose_id", ln)?,
            commit: req_str(obj, "commit", ln)?,
            owed_at: req_u64(obj, "owed_at", ln)?,
        }),
        "door_halted" => Ok(DoorEvent::DoorHalted {
            reason: opt_str(obj, "reason", ln)?,
            at: req_u64(obj, "at", ln)?,
        }),
        other => Err(JournalError::UnknownKind {
            line_number: ln,
            kind: other.to_owned(),
        }),
    }
}

fn req_field<'a>(
    obj: &'a Map<String, Value>,
    field: &'static str,
    ln: usize,
) -> Result<&'a Value, JournalError> {
    obj.get(field).ok_or(JournalError::MissingField {
        line_number: ln,
        field,
    })
}

fn req_str(obj: &Map<String, Value>, field: &'static str, ln: usize) -> Result<String, JournalError> {
    req_field(obj, field, ln)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected string".to_owned(),
        })
}

fn opt_str(
    obj: &Map<String, Value>,
    field: &'static str,
    ln: usize,
) -> Result<Option<String>, JournalError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected string or null".to_owned(),
        }),
    }
}

fn req_u64(obj: &Map<String, Value>, field: &'static str, ln: usize) -> Result<u64, JournalError> {
    req_field(obj, field, ln)?
        .as_u64()
        .ok_or_else(|| JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected unsigned integer".to_owned(),
        })
}

fn req_bool(obj: &Map<String, Value>, field: &'static str, ln: usize) -> Result<bool, JournalError> {
    req_field(obj, field, ln)?
        .as_bool()
        .ok_or_else(|| JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected boolean".to_owned(),
        })
}

fn req_str_vec(
    obj: &Map<String, Value>,
    field: &'static str,
    ln: usize,
) -> Result<Vec<String>, JournalError> {
    let arr = req_field(obj, field, ln)?
        .as_array()
        .ok_or_else(|| JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected array of strings".to_owned(),
        })?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| JournalError::InvalidField {
                    line_number: ln,
                    field,
                    detail: "expected string element".to_owned(),
                })
        })
        .collect()
}

fn parse_agreement_obj(val: &Value, field: &'static str, ln: usize) -> Result<AgreementRef, JournalError> {
    let obj = val.as_object().ok_or_else(|| JournalError::InvalidField {
        line_number: ln,
        field,
        detail: "expected object".to_owned(),
    })?;
    Ok(AgreementRef {
        id: req_str(obj, "id", ln)?,
        reviewer_family: req_str(obj, "reviewer_family", ln)?,
        digest: req_str(obj, "digest", ln)?,
    })
}

fn req_agreement(
    obj: &Map<String, Value>,
    field: &'static str,
    ln: usize,
) -> Result<AgreementRef, JournalError> {
    parse_agreement_obj(req_field(obj, field, ln)?, field, ln)
}

fn opt_agreement(
    obj: &Map<String, Value>,
    field: &'static str,
    ln: usize,
) -> Result<Option<AgreementRef>, JournalError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_agreement_obj(v, field, ln).map(Some),
    }
}

fn req_digests(
    obj: &Map<String, Value>,
    field: &'static str,
    ln: usize,
) -> Result<BTreeMap<String, (String, String)>, JournalError> {
    let map = req_field(obj, field, ln)?
        .as_object()
        .ok_or_else(|| JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected object".to_owned(),
        })?;
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let entry = v.as_object().ok_or_else(|| JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected digest pair object".to_owned(),
        })?;
        let input_d = req_str(entry, "input_digest", ln)?;
        let env_d = req_str(entry, "gate_env_digest", ln)?;
        out.insert(k.clone(), (input_d, env_d));
    }
    Ok(out)
}

fn req_outcome(
    obj: &Map<String, Value>,
    field: &'static str,
    ln: usize,
) -> Result<SelectionOutcome, JournalError> {
    let inner = req_field(obj, field, ln)?
        .as_object()
        .ok_or_else(|| JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected outcome object".to_owned(),
        })?;
    let status = req_str(inner, "status", ln)?;
    match status.as_str() {
        "green" => Ok(SelectionOutcome::Green {
            job_id: req_str(inner, "job_id", ln)?,
        }),
        "red" => Ok(SelectionOutcome::Red {
            job_id: req_str(inner, "job_id", ln)?,
            detail: req_str(inner, "detail", ln)?,
        }),
        "unanswered" => Ok(SelectionOutcome::Unanswered {
            reason: req_str(inner, "reason", ln)?,
        }),
        "reused" => Ok(SelectionOutcome::Reused {
            original_job_id: req_str(inner, "original_job_id", ln)?,
        }),
        other => Err(JournalError::InvalidField {
            line_number: ln,
            field,
            detail: format!("unknown selection outcome {other}"),
        }),
    }
}

fn req_publish_outcome(
    obj: &Map<String, Value>,
    field: &'static str,
    ln: usize,
) -> Result<PublishOutcome, JournalError> {
    let inner = req_field(obj, field, ln)?
        .as_object()
        .ok_or_else(|| JournalError::InvalidField {
            line_number: ln,
            field,
            detail: "expected publish outcome object".to_owned(),
        })?;
    let status = req_str(inner, "status", ln)?;
    match status.as_str() {
        "published" => Ok(PublishOutcome::Published {
            new_main: req_str(inner, "new_main", ln)?,
        }),
        "cas_moved" => Ok(PublishOutcome::CasMoved {
            observed_base: req_str(inner, "observed_base", ln)?,
        }),
        "failed" => Ok(PublishOutcome::Failed {
            reason: req_str(inner, "reason", ln)?,
        }),
        other => Err(JournalError::InvalidField {
            line_number: ln,
            field,
            detail: format!("unknown publish outcome {other}"),
        }),
    }
}
