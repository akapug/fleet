//! `identity.reconcile`: repair a declared-role seat's missing grants, never re-enroll a key and never
//! revive an explicit revocation (`seatauth.py:834-901`).
//!
//! The act is deliberately narrow. It repairs only a *declared* role's omissions: it reads the seat's
//! recorded enrollment role (`identity_roles`), refuses to select any other role, and adds exactly the
//! role's capabilities the seat does not already hold. A grant that was explicitly revoked is never
//! restored (`a declared role grant was explicitly revoked`), and an existing enrollment's `KEY_TAKEN`
//! is left intact — this verb never enrols a key.
//!
//! One legacy path is kept because gen3 kept it: an *untyped* seat (one enrolled before roles were
//! recorded) whose enrollment grants still carry all three [`LEGACY_INTEGRATOR_EVIDENCE`] capabilities,
//! unrevoked, in this repository, may be stamped `integrator` by a *different* integrator. The stamp
//! commits once with the repair and is immutable after (`identity_roles` triggers). This is eligibility
//! for an explicit stamp, not recovered intent; the doc on [`legacy_integrator`] carries gen3's caveat.
//!
//! The authority check is gen3's `store.require(conn, context, capability)` (`storage.py:907`): inside
//! the validate callback, before receipt replay, the caller must hold the role's every capability *for
//! this project/repository*, from the same transaction. [`super::write::authorize`] is that check.

use serde_json::{Map, Value};

use crate::identity::{role_capabilities, LEGACY_INTEGRATOR_EVIDENCE};

use super::code;
use super::driver::{Driver, Sql, Tx};
use super::model::Limits;
use super::open::Opened;
use super::write::{self, Context, Receipt};
use super::StoreError;

/// gen3's ctx namespace for a role reconciliation (`seatauth.py:893`, `fleetd.identity.role/1`).
pub const NAMESPACE: &str = "fleetd.identity.role/1";
/// The verb a reconciliation records: it is an `identity.add` act (`seatauth.py:897`).
pub const VERB: &str = "identity.add";

/// The answer of an `identity.reconcile`: a committed receipt, or the no-op `Unchanged` line.
#[derive(Debug, Clone, PartialEq)]
pub enum Reconciled {
    /// The receipt of the operation that reconciled (or a replay of it).
    Committed(Box<Receipt>),
    /// The seat already holds the declared role's every capability; nothing was written.
    Unchanged(String),
}

/// A validated `identity.reconcile` request (`seatauth.py:841-849`).
struct ReconcileRequest {
    name: String,
    public_key: String,
    role: String,
    key: String,
}

/// Validate the request shape and that `role` names a catalog role (`seatauth.py:841-849`).
fn validate_request(request: &Map<String, Value>) -> Result<ReconcileRequest, StoreError> {
    let (name, public_key) = super::grant::named_key(request)?;
    let role = request.get("role").and_then(Value::as_str).unwrap_or("");
    if role_capabilities(role).is_err() {
        return Err(StoreError::new(code::INVALID_ROLE, "role must name a declared seat role"));
    }
    // gen3 refuses a reconciliation with no key of its own (`seatauth.py:847-848`): a retry must be the same one.
    let key = match request.get("key") {
        Some(Value::String(named)) if !named.is_empty() => named.clone(),
        _ => return Err(StoreError::new(code::INVALID_KEY, "key names this reconciliation, including retries")),
    };
    Ok(ReconcileRequest {
        name: name.to_owned(),
        public_key: public_key.to_owned(),
        role: role.to_owned(),
        key,
    })
}

