//! `identity.revoke`: end a key, its session, its incarnation and its grants (`seatauth.py:903-939`).
//!
//! A revocation is one-way: a revoked key never comes back (`KEY_TAKEN`). Two answers gen3 pairs with the
//! write, both kept here:
//!
//! * `dry_run` names the identity and key it WOULD end and writes nothing (`_preview_revoke`,
//!   `seatauth.py:428-447`), under the same `identity.revoke` grant the real call needs, so a preview is
//!   never a way to learn a key the caller could not revoke.
//! * a real revoke of an already-revoked name is one `Unchanged` line: nothing is written (gen3 raises
//!   `Unchanged` inside the mutation, which rolls the whole transaction back, operations row included).
//!
//! A key cannot revoke itself (`revoke_self`): another holder of `identity.revoke` does it.

use serde_json::{Map, Value};

use crate::identity::valid_label;

use super::add::NAMESPACE;
use super::code;
use super::driver::{Driver, Sql, Tx};
use super::model::{self, Limits};
use super::open::Opened;
use super::write::{self, Context, Receipt};
use super::StoreError;

/// The verb a revocation records (`seatauth.py:934`).
pub const VERB: &str = "identity.revoke";

/// The sentinel an already-revoked name aborts its mutation with; [`revoke`] turns it into `Unchanged`.
/// It is a private code no other path produces, and the transaction rolls back before the caller sees it,
/// so no operations row and no receipt survive (gen3's `Unchanged` raised inside `mutate`).
const ALREADY_REVOKED: &str = "identity-revoke-unchanged";

/// Returned by [`revoke_gated`] when the live key/principal changed or an active session was not gated;
/// the caller drops the gate and SQLite writer and retries from [`target_sessions`].
pub const REVALIDATE_RETRY: &str = "identity-revoke-revalidate-retry";

/// Snapshot of a live revocation target and its active sessions, read before acquiring the shared session gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeTarget {
    pub public_key_hex: String,
    pub principal_id: String,
    pub sessions: Vec<String>,
}

/// The answer of an `identity.revoke`: a committed receipt, or the no-op `Unchanged` line.
#[derive(Debug, Clone, PartialEq)]
pub enum Revoked {
    /// The receipt of the operation that revoked (or a replay of it).
    Committed(Box<Receipt>),
    /// The identity was already revoked; nothing was written.
    Unchanged(String),
}

/// What a `dry_run` sees: the identity and key a real revoke would end (`_preview_revoke`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokePreview {
    /// The name asked for.
    pub name: String,
    /// Whether the name is already revoked (the real call would be `Unchanged`); with it, the line.
    pub revoked: Option<String>,
    /// The public key the revoke would end, when it is live.
    pub public_key_hex: Option<String>,
    /// The principal it names, when live.
    pub principal_id: Option<String>,
    /// The seat, when the key is a seat.
    pub seat_id: Option<String>,
}

/// Validate the request shape (`seatauth.py:905-912`): a boolean `dry_run` and a label, not the caller's
/// own name (`revoke_self`).
fn check_request(request: &Map<String, Value>, caller: &Context) -> Result<(String, bool), StoreError> {
    let dry_run = match request.get("dry_run") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(StoreError::new(code::INVALID_DRY_RUN, "dry_run must be boolean")),
    };
    let name = request.get("name").and_then(Value::as_str).unwrap_or("");
    if !valid_label(name) {
        return Err(StoreError::new(code::INVALID_NAME, "name must be a label"));
    }
    if caller.name.as_deref() == Some(name) {
        return Err(StoreError::new(
            code::REVOKE_SELF,
            "a key cannot revoke itself; another holder of identity.revoke can",
        ));
    }
    Ok((name.to_owned(), dry_run))
}

/// Preview a revocation: name what it would end, write nothing (`_preview_revoke`, `seatauth.py:428-447`).
///
/// Runs in a read transaction under the `identity.revoke` grant the real call needs, exactly as gen3 does.
pub fn preview<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
) -> Result<RevokePreview, StoreError> {
    let (name, _) = check_request(request, caller)?;
    let project = caller.project_id.clone();
    let repo = caller.repo_id.clone();
    let mut result = None;
    store.driver.execute_in_tx(&mut |tx| {
        write::authorize(tx, caller, VERB)?;
        result = Some(read_preview(tx, caller, &project, repo.as_deref(), &name)?);
        Ok(())
    })?;
    result.ok_or_else(|| StoreError::bare(code::STORAGE_IO))
}

