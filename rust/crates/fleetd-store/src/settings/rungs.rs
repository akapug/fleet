//! `judge.rungs` as a switch: one rung on or off, the others as they stand. `fleet seat toggle hook.<rung>` and the owner
//! door's toggle write what this answers through `Product::set_key`. Which names a door takes is the door's own check.

use serde_json::{json, Value};

use super::catalog::Catalog;
use super::val;

pub const RUNGS_KEY: &str = "judge.rungs";

fn shipped(cat: &Catalog) -> Vec<&str> {
    cat.default_of(RUNGS_KEY).and_then(val::as_list).unwrap_or_default().iter().filter_map(val::Value::as_str).collect()
}

/// Whether the catalog's default list holds `member`.
pub fn is_shipped(cat: &Catalog, member: &str) -> bool { shipped(cat).contains(&member) }

pub fn rungs_after(cat: &Catalog, current: &Value, member: &str, on: bool) -> Result<Value, String> {
    let shipped = shipped(cat);
    let later = shipped.iter().position(|d| *d == member).map_or(&[][..], |at| &shipped[at + 1..]);
    let mut words: Vec<&str> = current.as_array().and_then(|a| a.iter().map(Value::as_str).collect::<Option<_>>()).ok_or("hook list is not a list of rung names")?;
    if !on {
        words.retain(|w| *w != member);
    } else if !words.contains(&member) {
        let at = words.iter().position(|w| later.contains(w)).unwrap_or(words.len());
        words.insert(at, member);
    }
    Ok(json!(words))
}