/// Run `identity.reconcile` (`seatauth.py:834-901`): validate, then one transaction.
pub fn reconcile<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
    limits: &Limits,
) -> Result<Reconciled, StoreError> {
    let ask = validate_request(request)?;
    let required = role_capabilities(&ask.role)
        .map_err(|_| StoreError::new(code::INVALID_INPUT, "role must name a declared seat role"))?;
    let project = caller.project_id.clone();
    let repo = caller.repo_id.clone();
    let mut payload = Map::new();
    payload.insert("name".to_owned(), Value::String(ask.name.clone()));
    payload.insert("public_key".to_owned(), Value::String(ask.public_key.clone()));
    payload.insert("role".to_owned(), Value::String(ask.role.clone()));
    payload.insert(
        "required".to_owned(),
        Value::Array(required.iter().map(|c| Value::String((*c).to_owned())).collect()),
    );

    // State computed in `validate` and consumed by `mutate`, exactly as gen3 closes over `target`,
    // `missing` and `stamp` (`seatauth.py:850-891`). The two callbacks are taken by `apply_operation`
    // at once, so the shared state rides a `RefCell` rather than a captured `mut`.
    let plan = std::cell::RefCell::new(Plan { principal: String::new(), missing: Vec::new(), stamp: false });

    let mut validate = |tx: &mut dyn Tx| -> Result<(), StoreError> {
        *plan.borrow_mut() = check_target(tx, caller, &ask, &project, repo.as_deref())?;
        Ok(())
    };
    let mut mutate = |tx: &mut dyn Tx| -> Result<Value, StoreError> {
        let plan = plan.borrow();
        // `validate` always runs before `mutate` (apply_operation), so the plan is filled here.
        let principal = plan.principal.clone();
        if plan.missing.is_empty() && !plan.stamp {
            return Err(StoreError::bare(ALREADY_RECONCILED));
        }
        if plan.stamp {
            tx.execute(
                "INSERT INTO identity_roles VALUES (?,?,?)",
                &[
                    Sql::Text(project.clone()),
                    Sql::Text(principal.clone()),
                    Sql::Text(ask.role.clone()),
                ],
            )?;
        }
        super::grant::insert_grants(tx, &principal, &project, &repo, &plan.missing)?;
        Ok(serde_json::json!({ "name": ask.name, "role": ask.role, "added": plan.missing.clone() }))
    };
    match write::apply_operation(
        store,
        caller,
        NAMESPACE,
        &ask.key,
        VERB,
        &payload,
        limits,
        Some(&mut validate),
        &mut mutate,
    ) {
        Ok(receipt) => Ok(Reconciled::Committed(Box::new(receipt))),
        Err(err) if err.code == ALREADY_RECONCILED => Ok(Reconciled::Unchanged(format!(
            "identity {}: already holds the declared {} role",
            ask.name, ask.role
        ))),
        Err(err) => Err(err),
    }
}

/// What the validate callback learned, for the mutate to consume.
struct Plan {
    principal: String,
    missing: Vec<String>,
    stamp: bool,
}

/// The preconditions gen3's `validate` checks (`seatauth.py:850-880`): the target is a live seat key
/// in the caller's project/repository, its session/incarnation is active, its recorded role matches
/// the asked role (or the legacy stamp applies), the caller holds the role's every capability, no
/// declared-role grant of the target was explicitly revoked, and exactly which capabilities are
/// missing.
fn check_target(
    tx: &mut dyn Tx,
    caller: &Context,
    ask: &ReconcileRequest,
    project: &str,
    repo: Option<&str>,
) -> Result<Plan, StoreError> {
    let target = tx.query_one(
        "SELECT principal_id,session_id,seat_id FROM identity_keys WHERE public_key_hex=? \
         AND label=? AND project_id=? AND repo_id IS ? AND revoked=0",
        &[
            Sql::Text(ask.public_key.clone()),
            Sql::Text(ask.name.clone()),
            Sql::Text(project.to_owned()),
            repo.map(|r| Sql::Text(r.to_owned())).unwrap_or(Sql::Null),
        ],
    )?;
    let Some(target) = target else {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            "reconciliation needs an active enrolled seat in the caller's project/repository",
        ));
    };
    let principal = target.first().and_then(Sql::as_text).unwrap_or("").to_owned();
    let session = target.get(1).and_then(Sql::as_text).unwrap_or("");
    let Some(seat) = target.get(2).and_then(Sql::as_text) else {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            "reconciliation needs an active enrolled seat in the caller's project/repository",
        ));
    };
    let active = tx.query_one(
        "SELECT 1 FROM sessions s JOIN seat_incarnations i \
         ON i.project_id=s.project_id AND i.incarnation_id=s.incarnation_id \
         AND i.principal_id=s.principal_id WHERE s.project_id=? AND s.session_id=? \
         AND s.principal_id=? AND i.seat_id=? AND s.state='ACTIVE' AND i.state='ACTIVE'",
        &[
            Sql::Text(project.to_owned()),
            Sql::Text(session.to_owned()),
            Sql::Text(principal.clone()),
            Sql::Text(seat.to_owned()),
        ],
    )?;
    if active.is_none() {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            "the target seat's current session/incarnation is not active",
        ));
    }
    // The recorded enrollment role (`identity_roles`), or a legacy integrator stamp for an untyped seat.
    let recorded = tx.query_one(
        "SELECT role FROM identity_roles WHERE project_id=? AND principal_id=?",
        &[Sql::Text(project.to_owned()), Sql::Text(principal.clone())],
    )?;
    let (intent, stamp) = match recorded.and_then(|row| row.first().and_then(Sql::as_text).map(str::to_owned)) {
        Some(role) => (role, false),
        None => (legacy_integrator(tx, caller, &principal, project, repo, &ask.role)?, true),
    };
    if intent != ask.role {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            format!("the target's recorded enrollment role is {intent}; reconciliation cannot select another role"),
        ));
    }
    let required = role_capabilities(&intent).map_err(|_| {
        StoreError::new(code::INVALID_INPUT, "the recorded role names no capability verbs")
    })?;
    // The caller must hold every capability of the role it is reconciling (`store.require`, `:876`).
    for capability in &required {
        write::authorize(tx, caller, capability)?;
    }
    let grants = tx.query_all(
        "SELECT capability,revoked FROM grants WHERE principal_id=? AND project_id=? AND repo_id IS ?",
        &[
            Sql::Text(principal.clone()),
            Sql::Text(project.to_owned()),
            repo.map(|r| Sql::Text(r.to_owned())).unwrap_or(Sql::Null),
        ],
    )?;
    let mut held = std::collections::BTreeSet::new();
    for row in &grants {
        let capability = row.first().and_then(Sql::as_text).unwrap_or("");
        let revoked = row.get(1).and_then(Sql::as_int).unwrap_or(1) != 0;
        if revoked && required.contains(&capability) {
            return Err(StoreError::new(
                code::AUTH_DENIED,
                "a declared role grant was explicitly revoked; reconciliation never restores it",
            ));
        }
        if !revoked {
            held.insert(capability.to_owned());
        }
    }
    // `required` is de-duplicated and already ordered (`role_capabilities`), so filtering keeps order.
    let missing: Vec<String> = required.iter().filter(|c| !held.contains(**c)).map(|c| (*c).to_owned()).collect();
    Ok(Plan { principal, missing, stamp })
}

