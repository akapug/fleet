//! `fleet seat role <seat> <role> [--apply]` gives every capability of a declared role; `fleet seat grant
//! <seat> <cap>[,<cap>]` gives the named catalog capabilities at once. `settings.scoped_set` and
//! `autoswitch.run` are reserved for the dedicated [`super::grant`] writer, never promotion. Each call is ONE
//! journaled operation under [`NAMESPACE`], as an `identity.add` act, through [`super::write::apply_operation`].
//! `dry_run` reads the same plan under the same grants and writes nothing.
//!
//! ONE RIGHT TAKEN BACK (`take`, `fleet seat set <seat> --drop-right <cap> --why TEXT`): the same plan, held to the same
//! rule as giving that right, revokes the seat's grant of the one capability named and nothing else: its key, its ids
//! and its other grants stand. Narrower than giving in two ways: a key holding a right its taker does not hold is above
//! the taker, and `identity.add` is never taken alone. The receipt names who took it and why.

use serde_json::{Map, Value};

use crate::identity::{role_capabilities, valid_label, AUTOSWITCH_RUN, CAPABILITIES, DELEGATE_BY, PROMOTE_BY, SCOPED_SET};

use super::code;
use super::driver::{Driver, Sql, Tx};
use super::model::Limits;
use super::open::Opened;
use super::write::{self, Context, Receipt};
use super::StoreError;

pub const NAMESPACE: &str = "fleetd.identity.promote/1";
pub const VERB: &str = "identity.add";

/// The sentinel an already-holding promotion aborts its mutation with; [`promote`] turns it into [`Promoted::Unchanged`].
const ALREADY_HOLDING: &str = "identity-promote-unchanged";

/// The answer of an `identity.promote`: a committed receipt, the dry-run plan, or the no-op `Unchanged` line.
#[derive(Debug, Clone, PartialEq)]
pub enum Promoted {
    /// The receipt of the operation that promoted (or a replay of it).
    Committed(Box<Receipt>),
    Preview(Value),
    /// The identity already holds everything asked for; nothing was written.
    Unchanged(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PromotionRequest {
    name: String,
    key: String,
    dry_run: bool,
    by: String,
    role: Option<String>,
    /// The sorted, de-duplicated capabilities being promoted.
    wanted: Vec<String>,
    /// What the unchanged line names: `every <role> capability`, or the sorted capability list.
    what: String,
    /// A seats lead's promotion: the capabilities it may hand on (the role words'), authorized by [`DELEGATE_BY`].
    delegate: Option<Vec<String>>,
    /// Take the one capability in `wanted` back instead of giving it, and why.
    take: Option<String>,
}

fn validate_request(request: &Map<String, Value>) -> Result<PromotionRequest, StoreError> {
    let name = request.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_label(name) {
        return Err(StoreError::new(code::INVALID_NAME, "name must be a plain label"));
    }
    // The front reads seats.promote_by through `identity::promotion_policy`; this is the store's own fail-closed
    // gate, so a bad policy word can never widen a seat even if a caller hands it over.
    let by = request.get("by").and_then(Value::as_str).unwrap_or("");
    if !CAPABILITIES.contains(&by) {
        return Err(StoreError::new(
            code::INVALID_CONFIGURATION,
            format!("{PROMOTE_BY} does not name a capability; nothing was granted"),
        ));
    }
    let role = match request.get("role") {
        None | Some(Value::Null) => None,
        Some(Value::String(role)) => Some(role.clone()),
        Some(_) => {
            return Err(StoreError::new(
                code::INVALID_ROLE,
                "role must name a declared seat role (integrator, seat)",
            ))
        }
    };
    let named = request.get("capabilities").and_then(Value::as_array);
    let (wanted, what) = if let Some(role) = &role {
        let caps = role_capabilities(role).map_err(|_| {
            StoreError::new(code::INVALID_ROLE, "role must name a declared seat role (integrator, seat)")
        })?;
        let mut sorted: Vec<String> = caps.iter().map(|c| (*c).to_owned()).collect();
        sorted.sort();
        (sorted, format!("every {role} capability"))
    } else {
        let caps = match named {
            Some(items) if !items.is_empty() => items,
            _ => return Err(invalid_capabilities()),
        };
        let mut set = std::collections::BTreeSet::new();
        for item in caps {
            match item.as_str() {
                Some(cap) if CAPABILITIES.contains(&cap) => {
                    set.insert(cap.to_owned());
                }
                _ => return Err(invalid_capabilities()),
            }
        }
        let sorted: Vec<String> = set.into_iter().collect();
        let what = sorted.join(", ");
        (sorted, what)
    };
    // Check the expanded role as well as explicit names, even when a role supplies the effective set.
    // Refuse the whole request before either the preview or the journaled writer.
    let reserved = wanted
        .iter()
        .map(String::as_str)
        .chain(named.into_iter().flatten().filter_map(Value::as_str))
        .find(|cap| dedicated_grant_only(cap));
    if let Some(cap) = reserved {
        return Err(StoreError::new(
            code::INVALID_CAPABILITIES,
            format!("{cap} can only be issued through identity.grant, not promotion"),
        ));
    }
    let key = match request.get("key") {
        Some(Value::String(named)) if !named.is_empty() => named.clone(),
        _ => return Err(StoreError::new(code::INVALID_KEY, "key names this promotion, including retries")),
    };
    let dry_run = match request.get("dry_run") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(StoreError::new(code::INVALID_INPUT, "dry_run must be boolean")),
    };
    let delegate = match request.get("delegate") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items.iter()
                .map(|item| item.as_str().filter(|cap| CAPABILITIES.contains(cap)).map(str::to_owned))
                .collect::<Option<Vec<String>>>()
                .ok_or_else(invalid_capabilities)?,
        ),
        Some(_) => return Err(invalid_capabilities()),
    };
    let take = match request.get("take") {
        None | Some(Value::Null) => None,
        Some(Value::String(why)) if !why.trim().is_empty() && role.is_none() && wanted.len() == 1 => Some(why.trim().to_owned()),
        Some(_) => return Err(StoreError::new(code::INVALID_INPUT, "taking a right back names one capability and says why")),
    };
    if take.is_some() && wanted[0] == VERB {
        return Err(StoreError::new(
            code::INVALID_CAPABILITIES,
            format!("{VERB} is never taken alone: `fleetc identity-revoke --name {name}` ends the key"),
        ));
    }
    Ok(PromotionRequest { name: name.to_owned(), key, dry_run, by: by.to_owned(), role, wanted, what, delegate, take })
}

