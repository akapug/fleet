//! Atomic issue body for Row 33. Kept offline until permanent retirement and old-reader proof.

use fleetd_infra::crypto;
use serde_json::{Map, Value, json};

use super::driver::{Driver, Sql, Tx};
use super::model::{self, Limits};
use super::open::Opened;
use super::write::{self, Context, Enrolment, Receipt};
use super::{StoreError, code};

pub const ISSUE: &str = "identity.scope.issue";
pub const RETIRE: &str = "identity.scope.retire";
const NAMESPACE: &str = "fleetd.identity.scope.issue/1";
const RETIRE_NAMESPACE: &str = "fleetd.identity.scope.retire/1";

fn denied() -> StoreError {
    StoreError::new(code::AUTH_DENIED, "scope issue needs the estate administrator's own proved key")
}

fn exact_admin(tx: &mut dyn Tx, caller: &Context, admin_public: Option<&str>) -> Result<(), StoreError> {
    let Some(public) = admin_public.filter(|p| Some(*p) == caller.public_key_hex.as_deref()) else {
        return Err(denied());
    };
    if caller.seat_id.is_some() || caller.incarnation_id.is_some() {
        return Err(denied());
    }
    let proved = tx.query_one(
        "SELECT 1 FROM identity_keys k JOIN sessions s \
         ON s.project_id=k.project_id AND s.session_id=k.session_id AND s.principal_id=k.principal_id \
         WHERE k.public_key_hex=? AND k.principal_id=? AND k.project_id=? AND k.repo_id IS ? \
         AND k.session_id=? AND k.revoked=0 AND k.seat_id IS NULL \
         AND s.incarnation_id IS NULL AND s.state='ACTIVE'",
        &[
            Sql::Text(public.to_owned()),
            Sql::Text(caller.principal_id.clone()),
            Sql::Text(caller.project_id.clone()),
            caller.repo_id.clone().map_or(Sql::Null, Sql::Text),
            Sql::Text(caller.session_id.clone()),
        ],
    )?;
    if proved.is_none() {
        return Err(denied());
    }
    write::authorize(tx, caller, "settings.set")
}

fn required<'a>(request: &'a Map<String, Value>, field: &str) -> Result<&'a str, StoreError> {
    request
        .get(field)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| StoreError::new(code::INVALID_INPUT, format!("scope issue needs {field}")))
}

fn key<'a>(request: &'a Map<String, Value>, field: &str) -> Result<&'a str, StoreError> {
    let text = required(request, field)?;
    let valid = crypto::hex_decode_lower(text)
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .is_some_and(|public| crypto::valid_public_key(&public));
    if !valid {
        return Err(StoreError::new(code::INVALID_KEY, "scope issue needs two valid public signing keys"));
    }
    Ok(text)
}

