//! `identity.promote`: widen an enrolled seat's grants to a declared role's capabilities or to named
//! catalog capabilities (gen3 `fleetd/seatauth.py` `promote`, `_promotion_plan`, `promotion_unchanged`).
//!
//! `fleet seat role <seat> <role> [--apply]` gives every capability of a declared role; `fleet seat grant
//! <seat> <cap>[,<cap>]` gives the named catalog capabilities at once. `settings.scoped_set` and
//! `autoswitch.run` are reserved for the dedicated [`super::grant`] writer, never promotion. Each call is ONE
//! journaled operation under [`NAMESPACE`], as an `identity.add` act, through [`super::write::apply_operation`].
//! `dry_run` reads the same plan under the same grants and writes nothing.
//!
//! The caller must hold `identity.add` (the store authorizes the operation's own verb) AND the policy
//! capability `seats.promote_by` names ([`crate::identity::PROMOTE_BY`], read per call by the front and passed
//! as `by`). A `by` that is not a catalog capability is `INVALID_CONFIGURATION` and grants nothing, exactly as
//! gen3's `promotion_policy` refuses a broken setting.
//!
//! The recorded enrollment role (`identity_roles`) is immutable intent (schema.sql) and is NOT rewritten: a
//! promotion is the journaled operation plus the grants it adds. A promotion whose plan adds nothing is the
//! one no-op answer ([`Promoted::Unchanged`]): nothing is written and the operation row rolls back, as gen3's
//! `Unchanged` raised inside the mutate does.

use serde_json::{Map, Value};

use crate::identity::{role_capabilities, valid_label, AUTOSWITCH_RUN, CAPABILITIES, PROMOTE_BY, SCOPED_SET};

use super::code;
use super::driver::{Driver, Sql, Tx};
use super::model::Limits;
use super::open::Opened;
use super::write::{self, Context, Receipt};
use super::StoreError;

/// gen3's ctx namespace for a promotion (`seatauth.PROMOTE_NAMESPACE`, `seatauth.py:511`).
pub const NAMESPACE: &str = "fleetd.identity.promote/1";
/// The verb a promotion records: it is an `identity.add` act (`seatauth.py:583`).
pub const VERB: &str = "identity.add";

/// The sentinel an already-holding promotion aborts its mutation with; [`promote`] turns it into
/// [`Promoted::Unchanged`]. It is a private code no other path produces, and the transaction rolls back
/// before the caller sees it, so no operations row and no receipt survive (gen3's `Unchanged` raised
/// inside `mutate`).
const ALREADY_HOLDING: &str = "identity-promote-unchanged";

/// The answer of an `identity.promote`: a committed receipt, the dry-run plan, or the no-op `Unchanged` line.
#[derive(Debug, Clone, PartialEq)]
pub enum Promoted {
    /// The receipt of the operation that promoted (or a replay of it).
    Committed(Box<Receipt>),
    /// The dry-run plan: what the promotion would add, with nothing written (`seatauth.py:569-577`).
    Preview(Value),
    /// The identity already holds everything asked for; nothing was written.
    Unchanged(String),
}

/// A validated `promote` request (`seatauth.promote`'s arguments, in gen3's order).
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
}

/// Validate the request shape and its capability words (`seatauth.py:563-583`), refusing each with gen3's word.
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
    Ok(PromotionRequest { name: name.to_owned(), key, dry_run, by: by.to_owned(), role, wanted, what })
}

fn dedicated_grant_only(capability: &str) -> bool {
    capability == SCOPED_SET || capability == AUTOSWITCH_RUN
}

/// The catalog capabilities promotion can issue, in catalog order. Not the `seats.promote_by` policy domain.
pub(crate) fn promotable_capabilities() -> impl Iterator<Item = &'static str> {
    CAPABILITIES.iter().copied().filter(|cap| !dedicated_grant_only(cap))
}

/// gen3's `invalid_capabilities` sentence, listing the catalog capabilities promotion accepts.
fn invalid_capabilities() -> StoreError {
    let allowed: Vec<&str> = promotable_capabilities().collect();
    StoreError::new(
        code::INVALID_CAPABILITIES,
        format!("capabilities is a non-empty list of: {}", allowed.join(", ")),
    )
}

/// What validate learned, for the mutate to consume (gen3's `_promotion_plan` result).
struct PromotionPlan {
    enrolled_role: Option<String>,
    principal_id: String,
    held: Vec<String>,
    added: Vec<String>,
}