fn dedicated_grant_only(capability: &str) -> bool {
    capability == SCOPED_SET || capability == AUTOSWITCH_RUN
}

/// The catalog capabilities promotion can issue, in catalog order. Not the `seats.promote_by` policy domain.
pub(crate) fn promotable_capabilities() -> impl Iterator<Item = &'static str> {
    CAPABILITIES.iter().copied().filter(|cap| !dedicated_grant_only(cap))
}

fn invalid_capabilities() -> StoreError {
    let allowed: Vec<&str> = promotable_capabilities().collect();
    StoreError::new(
        code::INVALID_CAPABILITIES,
        format!("capabilities is a non-empty list of: {}", allowed.join(", ")),
    )
}

struct PromotionPlan {
    enrolled_role: Option<String>,
    principal_id: String,
    held: Vec<String>,
    /// What the act changes: the grants it adds, or, for a `take`, the one it ends.
    moved: Vec<String>,
}

/// The live capabilities of `principal` in the caller's project and repository.
fn live_grants(tx: &mut dyn Tx, caller: &Context, principal: &str) -> Result<std::collections::BTreeSet<String>, StoreError> {
    let rows = tx.query_all(
        "SELECT capability FROM grants WHERE principal_id=? AND project_id=? AND repo_id IS ? AND revoked=0",
        &[
            Sql::Text(principal.to_owned()),
            Sql::Text(caller.project_id.clone()),
            caller.repo_id.clone().map(Sql::Text).unwrap_or(Sql::Null),
        ],
    )?;
    Ok(rows.iter().filter_map(|row| row.first().and_then(Sql::as_text).map(str::to_owned)).collect())
}

fn promotion_plan(tx: &mut dyn Tx, caller: &Context, ask: &PromotionRequest) -> Result<PromotionPlan, StoreError> {
    let (name, wanted) = (ask.name.as_str(), ask.wanted.as_slice());
    match &ask.delegate {
        None => write::authorize(tx, caller, &ask.by)?,
        Some(grantable) => {
            write::authorize(tx, caller, DELEGATE_BY)?;
            for cap in wanted {
                if !grantable.contains(cap) {
                    return Err(StoreError::new(
                        code::AUTH_DENIED,
                        format!("{cap} is given by no seats.role_grants role, so giving it needs {}", ask.by),
                    ));
                }
                // The giver holds it live: a lead hands on only what its own key holds.
                write::authorize(tx, caller, cap)?;
            }
        }
    }
    let project = caller.project_id.clone();
    let repo = caller.repo_id.clone();
    let target = tx.query_one(
        "SELECT principal_id,seat_id FROM identity_keys WHERE label=? AND project_id=? AND repo_id IS ? AND revoked=0",
        &[
            Sql::Text(name.to_owned()),
            Sql::Text(project.clone()),
            repo.map(Sql::Text).unwrap_or(Sql::Null),
        ],
    )?;
    let Some(target) = target else {
        return Err(not_an_enrolled_seat(name));
    };
    let (Some(principal_id), Some(_seat)) = (
        target.first().and_then(Sql::as_text),
        target.get(1).and_then(Sql::as_text),
    ) else {
        return Err(not_an_enrolled_seat(name));
    };
    let enrolled = tx.query_one(
        "SELECT role FROM identity_roles WHERE project_id=? AND principal_id=?",
        &[Sql::Text(project), Sql::Text(principal_id.to_owned())],
    )?;
    let enrolled_role = enrolled
        .as_ref()
        .and_then(|row| row.first())
        .and_then(Sql::as_text)
        .map(str::to_owned);
    let held = live_grants(tx, caller, principal_id)?;
    if ask.take.is_some() {
        let mine = live_grants(tx, caller, &caller.principal_id)?;
        let above: Vec<&str> = held.difference(&mine).map(String::as_str).collect();
        if !above.is_empty() {
            return Err(StoreError::new(
                code::AUTH_DENIED,
                format!("{name}'s key holds {}, which the caller's does not, so it is above the caller; a key holding them takes its rights", above.join(", ")),
            ));
        }
    }
    let moved: Vec<String> = wanted.iter().filter(|cap| held.contains(*cap) == ask.take.is_some()).cloned().collect();
    Ok(PromotionPlan { enrolled_role, principal_id: principal_id.to_owned(), held: held.into_iter().collect(), moved })
}

