
use std::path::Path;

use fleetd_infra::outside;
use serde_json::Value;

use crate::record::Row;

/// The row waits: no program hands it out.
const HELD: &str = "outside_held";

/// The guest who asked in the turn this seat, or its helper, writes from. One that cannot be told says so and counts.
pub(crate) fn asked_by(root: &Path, seat: &str, helper: Option<&str>) -> Option<String> {
    let values = crate::resident::values_arc(root);
    if !outside::reached(root, &|key| values.get(key).cloned()) { return None; }
    outside::writes_for(root, seat, helper).filter(|wish| !wish.member).map(|wish| wish.who)
}

/// The words with who asked behind them, where a reader sees both.
pub(crate) fn signed(text: &str, who: Option<&str>) -> String {
    who.map_or_else(|| text.to_owned(), |who| format!("{text} (asked from outside by {who})"))
}

pub(crate) fn hold(row: &mut Row, who: &str) {
    row.insert(outside::LABEL.into(), Value::from(who));
    row.insert(HELD.into(), Value::Bool(true));
}

/// One of ours takes the row up, in a turn nobody outside called for.
pub(crate) fn taken_up(row: &mut Row, root: &Path, by: &str) {
    if row.contains_key(HELD) && asked_by(root, by, None).is_none() { row.remove(HELD); }
}

pub(crate) fn held_why(row: &Row) -> Option<String> {
    if row.get(HELD) != Some(&Value::Bool(true)) { return None; }
    Some(format!("somebody outside the Fleet asked for it ({}), and none of ours has taken it up yet", outside::label(row).unwrap_or_default()))
}