/// gen3's `_promotion_plan` (`seatauth.py:530-550`), read in the caller's transaction.
///
/// The recorded enrollment role (`identity_roles`) is immutable intent and is not rewritten. The target must be
/// a live SEAT key in the caller's project/repository, else `AUTH_DENIED` with gen3's wording.
fn promotion_plan(
    tx: &mut dyn Tx,
    caller: &Context,
    name: &str,
    wanted: &[String],
    by: &str,
) -> Result<PromotionPlan, StoreError> {
    // gen3 `store.require(conn, context, by)`.
    write::authorize(tx, caller, by)?;
    let project = caller.project_id.clone();
    let repo = caller.repo_id.clone();
    let target = tx.query_one(
        "SELECT principal_id,seat_id FROM identity_keys WHERE label=? AND project_id=? AND repo_id IS ? AND revoked=0",
        &[
            Sql::Text(name.to_owned()),
            Sql::Text(project.clone()),
            repo.clone().map(Sql::Text).unwrap_or(Sql::Null),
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
        &[Sql::Text(project.clone()), Sql::Text(principal_id.to_owned())],
    )?;
    let enrolled_role = enrolled
        .as_ref()
        .and_then(|row| row.first())
        .and_then(Sql::as_text)
        .map(str::to_owned);
    let rows = tx.query_all(
        "SELECT capability FROM grants WHERE principal_id=? AND project_id=? AND repo_id IS ? AND revoked=0",
        &[
            Sql::Text(principal_id.to_owned()),
            Sql::Text(project),
            repo.map(Sql::Text).unwrap_or(Sql::Null),
        ],
    )?;
    let held: std::collections::BTreeSet<String> = rows
        .iter()
        .filter_map(|row| row.first().and_then(Sql::as_text).map(str::to_owned))
        .collect();
    let added: Vec<String> = wanted.iter().filter(|cap| !held.contains(*cap)).cloned().collect();
    Ok(PromotionPlan { enrolled_role, principal_id: principal_id.to_owned(), held: held.into_iter().collect(), added })
}

/// gen3's `AUTH_DENIED` wording for a name that is not an enrolled seat key here.
fn not_an_enrolled_seat(name: &str) -> StoreError {
    StoreError::new(
        code::AUTH_DENIED,
        format!("{name} is not an enrolled seat key in the caller's project/repository"),
    )
}

/// Run `identity.promote`: validate, then a dry-run read or one journaled operation (`seatauth.py:552-617`).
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
            write::authorize(tx, caller, VERB)?;
            plan = Some(promotion_plan(tx, caller, &ask.name, &ask.wanted, &ask.by)?);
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

    // State computed in `validate` and consumed by `mutate`, exactly as gen3 closes over `plan`
    // (`seatauth.py:579-591`). The two callbacks are taken at once, so the plan rides a `RefCell`.
    let plan = std::cell::RefCell::new(None::<PromotionPlan>);
    let mut validate = |tx: &mut dyn Tx| -> Result<(), StoreError> {
        *plan.borrow_mut() = Some(promotion_plan(tx, caller, &ask.name, &ask.wanted, &ask.by)?);
        Ok(())
    };
    let mut mutate = |tx: &mut dyn Tx| -> Result<Value, StoreError> {
        let plan = plan.borrow();
        let plan = plan.as_ref().ok_or_else(|| StoreError::bare(ALREADY_HOLDING))?;
        if plan.added.is_empty() {
            return Err(StoreError::bare(ALREADY_HOLDING));
        }
        super::grant::insert_grants(tx, &plan.principal_id, &caller.project_id, &caller.repo_id, &plan.added)?;
        Ok(serde_json::json!({
            "name": ask.name,
            "role": ask.role,
            "enrolled_role": plan.enrolled_role,
            "added": plan.added,
        }))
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
        Ok(receipt) => Ok(Promoted::Committed(Box::new(receipt))),
        Err(err) if err.code == ALREADY_HOLDING => Ok(Promoted::Unchanged(unchanged_line(&ask.name, &ask.what))),
        Err(err) => Err(err),
    }
}

/// The dry-run plan as gen3 answers it (`seatauth.py:569-577`): the plan with `principal_id` removed.
fn preview_doc(ask: &PromotionRequest, plan: &PromotionPlan) -> Value {
    serde_json::json!({
        "name": ask.name,
        "enrolled_role": plan.enrolled_role,
        "held": plan.held,
        "added": plan.added,
        "role": ask.role,
        "dry_run": true,
    })
}

/// gen3 `promotion_unchanged(name, what)` / `unchanged.said`: the one no-op line, word for word.
pub fn unchanged_line(name: &str, what: &str) -> String {
    format!("identity {name}: already holding {what}: nothing was written and nobody was told")
}
