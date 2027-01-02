
use std::collections::BTreeSet;
use std::path::Path;

use fleetd_infra::outside;
use serde_json::Value;

use crate::record::Row;

/// The row waits: no program hands it out.
const HELD: &str = "outside_held";

/// Who asked in the turn this seat, or its helper, writes from (a member too). One that cannot be told counts as a guest.
pub(crate) fn asker(root: &Path, seat: &str, helper: Option<&str>) -> Option<outside::Asker> {
    let values = crate::resident::values_arc(root);
    if !outside::reached(root, &|key| values.get(key).cloned()) { return None; }
    outside::asker(root, seat, helper)
}

/// The words with who asked behind them, where a reader sees both.
pub(crate) fn signed(text: &str, who: Option<&str>) -> String {
    who.map_or_else(|| text.to_owned(), |who| format!("{text} (asked from outside by {who})"))
}

/// What a remark writes on a row, and nothing else of it.
const REMARK: [&str; 2] = ["comments", "comment_archives"];
/// What a moved clock writes, the row's state and the tells it ends among them. A new wait (`waits_for`) is a change.
const CLOCK: [&str; 8] = ["clock_move", "due", "recheck_s", "touched", "state", "told", "led", "paged"];
/// What every write leaves on a row, whatever it was.
const EVERY: [&str; 8] = ["at", "by", "ev", "note", "rev", "touched", "ts", outside::ASKED];
/// What the program itself notes on a row: a commit of it landed, what it waited for began or came. A new wait changes `after` too.
const NOTED: [&str; 3] = ["observed", "after_begun", "after_freed"];

fn changed<'a>(before: &'a Row, after: &'a Row) -> impl Iterator<Item = &'a str> {
    before.keys().chain(after.keys().filter(|k| !before.contains_key(*k))).map(String::as_str).filter(|k| before.get(*k) != after.get(*k))
}

/// Whether `after` holds nothing new but a remark or a moved clock (and `besides`). A comment that a program reads as
/// what to do (a labelled line of a brief, `may-delete:`, a GO or an end of the row) is a next step and no remark.
fn only_a_remark(before: &Row, after: &Row, besides: &[&str]) -> bool {
    let clock = after.get("clock_move") != before.get("clock_move");
    let said = after.get("comments").filter(|c| Some(*c) != before.get("comments")).and_then(Value::as_array).and_then(|c| c.last());
    changed(before, after).all(|k| REMARK.contains(&k) || clock && CLOCK.contains(&k) || besides.contains(&k))
        && !said.and_then(|c| c.get("text")).and_then(Value::as_str).is_some_and(|text| crate::brief::directs(text) && !ours(text, after))
}

fn ours(text: &str, row: &Row) -> bool {
    outside::Asker::from_row(row).is_some_and(|asker| !asker.member) && !text.contains("(asked ")
}

/// A remark's own words with who asked behind them, a member too: the row no longer says it for them.
pub(crate) fn remark(text: &str, asker: Option<&outside::Asker>) -> String {
    match asker {
        Some(member) if member.member => format!("{text} ({})", member.line(true)),
        other => signed(text, other.map(|a| a.who.as_str())),
    }
}

/// A write of a turn somebody outside called for.
pub(crate) fn wrote(row: &mut Row, before: &Row, asker: &outside::Asker) {
    if !only_a_remark(before, row, &["rev"]) { return mark(row, asker); }
    if row.get("clock_move") == before.get("clock_move") { return; }
    if let Some(because) = row.get_mut("clock_move").and_then(|moved| moved.get_mut("because")) {
        *because = Value::from(remark(because.as_str().unwrap_or_default(), Some(asker)));
    }
}

/// Whether the mark of a row came from a remark alone, by the row's own versions, oldest first: it was ours before, the
/// write that brought the mark was a comment, and no write since did more than a remark does.
fn by_a_remark(versions: &[Row]) -> bool {
    let marked = |r: &Row| r.get(outside::ASKED).or_else(|| r.get(outside::LABEL)).is_some_and(|v| !v.is_null());
    let Some(at) = versions.iter().position(marked).filter(|at| *at > 0) else { return false };
    versions[at].get("ev").and_then(Value::as_str) == Some("comment")
        && versions[at - 1..].windows(2).all(|two| only_a_remark(&two[0], &two[1], &[&EVERY[..], &NOTED[..]].concat()))
}

