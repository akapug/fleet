//! A door flip's restart, proven: the completion row a flip's writer appends once the selected front serves.

use fleetd_release::append_jsonl_line;
use fleetd_release::door::{
    self, DoorSettings, FlipOutcome, FrontInstance, JournalEntry, JournalEventKind, RESTART_INSTANCE_KEY,
};
use std::path::Path;

/// The completion of `debt` on `instance`, at `seq`.
pub fn completion(debt: &JournalEntry, seq: u64, instance: &FrontInstance) -> JournalEntry {
    let mut row = JournalEntry { seq, kind: JournalEventKind::RestartComplete, note: None, ..debt.clone() };
    row.extra = [(RESTART_INSTANCE_KEY.to_owned(), serde_json::to_value(instance).unwrap())].into();
    row
}

pub fn finish(estate: &Path, outcome: &FlipOutcome, settings: &DoorSettings, now: u64) {
    let journal = estate.join(&settings.journal_filename);
    let open = || door::reduce_journal(&door::read_journal(&journal).unwrap());
    let before = open();
    let debt = before.open_restart_pending.iter().find(|e| e.op_id == outcome.op_id).expect("the flip owes a restart");
    let served = FrontInstance { instance: outcome.op_id.clone(), epoch: now };
    append_jsonl_line(&journal, &completion(debt, before.next_seq, &served)).unwrap();
    assert!(!open().open_restart_pending.iter().any(|e| e.op_id == outcome.op_id), "the proven restart closes its debt");
}