/// No private bytes, caller-supplied grants, or existing target scope enter this transaction.
pub(crate) fn issue<D: Driver>(
    store: &mut Opened<D>,
    caller: &Context,
    admin_public: Option<&str>,
    request: &Map<String, Value>,
    limits: &Limits,
) -> Result<Receipt, StoreError> {
    if request.keys().any(|k| !matches!(k.as_str(), "op" | "name" | "public_key" | "revoker_name" | "revoker_public_key" | "idempotency_key")) {
        return Err(StoreError::new(code::INVALID_INPUT, "unexpected scope issue field"));
    }
    let name = required(request, "name")?;
    let revoker = required(request, "revoker_name")?;
    if !crate::identity::valid_label(name) || !crate::identity::valid_label(revoker) || name.eq_ignore_ascii_case(revoker) {
        return Err(StoreError::new(code::INVALID_NAME, "scope issue needs two distinct plain labels"));
    }
    // The enrolled seat label must also be legal in a signed land intent (custody.rs::is_name).
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return Err(StoreError::new(code::INVALID_NAME, "the scoped seat name is not a land seat label"));
    }
    let seat_key = key(request, "public_key")?;
    let revoker_key = key(request, "revoker_public_key")?;
    if seat_key == revoker_key {
        return Err(StoreError::new(code::INVALID_KEY, "the scoped seat and revoker need separate keys"));
    }
    let retry = required(request, "idempotency_key")?;
    let payload = Map::from_iter([
        ("name".to_owned(), json!(name)),
        ("public_key".to_owned(), json!(seat_key)),
        ("revoker_name".to_owned(), json!(revoker)),
        ("revoker_public_key".to_owned(), json!(revoker_key)),
    ]);
    let mut check = |tx: &mut dyn Tx| exact_admin(tx, caller, admin_public);
    let mut create = |tx: &mut dyn Tx| {
        let team = write::team_of(tx, caller)?;
        let project_id = format!("{}{}", super::ISSUED_PROJECT_PREFIX, model::fresh_id()?);
        let repo_id = model::fresh_id()?;
        let mut target = caller.clone();
        target.project_id = project_id.clone();
        target.repo_id = Some(repo_id.clone());
        tx.execute("INSERT INTO projects VALUES (?,?)", &[Sql::Text(project_id.clone()), Sql::Text(team)])?;
        tx.execute("INSERT INTO repos VALUES (?,?)", &[Sql::Text(project_id.clone()), Sql::Text(repo_id.clone())])?;
        // Create custody first; transaction rollback still covers it when the seat write fails.
        let revoker = write::enrol(tx, &target, &Enrolment {
            kind: "human", name: revoker, public_key: revoker_key,
            wanted: &["identity.revoke".to_owned()], role: None,
        })?;
        let seat = write::enrol(tx, &target, &Enrolment {
            kind: "seat", name, public_key: seat_key,
            // Land custody uses the identity catalogue's events.append capability.
            wanted: &["session.open".to_owned(), "events.append".to_owned()], role: None,
        })?;
        Ok(json!({"project_id": project_id, "repo_id": repo_id, "seat": seat, "revoker": revoker}))
    };
    write::apply_scope_issue(store, caller, NAMESPACE, retry, &payload, limits, &mut check, &mut create)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RetireTarget {
    project: String,
    repo: String,
    pub(crate) sessions: Vec<String>,
}

fn unavailable() -> StoreError {
    StoreError::new(code::AUTH_DENIED, "retire requires an exact, exclusive scope from a committed issuance")
}

fn retirement_fields(request: &Map<String, Value>, limits: &Limits) -> Result<(String, String, String), StoreError> {
    if request.keys().any(|k| !matches!(k.as_str(), "op" | "issue_project" | "issue_op" | "idempotency_key")) {
        return Err(StoreError::new(code::INVALID_INPUT, "unexpected scope retire field"));
    }
    let project = required(request, "issue_project")?;
    let op = required(request, "issue_op")?;
    let key = required(request, "idempotency_key")?;
    for id in [project, op, key] {
        model::check_id(id, limits)?;
    }
    Ok((project.to_owned(), op.to_owned(), key.to_owned()))
}