fn read_preview(
    tx: &mut dyn Tx,
    caller: &Context,
    project: &str,
    repo: Option<&str>,
    name: &str,
) -> Result<RevokePreview, StoreError> {
    let Some(row) = live_key(tx, project, repo, name)? else {
        if is_revoked(tx, project, repo, name)? {
            return Ok(RevokePreview {
                name: name.to_owned(),
                revoked: Some(unchanged_line(name)),
                public_key_hex: None,
                principal_id: None,
                seat_id: None,
            });
        }
        return Err(unknown_name());
    };
    let public = col0(&row).unwrap_or_default();
    let principal = row.get(1).and_then(Sql::as_text).unwrap_or("");
    if is_self(caller, &public, principal) {
        return Err(revoke_self());
    }
    require_effect_scope(tx, project, principal, repo)?;
    Ok(RevokePreview {
        name: name.to_owned(),
        revoked: None,
        public_key_hex: Some(public),
        principal_id: Some(principal.to_owned()),
        seat_id: row.get(2).and_then(Sql::as_text).map(str::to_owned),
    })
}

/// Read a live target's key, principal, and sorted active session IDs before taking the shared session gate.
/// `None` means already revoked in this snapshot, a final read-only result; an unknown name is an error.
pub fn target_sessions<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
) -> Result<Option<RevokeTarget>, StoreError> {
    let (name, dry_run) = check_request(request, caller)?;
    refuse_dry_run(dry_run)?;
    let project = caller.project_id.clone();
    let repo = caller.repo_id.clone();
    let mut target = None;
    store.driver.execute_in_tx(&mut |tx| {
        write::authorize(tx, caller, VERB)?;
        let Some(row) = live_key(tx, &project, repo.as_deref(), &name)? else {
            return if is_revoked(tx, &project, repo.as_deref(), &name)? {
                Ok(())
            } else {
                Err(unknown_name())
            };
        };
        let public_key_hex = col0(&row).unwrap_or_default();
        let principal_id = row.get(1).and_then(Sql::as_text).unwrap_or("").to_owned();
        if is_self(caller, &public_key_hex, &principal_id) {
            return Err(revoke_self());
        }
        require_effect_scope(tx, &project, &principal_id, repo.as_deref())?;
        let sessions = active_sessions(tx, &project, &principal_id)?;
        target = Some(RevokeTarget { public_key_hex, principal_id, sessions });
        Ok(())
    })?;
    Ok(target)
}

fn refuse_dry_run(dry_run: bool) -> Result<(), StoreError> {
    if dry_run {
        return Err(StoreError::new(code::INVALID_INPUT, "dry_run is answered by preview, not revoke; call preview for a dry run"));
    }
    Ok(())
}

/// Run `identity.revoke` at the store layer (`seatauth.py:913-939`). Dispatch uses [`revoke_gated`].
pub fn revoke<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
    limits: &Limits,
) -> Result<Revoked, StoreError> {
    revoke_inner(store, caller, request, limits, None)
}

/// Run `identity.revoke` under the session gate, checking that the live target still matches and every
/// active session is gated before mutating. See [`REVALIDATE_RETRY`].
pub fn revoke_gated<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
    limits: &Limits,
    expected: &RevokeTarget,
) -> Result<Revoked, StoreError> {
    revoke_inner(store, caller, request, limits, Some(expected))
}

