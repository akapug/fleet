
use serde_json::{json, Map, Value};

use super::code;
use super::driver::{Driver, Sql};
use super::model::Limits;
use super::open::Opened;
use super::write::{self, Context};
use super::StoreError;

pub const NAMESPACE: &str = "fleetd.identity/1";

/// The verb.
pub const VERB: &str = "identity.rename";

/// What a relabel committed.
#[derive(Debug, Clone, PartialEq)]
pub struct Renamed {
    /// The new label.
    pub name: String,
    /// The seat id the identity keeps.
    pub seat_id: Option<String>,
    /// The session it keeps.
    pub session_id: String,
}

/// `key` is the operation's idempotency key: a retry with the same key and `new` answers the first receipt, and a
/// different `new` under the same key is `PAYLOAD_CONFLICT` from the writer.
pub fn rename<D: Driver>(
    store: &mut Opened<D>,
    context: &Context,
    new: &str,
    key: &str,
    limits: &Limits,
) -> Result<Renamed, StoreError> {
    if !crate::identity::valid_label(new) {
        return Err(StoreError::new(code::INVALID_NAME, "new name must be a plain label"));
    }
    let public = context
        .public_key_hex
        .as_deref()
        .ok_or_else(|| StoreError::new(code::INVALID_INPUT, "identity.rename needs the caller's own proved key"))?;
    let mut payload = Map::new();
    payload.insert("new".to_owned(), Value::String(new.to_owned()));
    let seat_id = context.seat_id.clone();
    let session_id = context.session_id.clone();
    let mut mutate = |tx: &mut dyn super::driver::Tx| -> Result<Value, StoreError> {
        // A live label in this project, on another key, already reading `new`: another seat is named it.
        let found = tx.query_all(
            "SELECT label FROM identity_keys WHERE project_id=? AND revoked=0 AND public_key_hex<>?",
            &[
                Sql::Text(context.project_id.clone()),
                Sql::Text(public.to_owned()),
            ],
        )?;
        if found.iter().any(|row| {
            row.first()
                .and_then(Sql::as_text)
                .is_some_and(|label| label.to_lowercase() == new.to_lowercase())
        }) {
            return Err(StoreError::bare(code::NAME_TAKEN));
        }
        // Refuse mid-renewal (or multi-key) renames: another live key for this principal in scope, or a
        // target row still carrying the in-flight renewal suffix, would leave one key stranded under the old name.
        let live_rows = tx.query_all(
            "SELECT public_key_hex, label FROM identity_keys \
             WHERE project_id=? AND repo_id IS ? AND principal_id=? AND revoked=0",
            &[
                Sql::Text(context.project_id.clone()),
                context.repo_id.clone().map(Sql::Text).unwrap_or(Sql::Null),
                Sql::Text(context.principal_id.clone()),
            ],
        )?;
        if live_rows.iter().any(|row| {
            let key_hex = row.first().and_then(Sql::as_text).unwrap_or("");
            let label = row.get(1).and_then(Sql::as_text).unwrap_or("");
            !key_hex.eq_ignore_ascii_case(public) || label.ends_with(super::renew::SUFFIX)
        }) {
            return Err(StoreError::new(
                code::KEY_TAKEN,
                "a key renewal or another live key is active for this identity; finish or end it before renaming",
            ));
        }
        let updated = tx.execute(
            "UPDATE identity_keys SET label=? WHERE public_key_hex=? AND principal_id=? AND project_id=? AND repo_id IS ? AND seat_id IS ?",
            &[
                Sql::Text(new.to_owned()),
                Sql::Text(public.to_owned()),
                Sql::Text(context.principal_id.clone()),
                Sql::Text(context.project_id.clone()),
                context.repo_id.clone().map(Sql::Text).unwrap_or(Sql::Null),
                seat_id.clone().map(Sql::Text).unwrap_or(Sql::Null),
            ],
        )?;
        if updated != 1 {
            return Err(StoreError::bare(code::AUTH_DENIED));
        }
        Ok(json!({"name": new, "seat_id": seat_id, "session_id": session_id}))
    };
    let receipt = write::apply_operation(
        store,
        context,
        NAMESPACE,
        &format!("rename:{key}"),
        VERB,
        &payload,
        limits,
        None,
        &mut mutate,
    )?;
    let read = store.identities()?;
    let current = read.iter().find(|row| {
        row.first().and_then(Sql::as_text).map(|k| k.eq_ignore_ascii_case(public)) == Some(true)
    });
    let label = current
        .and_then(|row| row.get(1).and_then(Sql::as_text))
        .map(str::to_owned);
    if label.as_deref() != Some(new) {
        return Err(StoreError::bare(code::STALE_RENAME_KEY));
    }
    let _ = receipt;
    Ok(Renamed {
        name: new.to_owned(),
        seat_id: context.seat_id.clone(),
        session_id: context.session_id.clone(),
    })
}

/// An identity store that is not there is `Ok(None)`: a front with no store has nobody enrolled, and the plan then
/// says so rather than reading it as an error. One that exists but will not open is `Err`: an unread store is
/// UNKNOWN, never "nobody".
pub fn enrolled(root: &std::path::Path, limits: &Limits) -> Result<Option<(String, Vec<EnrolledRow>)>, StoreError> {
    if !root.exists() {
        return Ok(None);
    }
    // The opening the process already holds (the front's), never a second one: that would be WRITER_LOCKED.
    let _ = limits;
    let shared = super::shared::at(root)?;
    let (domain, rows) = shared.read(|store| Ok((store.opening.domain_id.clone(), store.identities()?)))?;
    let rows = rows
        .into_iter()
        .filter_map(|row| {
            let key = row.first().and_then(Sql::as_text)?.to_owned();
            let label = row.get(1).and_then(Sql::as_text).unwrap_or("").to_owned();
            let project = row.get(2).and_then(Sql::as_text).unwrap_or("").to_owned();
            Some(EnrolledRow { public_key_hex: key, label, project_id: project })
        })
        .collect();
    Ok(Some((domain, rows)))
}

/// One live enrolled identity, as the plan reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrolledRow {
    pub public_key_hex: String,
    pub label: String,
    pub project_id: String,
}