fn resolve_retirement(
    tx: &mut dyn Tx,
    caller: &Context,
    issue_project: &str,
    issue_op: &str,
    limits: &Limits,
) -> Result<RetireTarget, StoreError> {
    // The issue is a primary-key receipt lookup. Neither cwd nor the reserved namespace prefix
    // can identify a scope to revoke; the exact issued pair lives in the accepted result.
    let recorded = tx.query_one(
        "SELECT r.encoded_receipt,o.payload_hash,o.principal_id,o.repo_id FROM operations o \
         JOIN receipts r USING(project_id,op_id) WHERE o.project_id=? AND o.op_id=? \
         AND o.verb=? AND o.key_namespace=?",
        &[Sql::Text(issue_project.to_owned()), Sql::Text(issue_op.to_owned()), Sql::Text(ISSUE.to_owned()), Sql::Text(NAMESPACE.to_owned())],
    )?.ok_or_else(unavailable)?;
    let bytes = recorded.first().and_then(Sql::as_blob).filter(|b| b.len() <= limits.max_receipt_bytes).ok_or_else(unavailable)?;
    let receipt: Value = serde_json::from_slice(bytes).map_err(|_| unavailable())?;
    if receipt["op_id"] != issue_op || receipt["project_id"] != issue_project
        || receipt["verb"] != ISSUE || receipt["namespace"] != NAMESPACE || receipt["outcome"] != "ACCEPTED"
        || receipt["payload_hash"].as_str() != recorded.get(1).and_then(Sql::as_text)
        || receipt["principal_id"].as_str() != recorded.get(2).and_then(Sql::as_text)
        || receipt["repo_id"].as_str() != recorded.get(3).and_then(Sql::as_text)
    {
        return Err(unavailable());
    }
    let project = receipt["result"]["project_id"].as_str().ok_or_else(unavailable)?.to_owned();
    let repo = receipt["result"]["repo_id"].as_str().filter(|r| !r.is_empty()).ok_or_else(unavailable)?.to_owned();
    if project == caller.project_id || !project.starts_with(super::ISSUED_PROJECT_PREFIX) {
        return Err(unavailable());
    }
    let repos = tx.query_all("SELECT repo_id FROM repos WHERE project_id=? ORDER BY repo_id LIMIT 2", &[Sql::Text(project.clone())])?;
    if repos.len() != 1 || repos[0].first().and_then(Sql::as_text) != Some(repo.as_str()) {
        return Err(unavailable());
    }
    let pair = [Sql::Text(project.clone()), Sql::Text(repo.clone())];
    // Sessions and incarnations are project-scoped in v3. Before writing either, refuse a live
    // authority in another repo (including NULL) or a session not attributable to this pair.
    if tx.query_one(
        "SELECT 1 WHERE EXISTS (SELECT 1 FROM identity_keys WHERE project_id=?1 AND repo_id IS NOT ?2 AND revoked=0) \
         OR EXISTS (SELECT 1 FROM grants WHERE project_id=?1 AND repo_id IS NOT ?2 AND revoked=0) \
         OR EXISTS (SELECT 1 FROM sessions s WHERE s.project_id=?1 AND s.state='ACTIVE' AND NOT EXISTS ( \
         SELECT 1 FROM identity_keys k WHERE k.project_id=?1 AND k.repo_id=?2 \
         AND k.session_id=s.session_id AND k.principal_id=s.principal_id)) \
         OR EXISTS (SELECT 1 FROM seat_incarnations i WHERE i.project_id=?1 AND i.state='ACTIVE' AND NOT EXISTS ( \
         SELECT 1 FROM sessions s JOIN identity_keys k ON k.project_id=s.project_id AND k.session_id=s.session_id AND k.principal_id=s.principal_id \
         WHERE s.project_id=i.project_id AND s.incarnation_id=i.incarnation_id AND s.principal_id=i.principal_id AND k.repo_id=?2))",
        &pair,
    )?.is_some() {
        return Err(unavailable());
    }
    let sessions = tx.query_all(
        "SELECT session_id FROM sessions WHERE project_id=? AND state='ACTIVE' ORDER BY session_id",
        &[Sql::Text(project.clone())],
    )?.iter().map(|r| r.first().and_then(Sql::as_text).map(str::to_owned).ok_or_else(unavailable)).collect::<Result<_, _>>()?;
    Ok(RetireTarget { project, repo, sessions })
}

pub(crate) fn plan_retire<D: Driver>(
    store: &mut Opened<D>, caller: &Context, admin_public: Option<&str>,
    request: &Map<String, Value>, limits: &Limits,
) -> Result<RetireTarget, StoreError> {
    let (issue_project, issue_op, _) = retirement_fields(request, limits)?;
    let mut target = None;
    store.driver.execute_in_tx(&mut |tx| {
        write::authorize(tx, caller, "identity.revoke")?;
        exact_admin(tx, caller, admin_public)?;
        target = Some(resolve_retirement(tx, caller, &issue_project, &issue_op, limits)?);
        Ok(())
    })?;
    target.ok_or_else(unavailable)
}