/// One of ours writes on a row in a turn nobody outside called for: a mark that a remark left there goes. A history
/// that does not read keeps it.
pub(crate) fn unstamp(row: &mut Row, record: &crate::record::Record) {
    if !row.contains_key(outside::ASKED) { return; }
    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    if record.versions(id).is_ok_and(|versions| by_a_remark(&versions)) { row.remove(outside::ASKED); }
}

/// Persist who asked and from which room on `row` (one field: `asked_for`).
/// A guest's mark stays a guest's (a member commenting never upgrades it); two members join their `let_in` lines so every line must stand.
pub(crate) fn mark(row: &mut Row, asker: &outside::Asker) {
    let existing = outside::Asker::from_row(row);
    if existing.as_ref().is_some_and(|old| !old.member) && asker.member {
        return;
    }
    let mut kept = asker.clone();
    if let Some(old) = existing.filter(|old| old.member && kept.member) {
        if old.attribution.as_ref().map(outside::Member::key) != asker.attribution.as_ref().map(outside::Member::key) { kept.attribution = None; }
        let words: BTreeSet<&str> = [old.let_in.as_deref(), asker.let_in.as_deref()]
            .into_iter()
            .flatten()
            .flat_map(str::lines)
            .filter(|l| !l.trim().is_empty())
            .collect();
        kept.let_in = (!words.is_empty()).then(|| words.into_iter().collect::<Vec<_>>().join("\n"));
    }
    if let Ok(val) = serde_json::to_value(&kept) {
        row.insert(outside::ASKED.into(), val);
    }
}

/// The row says who asked (`asked_for`); a guest's also waits (`outside_held` + legacy `asked_outside`).
pub(crate) fn bear(row: &mut Row, asker: &outside::Asker) {
    mark(row, asker);
    if !asker.member {
        row.insert(outside::LABEL.into(), Value::from(asker.who.as_str()));
        row.insert(HELD.into(), Value::Bool(true));
    }
}

/// One of ours takes the row up, in a turn nobody outside called for.
pub(crate) fn taken_up(row: &mut Row, root: &Path, by: &str, helper: Option<&str>) {
    if row.contains_key(HELD) && asker(root, by, helper).is_none() { row.remove(HELD); }
}

pub(crate) fn held_why(row: &Row) -> Option<String> {
    if row.get(HELD) != Some(&Value::Bool(true)) { return None; }
    Some(format!("somebody outside the Fleet asked for it ({}), and none of ours has taken it up yet", outside::label(row).unwrap_or_default()))
}

/// One-line form for `fab task show` and helper briefs: `"asked for by Mia of kite-club, a member there"`.
/// None for our own tasks; an unreadable mark degrades to a guest; a member whose `let_in` was removed degrades to a guest.
pub fn asked_line(root: &Path, row: &Row) -> Option<String> {
    let asker = outside::Asker::from_row(row)?;
    let values = crate::resident::values_arc(root);
    let member = asker.still_member(&|key| values.get(key).cloned());
    Some(asker.line(member))
}

/// The turn mark for working on `row`, reflecting current standing (`chat.members_may_ask`).
pub fn handed_of(root: &Path, row: &Row, opens: bool) -> Option<outside::Handed> {
    let asker = outside::Asker::from_row(row)?;
    let values = crate::resident::values_arc(root);
    let member = asker.still_member(&|key| values.get(key).cloned());
    let id = row.get("id").and_then(Value::as_str).unwrap_or("task");
    Some(asker.handed(id, member, opens))
}

/// Mark `seat`'s running turn with `row`'s outside asker, if any (`outside::hand` with the task's row id).
pub fn hand_to(root: &Path, row: &Row, seat: &str) {
    let Some(mark) = handed_of(root, row, false) else { return };
    if let Err(why) = outside::hand(root, seat, mark, true) {
        eprintln!("fleetd: {seat} took a task asked from outside and its mark was not written ({why}); its calls count as marked");
    }
}