/// The eligibility for stamping an untyped seat `integrator` (`seatauth.py:488-515`).
///
/// The policy requires all three historical integrator-default capabilities in this repository and no
/// revoked grant. The caller must be a different principal (an untyped seat's role is stamped by
/// another integrator, never by itself). A deliberately custom enrollment carrying all three remains
/// possible and is an explicitly accepted residual; a narrower untyped seat is refused.
fn legacy_integrator(
    tx: &mut dyn Tx,
    caller: &Context,
    principal: &str,
    project: &str,
    repo: Option<&str>,
    role: &str,
) -> Result<String, StoreError> {
    if role != "integrator" {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            "the target has no recorded enrollment role; only an untyped seat whose enrollment grants \
             carry the legacy integrator evidence can be stamped, as integrator",
        ));
    }
    if principal == caller.principal_id {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            "an untyped seat's role is stamped by another integrator, never by itself",
        ));
    }
    let rows = tx.query_all(
        "SELECT capability,revoked,repo_id IS ? FROM grants WHERE principal_id=? AND project_id=?",
        &[
            repo.map(|r| Sql::Text(r.to_owned())).unwrap_or(Sql::Null),
            Sql::Text(principal.to_owned()),
            Sql::Text(project.to_owned()),
        ],
    )?;
    let mut held = std::collections::BTreeSet::new();
    let mut any_revoked = false;
    for row in &rows {
        let capability = row.first().and_then(Sql::as_text).unwrap_or("");
        let revoked = row.get(1).and_then(Sql::as_int).unwrap_or(1) != 0;
        let here = row.get(2).and_then(Sql::as_int).unwrap_or(0) != 0;
        if revoked {
            any_revoked = true;
        }
        if here && !revoked {
            held.insert(capability.to_owned());
        }
    }
    let carries_evidence = LEGACY_INTEGRATOR_EVIDENCE.iter().all(|c| held.contains(*c));
    if any_revoked || !carries_evidence {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            "the target has no recorded enrollment role, and its enrollment grants do not carry every \
             legacy integrator capability unrevoked; reconciliation cannot infer intent",
        ));
    }
    Ok("integrator".to_owned())
}

/// The sentinel an already-reconciled seat aborts its mutation with; [`reconcile`] turns it into
/// `Unchanged`. Like [`super::revoke`]'s, it is a private code no other path produces, and the
/// transaction rolls back before the caller sees it, so no operations row survives (gen3's `Unchanged`
/// raised inside `mutate`, `seatauth.py:884-885`).
const ALREADY_RECONCILED: &str = "identity-reconcile-unchanged";
