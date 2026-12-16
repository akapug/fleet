//! `identity.rename`: relabel ONE enrolled identity in the store (`seatauth.rename_identity`, gen3
//! `seatauth.py:461-479` at b32d936506ad), the store half of `fleet seat rename`'s chat step.
//!
//! The identity's principal, seat and session roots stay; only `identity_keys.label` moves. gen3's chat rename
//! journals its by-name projections first and calls this, so "the committed label alone decides crash recovery
//! direction": a rename that stopped after this step is finished by re-running the verb, which reads the label and
//! says `chat: already renamed`.
//!
//! Two checks gen3 makes are here, both before any row moves: a live label in the same project that already reads
//! the new name is `NAME_TAKEN`, and the row updated must be exactly the caller's own key/principal/project/repo/seat
//! (the UPDATE's whole WHERE). After the commit the store's own read must show the new label, else
//! `STALE_RENAME_KEY` — a rename that did not reach the read every caller is proved against is a failure, never a
//! success.
//!
//! THIS IS THE STORE'S OWN WRITE, NOT CHAT'S. It writes `identity_keys` inside the writer's one transaction, under
//! the same authorizer narrowing as every other identity verb (`write_scope` already lists `identity.rename`). What
//! gen3's chat rename does BESIDES the label — the roster row, `.dm-redirect`, `renames.jsonl`, the chat files keyed
//! by the name — is duty 9's (`fleetd-chat`'s `roster::rename` and `chat.rename`); the composing verb calls both
//! through its seams.

use serde_json::{json, Map, Value};

use super::code;
use super::driver::{Driver, Sql};
use super::model::Limits;
use super::open::Opened;
use super::write::{self, Context};
use super::StoreError;

/// gen3's namespace for a relabel (`seatauth.NAMESPACE`, shared with `identity.add`).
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

/// Relabel the identity `context.public_key_hex` proves (`seatauth.rename_identity`, `seatauth.py:461-479`).
///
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
    // The committed label alone decides direction: the store's own read must already answer the new name
    // (`seatauth.py:477-478`).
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

/// Who is enrolled under a key, and every live identity in the project, read for the rename's plan before any
/// write (`Store.identities()`, `storage.py:822-871`, narrowed to the three fields a rename judges by).
///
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