fn not_an_enrolled_seat(name: &str) -> StoreError {
    StoreError::new(
        code::AUTH_DENIED,
        format!("{name} is not an enrolled seat key in the caller's project/repository"),
    )
}

pub fn promote<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
    limits: &Limits,
) -> Result<Promoted, StoreError> {
    let ask = validate_request(request)?;
    if ask.dry_run {
        let mut plan = None;
        store.driver.execute_in_tx(&mut |tx| {
            write::authorize(tx, caller, if ask.delegate.is_some() { DELEGATE_BY } else { VERB })?;
            plan = Some(promotion_plan(tx, caller, &ask)?);
            Ok(())
        })?;
        let plan = plan.ok_or_else(|| StoreError::bare(code::STORAGE_IO))?;
        return Ok(Promoted::Preview(preview_doc(&ask, &plan)));
    }

    let mut payload = Map::new();
    payload.insert("name".to_owned(), Value::String(ask.name.clone()));
    payload.insert(
        "role".to_owned(),
        ask.role.clone().map(Value::String).unwrap_or(Value::Null),
    );
    payload.insert(
        "capabilities".to_owned(),
        Value::Array(ask.wanted.iter().cloned().map(Value::String).collect()),
    );
    payload.insert("by".to_owned(), Value::String(ask.by.clone()));
    if ask.delegate.is_some() {
        payload.insert("delegated_by".to_owned(), Value::String(DELEGATE_BY.to_owned()));
    }
    if let Some(why) = &ask.take {
        payload.insert("take".to_owned(), Value::String(why.clone()));
    }

    let plan = std::cell::RefCell::new(None::<PromotionPlan>);
    let mut validate = |tx: &mut dyn Tx| -> Result<(), StoreError> {
        *plan.borrow_mut() = Some(promotion_plan(tx, caller, &ask)?);
        Ok(())
    };
    let mut mutate = |tx: &mut dyn Tx| -> Result<Value, StoreError> {
        let plan = plan.borrow();
        let plan = plan.as_ref().ok_or_else(|| StoreError::bare(ALREADY_HOLDING))?;
        if plan.moved.is_empty() {
            return Err(StoreError::bare(ALREADY_HOLDING));
        }
        if let Some(why) = &ask.take {
            for cap in &plan.moved {
                super::grant::revoke_grant(tx, &plan.principal_id, &caller.project_id, &caller.repo_id, cap)?;
            }
            return Ok(serde_json::json!({ "name": ask.name, "taken": plan.moved, "by": caller.name, "why": why }));
        }
        super::grant::insert_grants(tx, &plan.principal_id, &caller.project_id, &caller.repo_id, &plan.moved)?;
        Ok(serde_json::json!({
            "name": ask.name,
            "role": ask.role,
            "enrolled_role": plan.enrolled_role,
            "added": plan.moved,
        }))
    };
    let applied = if ask.delegate.is_some() {
        write::apply_delegated(store, caller, NAMESPACE, &ask.key, VERB, DELEGATE_BY, &payload, limits, &mut validate, &mut mutate)
    } else {
        write::apply_operation(store, caller, NAMESPACE, &ask.key, VERB, &payload, limits, Some(&mut validate), &mut mutate)
    };
    match applied {
        Ok(receipt) => Ok(Promoted::Committed(Box::new(receipt))),
        Err(err) if err.code == ALREADY_HOLDING => Ok(Promoted::Unchanged(match ask.take {
            None => unchanged_line(&ask.name, &ask.what),
            Some(_) => format!("identity {}: holds no {}: nothing was written and nobody was told", ask.name, ask.what),
        })),
        Err(err) => Err(err),
    }
}

fn preview_doc(ask: &PromotionRequest, plan: &PromotionPlan) -> Value {
    serde_json::json!({
        "name": ask.name,
        "enrolled_role": plan.enrolled_role,
        "held": plan.held,
        (if ask.take.is_some() { "taken" } else { "added" }): plan.moved,
        "role": ask.role,
        "dry_run": true,
    })
}

pub fn unchanged_line(name: &str, what: &str) -> String {
    format!("identity {name}: already holding {what}: nothing was written and nobody was told")
}
