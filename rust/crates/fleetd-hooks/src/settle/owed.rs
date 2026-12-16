//! owed-asks' after-answer item (gen3 fleetd/hooks/rungs/owed_asks.py:68 `delivered()`; the native twin
//! rust/crates/fleetd-hooks/src/stopguard/owed.rs:44): once a tool boundary's answer has left, `mark_told` of the chat asks
//! its note said, then `refresh` of a ledger the rule read stale. The hosted rule (rules/owed_asks.ts) asks for both as
//! effects, `owed_told` and `owed_refresh`; settlement owns them ([`owns`]), so the pass runs with the call in hand, on the
//! ledger in the chat store the call's `owedasks.due` read (`Settlement::chat_dir`), under the ledger's own lock
//! (`fleetd_chat::owedasks::work`).

use std::path::Path;

use fleetd_chat::{deliverable, delivery, owedasks, store::ChatStore};
use serde_json::Value;

use super::Settlement;
use crate::effects::ValidatedEffect;

pub const TOLD: &str = "owed_told";
pub const REFRESH: &str = "owed_refresh";

/// Whether this is owed-asks' after-answer item, which settlement runs itself.
pub fn owns(effect: &ValidatedEffect) -> bool {
    effect.op == TOLD || effect.op == REFRESH
}

/// One pass per seat the batch names: its told marks, then its scan when one was asked. A ledger that will not read or
/// write stays as it was, and the seat's next stale boundary owes the scan again; nothing here touches the answer.
pub fn work(global_dir: &Path, s: &Settlement) {
    let Some(chat_dir) = s.chat_dir.as_deref() else { return };
    let mut seats: Vec<(String, Vec<String>, bool)> = Vec::new();
    for effect in s.after.iter().filter(|e| owns(e)) {
        let Some(seat) = effect.args.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let at = match seats.iter().position(|(name, _, _)| name == seat) {
            Some(at) => at,
            None => {
                seats.push((seat.to_string(), Vec::new(), false));
                seats.len() - 1
            }
        };
        if effect.op == TOLD {
            let ids = effect.args.get("ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
            seats[at].1.extend(ids.map(str::to_string));
        } else {
            seats[at].2 = true;
        }
    }
    if seats.is_empty() {
        return;
    }
    let store = ChatStore::new(chat_dir, global_dir);
    let limits = owedasks::Settings::of(&store);
    for (seat, marks, scan) in seats {
        let names = deliverable::seat_names(&seat, &delivery::seat_scope(&store, &seat));
        let _ = owedasks::work(&store, &seat, &names, &marks, scan, s.at, &limits);
    }
}