fn revoke_inner<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    request: &Map<String, Value>,
    limits: &Limits,
    expected: Option<&RevokeTarget>,
) -> Result<Revoked, StoreError> {
    let (name, dry_run) = check_request(request, caller)?;
    // gen3 routes a dry_run to `_preview_revoke`; a caller reaching the real write with it is a bug.
    refuse_dry_run(dry_run)?;
    let project = caller.project_id.clone();
    let repo = caller.repo_id.clone();
    let mut payload = Map::new();
    payload.insert("name".to_owned(), Value::String(name.clone()));
    let mut mutate = |tx: &mut dyn Tx| -> Result<Value, StoreError> {
        let Some(row) = live_key(tx, &project, repo.as_deref(), &name)? else {
            if is_revoked(tx, &project, repo.as_deref(), &name)? {
                return Err(StoreError::bare(ALREADY_REVOKED));
            }
            return Err(unknown_name());
        };
        let public = col0(&row).unwrap_or_default();
        let principal = row.get(1).and_then(Sql::as_text).unwrap_or("").to_owned();
        if is_self(caller, &public, &principal) {
            return Err(revoke_self());
        }
        if let Some(exp) = expected {
            if public != exp.public_key_hex || principal != exp.principal_id {
                return Err(StoreError::bare(REVALIDATE_RETRY));
            }
            let current = active_sessions(tx, &project, &principal)?;
            if current.iter().any(|sid| exp.sessions.binary_search(sid).is_err()) {
                return Err(StoreError::bare(REVALIDATE_RETRY));
            }
        }
        require_effect_scope(tx, &project, &principal, repo.as_deref())?;
        tx.execute(
            "UPDATE identity_keys SET revoked=1 WHERE public_key_hex=? AND revoked=0",
            &[Sql::Text(public)],
        )?;
        for (table, column) in [
            ("sessions", "state='REVOKED'"),
            ("seat_incarnations", "state='REVOKED'"),
        ] {
            tx.execute(
                &format!(
                    "UPDATE {table} SET {column} WHERE project_id=? AND principal_id=? AND state='ACTIVE'"
                ),
                &[Sql::Text(project.clone()), Sql::Text(principal.clone())],
            )?;
        }
        tx.execute(
            "UPDATE grants SET revoked=1 WHERE principal_id=? AND project_id=? AND revoked=0",
            &[Sql::Text(principal), Sql::Text(project.clone())],
        )?;
        let mut result = Map::new();
        result.insert("name".to_owned(), Value::String(name.clone()));
        result.insert("revoked".to_owned(), Value::Bool(true));
        Ok(Value::Object(result))
    };
    let key = format!("revoke:{}", model::fresh_id()?);
    match write::apply_operation(store, caller, NAMESPACE, &key, VERB, &payload, limits, None, &mut mutate) {
        Ok(receipt) => Ok(Revoked::Committed(Box::new(receipt))),
        Err(err) if err.code == ALREADY_REVOKED => Ok(Revoked::Unchanged(unchanged_line(&name))),
        Err(err) => Err(err),
    }
}

/// Revocation updates every ACTIVE session and incarnation and every live grant for the principal in
/// the project (the UPDATEs carry the same filters). A session's scope is evidenced by its keys, and an
/// incarnation's by its sessions' keys. Each row the revoke CHANGES needs a binding in exactly the
/// caller's scope and none in another (a conflicting binding refuses, retired or not); live keys and
/// grants outside the caller's exact scope refuse. A row already revoked is not touched, so it is not
/// judged unless it binds a row that is: gen3's `session.open` leaves every relaunch's old session
/// REVOKED with no key naming it (`seatauth.py` session_open), and judging those would refuse the
/// revoke of any seat that ever relaunched. A missing repository is its own scope, not a wildcard.
fn require_effect_scope(
    tx: &mut dyn Tx,
    project: &str,
    principal: &str,
    repo: Option<&str>,
) -> Result<(), StoreError> {
    let outside = tx.query_one(
        "WITH target(project_id, principal_id, repo_id) AS (VALUES (?, ?, ?)) \
         SELECT 1 WHERE EXISTS ( \
             SELECT 1 FROM identity_keys k JOIN target t USING (project_id, principal_id) \
             WHERE k.revoked=0 AND k.repo_id IS NOT t.repo_id \
         ) OR EXISTS ( \
             SELECT 1 FROM grants g JOIN target t USING (project_id, principal_id) \
             WHERE g.revoked=0 AND g.repo_id IS NOT t.repo_id \
         ) OR EXISTS ( \
             SELECT 1 FROM sessions s JOIN target t USING (project_id, principal_id) \
             WHERE s.state='ACTIVE' AND ( \
                 NOT EXISTS (SELECT 1 FROM identity_keys k WHERE k.project_id=s.project_id \
                     AND k.session_id=s.session_id AND k.principal_id=s.principal_id AND k.repo_id IS t.repo_id) \
                 OR EXISTS (SELECT 1 FROM identity_keys k WHERE k.project_id=s.project_id \
                     AND k.session_id=s.session_id AND k.repo_id IS NOT t.repo_id)) \
         ) OR EXISTS ( \
             SELECT 1 FROM seat_incarnations i JOIN target t USING (project_id, principal_id) \
             WHERE i.state='ACTIVE' AND ( \
                 NOT EXISTS (SELECT 1 FROM sessions s JOIN identity_keys k ON k.project_id=s.project_id \
                     AND k.session_id=s.session_id AND k.principal_id=s.principal_id \
                     WHERE s.project_id=i.project_id AND s.principal_id=i.principal_id \
                     AND s.incarnation_id=i.incarnation_id AND k.repo_id IS t.repo_id) \
                 OR EXISTS (SELECT 1 FROM sessions s JOIN identity_keys k ON k.project_id=s.project_id \
                     AND k.session_id=s.session_id \
                     WHERE s.project_id=i.project_id AND s.incarnation_id=i.incarnation_id \
                     AND k.repo_id IS NOT t.repo_id)) \
         )",
        &[Sql::Text(project.to_owned()), Sql::Text(principal.to_owned()), repo_bind(repo)],
    )?;
    if outside.is_some() {
        return Err(StoreError::new(
            code::AUTH_DENIED,
            "identity.revoke: the full revocation is not confined to the caller's scope",
        ));
    }
    Ok(())
}

