//! The model that gave an outcome, stamped into its row while it is posted: `{model, family, source}`, source being
//! `transcript` or `seat-record` ([`fleetd_seats::facts::model_stamp`]). The meld door writes it into the row the seat then
//! signs, and the commit takes only what fleetd reads itself at that moment, so the family of an agreement stays what it was
//! when it was given: a seat relaunched on another model afterwards changes nothing. A row with no stamp
//! names no family.

use crate::meld::block as meldblock;
use crate::render::Row;
use crate::store::ChatStore;
use serde_json::{Map, Value};

pub(crate) const FIELD: &str = "ran_model";
const KEYS: [&str; 3] = ["family", "model", "source"];

fn now(store: &ChatStore, seat: &str) -> Value {
    use fleetd_seats::record::record_read;
    let root = store.settings_root();
    // An unreadable record is UNKNOWN: no older copy stands in for it.
    let record = match record_read(&store.global_dir, seat) {
        Ok(None) if root != store.global_dir => record_read(root, seat).ok().flatten(),
        read => read.ok().flatten(),
    };
    fleetd_seats::facts::model_stamp(root, record.as_ref())
}

/// The stamp a row the meld door seals owes: one for an outcome, none for any other words.
pub fn owed(store: &ChatStore, seat: &str, text: &str) -> Option<Value> {
    meldblock::reported_outcome(text).map(|_| now(store, seat))
}

/// Why a commit carrying `field` may not stand: a stamp is fleetd's own reading at this moment, on an outcome's row.
pub(crate) fn commit_check(store: &ChatStore, seat: &str, text: &str, field: &Value) -> Option<String> {
    (owed(store, seat, text).as_ref() != Some(field)).then(|| {
        "chat.post: the model named on an outcome is not the one fleetd reads for this seat now; nothing was written, say it again".to_owned()
    })
}

/// A row's stamp, when it has one of the shape this module writes.
pub(crate) fn of(row: &Row) -> Option<&Map<String, Value>> {
    let stamp = row.get(FIELD)?.as_object()?;
    (stamp.len() == KEYS.len() && KEYS.iter().all(|k| stamp.get(*k).is_some_and(|v| v.is_null() || v.is_string()))).then_some(stamp)
}
