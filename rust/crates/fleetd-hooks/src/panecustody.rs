//! A text sent without its Enter sits in the pane's box, and rules/pane_typing.ts reads a box that holds text as a person
//! typing, so it refused the Enter that would submit the seat's own send. An allowed send that leaves its Enter for later
//! is recorded here (`panecustody_record`), and an Enter is admitted while the box holds exactly that text. Any allowed send
//! that submits drops the seat's records for the pane (`panecustody_spend`), so nothing outlives the box it explained.
//!
//! The chain writes these once the whole call is allowed ([`commit`]), under the store's lock: a call another rule refuses
//! changes nothing, and of two calls racing for one record the loser is refused. The seat is the hook's own caller binding,
//! never a word of the command. The store is `<global>/.state/panecustody.json`, pruned past `pane.custody_window_s`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use fleetd_infra::panetyped::{self, digest, Cap};
use serde_json::{json, Value};

use crate::effects::{EffectsConfig, ValidatedEffect};

pub(crate) const RECORD: &str = "panecustody_record";
pub(crate) const SPEND: &str = "panecustody_spend";
pub(crate) const TYPED: &str = "panetyped_record";

/// How long a hook call waits for the typed record's lock: a send is never held up for its own record.
const TYPED_LOCK_WAIT: Duration = Duration::from_millis(250);

/// Seconds a send's record can explain a box; its shipped default when the settings name no number.
const WINDOW_KEY: &str = "pane.custody_window_s";
const WINDOW_DEFAULT_S: f64 = 300.0;

fn path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("panecustody.json")
}

pub(crate) fn owns(effect: &ValidatedEffect) -> bool {
    effect.op == RECORD || effect.op == SPEND || effect.op == TYPED
}

/// Write an allowed call's typed rows. Each error answered is one row that could not be written.
pub(crate) fn typed(global_dir: &Path, settings: &BTreeMap<String, Value>, effects: &[ValidatedEffect], now: f64) -> Vec<std::io::Error> {
    let cap = Cap {
        max_bytes: settings.get("panetyped.ledger_max_bytes").and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(panetyped::DEFAULT_MAX_BYTES),
        min_lines: panetyped::MIN_LINES,
    };
    effects
        .iter()
        .filter_map(|e| {
            let word = |k: &str| e.args.get(k).and_then(Value::as_str);
            panetyped::record_within(global_dir, word("via").unwrap_or("hand"), word("to"), word("text"), now, cap, TYPED_LOCK_WAIT).err()
        })
        .collect()
}

/// The records still inside the window, oldest first. A row that does not read whole is not custody.
pub(crate) fn live(global_dir: &Path, settings: &BTreeMap<String, Value>, now: f64) -> Vec<Value> {
    let window = settings.get(WINDOW_KEY).and_then(Value::as_f64).unwrap_or(WINDOW_DEFAULT_S);
    // fail-open-allow: an unread store admits nothing, so the rule's refusal stands
    let doc = crate::facts::read_json_opt(&path(global_dir)).ok().flatten();
    let named = |row: &Value, k: &str| row.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    let rows = doc.as_ref().and_then(|d| d.get("records")).and_then(Value::as_array);
    rows.into_iter()
        .flatten()
        .filter(|row| named(row, "seat") && named(row, "pane") && named(row, "digest"))
        .filter(|row| row.get("at").and_then(Value::as_f64).is_some_and(|at| now - at <= window))
        .cloned()
        .collect()
}

/// Whether `seat`'s own send into `pane` is exactly what `draft` holds.
pub(crate) fn explains(rows: &[Value], seat: &str, pane: &str, draft: &str) -> bool {
    let held = digest(draft);
    rows.iter().any(|row| row["seat"] == seat && row["pane"] == pane && row["digest"] == held.as_str())
}

/// Write an allowed call's custody, in the order its sends run. Err is the refusal of a call whose Enter rests on a record
/// that is no longer there, or that could not be spent.
pub(crate) fn commit(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    config: &EffectsConfig,
    effects: &[ValidatedEffect],
    now: f64,
) -> Result<(), String> {
    let refused = |pane: &str, why: &str| {
        format!("this Enter into {pane} is allowed only while its box holds your own unsent text, and {why}. Nothing was typed. Read the pane again before you send.")
    };
    let word = |e: &ValidatedEffect, k: &str| e.args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    // The pane of an Enter that rests on a record: only that call is refused when the store cannot be changed.
    let rests = effects.iter().find(|e| e.op == SPEND && e.args.get("draft").is_some_and(Value::is_string));
    let unwritten = |why: String| rests.map_or(Ok(()), |e| Err(refused(&word(e, "pane"), &format!("that record could not be spent ({why})"))));
    let store = path(global_dir);
    let _guard = match config.acquire_lock(&store.with_extension("json.lock")) {
        Ok(guard) => guard,
        Err(why) => return unwritten(why),
    };
    let mut rows = live(global_dir, settings, now);
    let before = rows.len();
    for effect in effects {
        let (seat, pane) = (word(effect, "seat"), word(effect, "pane"));
        if effect.op == RECORD {
            rows.push(json!({ "seat": seat, "pane": pane, "digest": digest(&word(effect, "text")), "at": now }));
            continue;
        }
        if let Some(draft) = effect.args.get("draft").and_then(Value::as_str) {
            if !explains(&rows, &seat, &pane, draft) {
                return Err(refused(&pane, "another call already spent that send"));
            }
        }
        rows.retain(|row| row["seat"] != seat.as_str() || row["pane"] != pane.as_str());
    }
    if rows.len() == before && effects.iter().all(|e| e.op == SPEND) {
        return Ok(()); // nothing was recorded or dropped: the common Enter, whose text went with it
    }
    let body = format!("{}\n", json!({ "records": rows }));
    replace_atomic(&store, body.as_bytes(), ReplaceOptions { mode: 0o600 }).or_else(|e| unwritten(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effect(op: &str, args: Value) -> ValidatedEffect {
        ValidatedEffect::from_value(&json!({ "op": op, "args": args })).unwrap()
    }

    /// Two calls both read the record before either wrote: the second is refused, never let through unchecked.
    #[test]
    fn the_loser_of_one_record_is_refused() {
        let dir = std::env::temp_dir().join(format!("g5-custody-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (settings, config) = (BTreeMap::new(), EffectsConfig::default());
        let put = |e: ValidatedEffect, now: f64| commit(&dir, &settings, &config, &[e], now);
        let enter = || effect(SPEND, json!({ "seat": "a", "pane": "p", "draft": "hello" }));
        put(effect(RECORD, json!({ "seat": "a", "pane": "p", "text": "hello" })), 100.0).unwrap();
        put(enter(), 101.0).expect("the first Enter spends the record");
        assert!(put(enter(), 101.0).unwrap_err().contains("already spent"));
        // A record past the window admits nothing.
        put(effect(RECORD, json!({ "seat": "a", "pane": "p", "text": "hello" })), 100.0).unwrap();
        assert!(put(enter(), 100.0 + WINDOW_DEFAULT_S + 1.0).is_err());
        // A store that cannot be locked or written refuses the Enter that rests on it, and only that one.
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, "not a directory").unwrap();
        assert!(put(enter(), 101.0).is_err());
        assert!(put(effect(SPEND, json!({ "seat": "a", "pane": "p", "draft": null })), 101.0).is_ok());
        std::fs::remove_file(&dir).unwrap();
    }
}