fn active_sessions(tx: &mut dyn Tx, project: &str, principal: &str) -> Result<Vec<String>, StoreError> {
    let rows = tx.query_all(
        "SELECT session_id FROM sessions WHERE project_id=? AND principal_id=? AND state='ACTIVE' ORDER BY session_id",
        &[Sql::Text(project.to_owned()), Sql::Text(principal.to_owned())],
    )?;
    let mut out: Vec<String> = rows.into_iter().filter_map(|r| col0(&r)).collect();
    out.sort();
    out.dedup();
    Ok(out)
}

fn is_self(caller: &Context, public: &str, principal: &str) -> bool {
    principal == caller.principal_id || caller.public_key_hex.as_deref() == Some(public)
}

fn revoke_self() -> StoreError {
    StoreError::new(
        code::REVOKE_SELF,
        "a key cannot revoke itself; another holder of identity.revoke can",
    )
}

/// The caller's repository as a bind: `repo_id IS ?`, so a NULL repository is its own scope, never a wildcard (the
/// grant read's rule, `identities_from_store`; `grant.rs` and `reconcile.rs` target the same way).
fn repo_bind(repo: Option<&str>) -> Sql {
    repo.map_or(Sql::Null, |r| Sql::Text(r.to_owned()))
}

/// The live (unrevoked) key's `public_key_hex, principal_id, seat_id`, or `None`.
/// A caller may only target identities in its own repository; a project-wide (NULL) caller only project-wide ones.
fn live_key(tx: &mut dyn Tx, project: &str, repo: Option<&str>, name: &str) -> Result<Option<super::Row>, StoreError> {
    tx.query_one(
        "SELECT public_key_hex,principal_id,seat_id FROM identity_keys \
         WHERE project_id=? AND repo_id IS ? AND label=? AND revoked=0",
        &[Sql::Text(project.to_owned()), repo_bind(repo), Sql::Text(name.to_owned())],
    )
}

fn is_revoked(tx: &mut dyn Tx, project: &str, repo: Option<&str>, name: &str) -> Result<bool, StoreError> {
    let row = tx.query_one(
        "SELECT 1 FROM identity_keys WHERE project_id=? AND repo_id IS ? AND label=? AND revoked=1",
        &[Sql::Text(project.to_owned()), repo_bind(repo), Sql::Text(name.to_owned())],
    )?;
    Ok(row.is_some())
}

fn col0(row: &super::Row) -> Option<String> {
    row.first().and_then(Sql::as_text).map(str::to_owned)
}

fn unknown_name() -> StoreError {
    StoreError::new(code::UNKNOWN_NAME, "no identity of that name in this project")
}

pub(crate) fn unchanged_line(name: &str) -> String {
    format!("identity {name}: already revoked: nothing was written and nobody was told")
}