pub(crate) fn retire_gated<D: Driver>(
    store: &mut Opened<D>, caller: &Context, admin_public: Option<&str>,
    request: &Map<String, Value>, limits: &Limits, target: &RetireTarget,
) -> Result<Receipt, StoreError> {
    let (issue_project, issue_op, retry) = retirement_fields(request, limits)?;
    let payload = Map::from_iter([
        ("issue_project".to_owned(), json!(issue_project)),
        ("issue_op".to_owned(), json!(issue_op)),
    ]);
    let mut check = |tx: &mut dyn Tx| {
        exact_admin(tx, caller, admin_public)?;
        if resolve_retirement(tx, caller, &issue_project, &issue_op, limits)? != *target {
            return Err(StoreError::bare(super::revoke::REVALIDATE_RETRY));
        }
        Ok(())
    };
    let mut close = |tx: &mut dyn Tx| {
        let pair = [Sql::Text(target.project.clone()), Sql::Text(target.repo.clone())];
        let project = &pair[..1];
        tx.execute("UPDATE identity_keys SET revoked=1 WHERE project_id=? AND repo_id=? AND revoked=0", &pair)?;
        tx.execute("UPDATE grants SET revoked=1 WHERE project_id=? AND repo_id=? AND revoked=0", &pair)?;
        tx.execute("UPDATE sessions SET state='REVOKED' WHERE project_id=? AND state='ACTIVE'", project)?;
        tx.execute("UPDATE seat_incarnations SET state='REVOKED' WHERE project_id=? AND state='ACTIVE'", project)?;
        Ok(json!({"retired": true, "project_id": target.project, "repo_id": target.repo, "issue_op": issue_op}))
    };
    // The retirement receipt and its audit event are the permanent terminal record, committed
    // with the revocations. Import denial relies on the reserved issuance namespace, not a scan.
    write::apply_scope_retire(store, caller, RETIRE_NAMESPACE, &retry, &payload, limits, &mut check, &mut close)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;
    use crate::identity::store::{Sqlite, bootstrap, open};

    const ADMIN_CAPS: &[&str] = &["identity.add", "identity.revoke", "settings.set"];

    struct Root(PathBuf);
    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("identity-scope-{}", model::fresh_id().unwrap()));
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }
    }
    impl Drop for Root {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn public(fixture: u8) -> String {
        crypto::hex_encode(&crypto::ed25519_public_key(&[fixture; 32]))
    }

    fn fixture(root: &Root, limits: &Limits) -> (Opened<Sqlite>, Context, String) {
        let mut db = open(&root.0, Sqlite::new(*limits), limits).unwrap();
        let public = public(201);
        bootstrap::bootstrap(&mut db, ADMIN_CAPS, &public, "admin").unwrap();
        let row = db.driver.query_one(
            "SELECT principal_id,project_id,repo_id,session_id FROM identity_keys WHERE public_key_hex=?",
            &[Sql::Text(public.clone())],
        ).unwrap().unwrap();
        let col = |i: usize| row.get(i).unwrap().as_text().unwrap().to_owned();
        let caller = Context {
            principal_id: col(0), project_id: col(1), repo_id: Some(col(2)), session_id: col(3),
            capabilities: ADMIN_CAPS.iter().map(|s| (*s).to_owned()).collect(),
            seat_id: None, incarnation_id: None, team_id: None, name: Some("admin".to_owned()),
            public_key_hex: Some(public.clone()),
        };
        (db, caller, public)
    }

    fn request(key: &str, seat: &str, revoker: &str) -> Map<String, Value> {
        json!({"op": ISSUE, "name": "seat-node", "public_key": seat,
               "revoker_name": "seat-revoker", "revoker_public_key": revoker,
               "idempotency_key": key}).as_object().unwrap().clone()
    }

    fn count(db: &mut Opened<Sqlite>, sql: &str) -> i64 {
        db.driver.query_one(sql, &[]).unwrap().unwrap()[0].as_int().unwrap()
    }

    #[test]
    fn scope_issue_denial_atomicity_and_retry() {
        let root = Root::new();
        let limits = Limits::default();
        let (mut db, caller, admin) = fixture(&root, &limits);
        let seat = public(202);
        let revoker = public(203);
        let ask = request("scope-issue-a", &seat, &revoker);
        assert_eq!(issue(&mut db, &caller, Some(&seat), &ask, &limits).unwrap_err().code, code::AUTH_DENIED);
        let collision = request("scope-issue-collision", &admin, &revoker);
        assert_eq!(issue(&mut db, &caller, Some(&admin), &collision, &limits).unwrap_err().code, code::KEY_TAKEN);
        assert_eq!(count(&mut db, "SELECT COUNT(*) FROM projects"), 1);
        assert_eq!(count(&mut db, "SELECT COUNT(*) FROM identity_keys"), 1);
        assert_eq!(count(&mut db, "SELECT COUNT(*) FROM operations"), 0);
        let committed = issue(&mut db, &caller, Some(&admin), &ask, &limits).unwrap();
        let repeat = issue(&mut db, &caller, Some(&admin), &ask, &limits).unwrap();
        assert_eq!(committed.op_id, repeat.op_id);
        assert_eq!(committed.result, repeat.result);
        assert_eq!(count(&mut db, "SELECT COUNT(*) FROM projects"), 2);
        assert_eq!(count(&mut db, "SELECT COUNT(*) FROM identity_keys"), 3);
        let changed = request("scope-issue-a", &public(204), &revoker);
        assert_eq!(issue(&mut db, &caller, Some(&admin), &changed, &limits).unwrap_err().code, code::PAYLOAD_CONFLICT);
    }

    #[test]
    fn scope_retirement_keeps_neighbor_and_rejects_seed_after_reopen() {
        let root = Root::new();
        let limits = Limits::default();
        let (mut db, caller, admin) = fixture(&root, &limits);
        let first = issue(&mut db, &caller, Some(&admin), &request("issue-one", &public(202), &public(203)), &limits).unwrap();
        let neighbor = issue(&mut db, &caller, Some(&admin), &request("issue-two", &public(204), &public(205)), &limits).unwrap();
        let ask = json!({"op": RETIRE, "issue_project": caller.project_id, "issue_op": first.op_id,
                          "idempotency_key": "retire-one"}).as_object().unwrap().clone();
        let plan = plan_retire(&mut db, &caller, Some(&admin), &ask, &limits).unwrap();
        assert_eq!(plan.sessions.len(), 2);
        let first_retire = {
            let _gates = fleetd_infra::session_gate::enter_write_many(&root.0, &plan.sessions);
            retire_gated(&mut db, &caller, Some(&admin), &ask, &limits, &plan).unwrap()
        };
        drop(db);
        let mut db = open(&root.0, Sqlite::new(limits), &limits).unwrap();
        let plan = plan_retire(&mut db, &caller, Some(&admin), &ask, &limits).unwrap();
        assert!(plan.sessions.is_empty());
        let replay = retire_gated(&mut db, &caller, Some(&admin), &ask, &limits, &plan).unwrap();
        assert_eq!(first_retire.op_id, replay.op_id);
        let seed = json!({"name": "seat-replacement", "public_key_hex": public(206), "principal_id": "replacement",
                          "project_id": first.result["project_id"], "repo_id": first.result["repo_id"],
                          "capabilities": ["session.open"]});
        let checked = bootstrap::adopt(&mut db, &[seed]).unwrap();
        assert_eq!(checked.added, 0);
        assert_eq!(checked.refused.len(), 1);
        assert!(checked.refused[0].contains("scope-issued projects do not accept seed identities"));
        for (receipt, want) in [(&first, 0), (&neighbor, 2)] {
            let project = receipt.result["project_id"].as_str().unwrap();
            let active = db.driver.query_one(
                "SELECT COUNT(*) FROM identity_keys WHERE project_id=? AND revoked=0", &[Sql::Text(project.to_owned())],
            ).unwrap().unwrap();
            assert_eq!(active[0].as_int(), Some(want));
        }
    }

    fn exec(db: &mut Opened<Sqlite>, sql: &str, params: &[Sql]) {
        db.driver.execute_in_tx(&mut |tx| tx.execute(sql, params).map(|_| ())).unwrap();
    }

    #[test]
    fn scope_guards_refuse_seat_caller_twin_identities_moved_target_and_stale_admin() {
        let root = Root::new();
        let limits = Limits::default();
        let (mut db, caller, admin) = fixture(&root, &limits);
        // A seat-bound actor is never the estate administrator, even holding the admin's key.
        let mut seated = caller.clone();
        seated.seat_id = Some("seat-of-admin".to_owned());
        let ask = request("guards-a", &public(202), &public(203));
        assert_eq!(issue(&mut db, &seated, Some(&admin), &ask, &limits).unwrap_err().code, code::AUTH_DENIED);
        // The scoped seat and its revoker are two identities: one label or one key for both is refused.
        let mut twin_name = ask.clone();
        twin_name.insert("revoker_name".to_owned(), json!("seat-node"));
        assert_eq!(issue(&mut db, &caller, Some(&admin), &twin_name, &limits).unwrap_err().code, code::INVALID_NAME);
        let mut unlandable_name = ask.clone();
        unlandable_name.insert("name".to_owned(), json!("scope/seat"));
        assert_eq!(issue(&mut db, &caller, Some(&admin), &unlandable_name, &limits).unwrap_err().code, code::INVALID_NAME);
        let twin_key = request("guards-b", &public(202), &public(202));
        assert_eq!(issue(&mut db, &caller, Some(&admin), &twin_key, &limits).unwrap_err().code, code::INVALID_KEY);
        assert_eq!(count(&mut db, "SELECT COUNT(*) FROM operations"), 0);
        // A target whose sessions changed after planning is replanned, never retired on the stale plan.
        let issued = issue(&mut db, &caller, Some(&admin), &ask, &limits).unwrap();
        let retire = json!({"op": RETIRE, "issue_project": caller.project_id, "issue_op": issued.op_id,
                            "idempotency_key": "guards-retire"}).as_object().unwrap().clone();
        let plan = plan_retire(&mut db, &caller, Some(&admin), &retire, &limits).unwrap();
        assert_eq!(plan.sessions.len(), 2);
        exec(&mut db, "UPDATE sessions SET state='REVOKED' WHERE session_id=?", &[Sql::Text(plan.sessions[0].clone())]);
        let stale = retire_gated(&mut db, &caller, Some(&admin), &retire, &limits, &plan).unwrap_err();
        assert_eq!(stale.code, super::super::revoke::REVALIDATE_RETRY);
        // A scope that no longer holds exactly its one issued repository is not retired.
        let project = issued.result["project_id"].as_str().unwrap().to_owned();
        exec(&mut db, "INSERT INTO repos VALUES (?,?)", &[Sql::Text(project), Sql::Text("second-repo".to_owned())]);
        assert_eq!(plan_retire(&mut db, &caller, Some(&admin), &retire, &limits).unwrap_err().code, code::AUTH_DENIED);
        // The administrator's key row must itself be seatless: write::authorize binds key to session but not to
        // a seat, so only exact_admin's proved-key read refuses a key that has since been bound to a seat.
        let later = request("guards-c", &public(204), &public(205));
        exec(&mut db, "INSERT INTO seats VALUES (?,?)", &[Sql::Text(caller.project_id.clone()), Sql::Text("seat-x".to_owned())]);
        exec(&mut db, "UPDATE identity_keys SET seat_id='seat-x' WHERE public_key_hex=?", &[Sql::Text(admin.clone())]);
        assert_eq!(issue(&mut db, &caller, Some(&admin), &later, &limits).unwrap_err().code, code::AUTH_DENIED);
        // An administrator key revoked under a still-active session no longer issues.
        exec(&mut db, "UPDATE identity_keys SET seat_id=NULL, revoked=1 WHERE public_key_hex=?", &[Sql::Text(admin.clone())]);
        assert_eq!(issue(&mut db, &caller, Some(&admin), &later, &limits).unwrap_err().code, code::AUTH_DENIED);
    }
}
