//! The store holds one live key per name (`identity_labels`). Until the old key ends, the new one's label carries [`SUFFIX`]: no
//! name has a space, and whoever reads the identities reads the seat's own name for both.

use serde_json::{json, Map, Value};

use super::driver::{Driver, Sql, Tx};
use super::model::{self, Limits};
use super::open::Opened;
use super::write::{self, Context};
use super::{code, StoreError};

/// What the label of a new key ends with while the old one still passes.
pub const SUFFIX: &str = " (new key)";
const VERB: &str = "identity.add";

/// The live keys of one seat's principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys { pub old: String, pub new: Option<String>, pub principal_id: String, pub session_id: String }

/// One committed step of a renewal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The new key passes beside the old one.
    Begin,
    /// The new key is ended and the old one stands, as before [`Step::Begin`].
    Abandon,
    /// The old key is ended and the new one has the name.
    Finish,
}

/// The keys of `seat` in the caller's project and repository, for a caller that may renew them. Another live key of the same
/// principal refuses: which of them is meant to pass is not known here.
pub fn look<D: Driver>(store: &mut Opened<D>, caller: &Context, seat: &str) -> Result<Keys, StoreError> {
    let mut keys = None;
    store.driver.execute_in_tx(&mut |tx| {
        write::authorize(tx, caller, VERB)?;
        keys = Some(read(tx, caller, seat)?);
        Ok(())
    })?;
    keys.ok_or_else(|| StoreError::bare(code::STORAGE_IO))
}

fn read(tx: &mut dyn Tx, caller: &Context, seat: &str) -> Result<Keys, StoreError> {
    let rows = tx.query_all(
        "SELECT k.public_key_hex,k.label,k.principal_id,k.session_id FROM identity_keys k JOIN identity_keys seat \
         ON k.project_id=seat.project_id AND k.repo_id IS seat.repo_id AND k.principal_id=seat.principal_id \
         WHERE seat.project_id=? AND seat.repo_id IS ? AND seat.label=? AND seat.revoked=0 AND seat.seat_id IS NOT NULL \
         AND k.revoked=0 ORDER BY k.label",
        &[Sql::Text(caller.project_id.clone()), caller.repo_id.clone().map_or(Sql::Null, Sql::Text), Sql::Text(seat.to_owned())],
    )?;
    let text = |row: &super::Row, at: usize| row.get(at).and_then(Sql::as_text).unwrap_or_default().to_owned();
    let Some(old) = rows.iter().find(|row| text(row, 1) == seat) else {
        return Err(StoreError::new(code::UNKNOWN_NAME, format!("no seat of the name {seat} is enrolled in this project")));
    };
    let (new, others): (Vec<_>, Vec<_>) = rows.iter().filter(|row| text(row, 1) != seat).partition(|row| text(row, 1) == format!("{seat}{SUFFIX}"));
    if !others.is_empty() {
        let names: Vec<String> = others.iter().map(|row| text(row, 1)).collect();
        return Err(StoreError::new(code::KEY_TAKEN, format!("the same identity has another live key, under the name {}; end that one first or renew it", names.join(", "))));
    }
    Ok(Keys { old: text(old, 0), new: new.first().map(|row| text(row, 0)), principal_id: text(old, 2), session_id: text(old, 3) })
}

/// Take one step from `old` to `new`. [`Step::Begin`] and [`Step::Finish`] go only from the keys the step before left, so a rename, a
/// revoke or a second renewal in between stops them; [`Step::Abandon`] of a key that never got in changes nothing.
pub fn take<D: Driver>(store: &mut Opened<D>, caller: &Context, seat: &str, old: &str, new: &str, step: Step, limits: &Limits) -> Result<(), StoreError> {
    let payload: Map<String, Value> = [("seat", json!(seat)), ("old", json!(old)), ("new", json!(new)), ("step", json!(format!("{step:?}")))]
        .into_iter().map(|(key, value)| (key.to_owned(), value)).collect();
    let word = |text: &str| Sql::Text(text.to_owned());
    let mut mutate = |tx: &mut dyn Tx| {
        if step != Step::Abandon {
            let now = read(tx, caller, seat)?;
            if now.old != old || now.new.as_deref() != (step == Step::Finish).then_some(new) {
                return Err(StoreError::new(code::KEY_TAKEN, format!("the keys of {seat} changed while this ran")));
            }
        }
        // Abandon also runs after a failed Begin, without the read above. Scope the write itself.
        let end = |tx: &mut dyn Tx, key: &str, label: &str| tx.execute(
            "UPDATE identity_keys SET revoked=1 WHERE public_key_hex=? AND label=? AND project_id=? AND repo_id IS ? AND revoked=0",
            &[word(key), word(label), word(&caller.project_id), caller.repo_id.clone().map_or(Sql::Null, Sql::Text)],
        );
        let did = match step {
            Step::Begin => tx.execute(
                "INSERT INTO identity_keys SELECT ?,label||?,project_id,repo_id,principal_id,session_id,seat_id,0 FROM identity_keys \
                 WHERE public_key_hex=? AND revoked=0", &[word(new), word(SUFFIX), word(old)])?,
            Step::Abandon => end(tx, new, &format!("{seat}{SUFFIX}"))?.max(1),
            Step::Finish => end(tx, old, seat)?
                .min(tx.execute("UPDATE identity_keys SET label=? WHERE public_key_hex=? AND revoked=0", &[word(seat), word(new)])?),
        };
        if did == 1 { Ok(json!({"seat": seat})) } else { Err(StoreError::bare(code::AUTH_DENIED)) }
    };
    write::apply_operation(store, caller, "fleetd.identity.renew/1", &format!("renew:{}", model::fresh_id()?), VERB, &payload, limits, None, &mut mutate).map(|_| ())
}
