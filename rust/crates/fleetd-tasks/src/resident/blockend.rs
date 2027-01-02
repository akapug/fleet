//! THE CLASS: a mark a program asks an agent to write and that nothing ends.
//!
//! The tick that frees `--after` rows ([`super::after`]) asks [`end_of`] of each open row, and where it answers writes ONE
//! comment as `fleetd`: `UNBLOCKED: <why>. It waited with: "<reason>"`. The one block reader
//! (`fleetd_bones::row_block`) takes that word, so every reader of a block agrees, and the starter sees a moved row. It ends when:
//!   - the row's lead, or a seat the reason names, has written on the row after it (never its author, never a machine;
//!     "still waiting" is an answer that lifts nothing);
//!   - somebody else moved the row's clock or next step after it;
//!   - what the row waits for by `--after` has ended since: `BLOCKED: waits for task/N` (or a commit, or a time) is
//!     written there by the comment door ([`items_in`]);
//!   - nobody has answered within [`BOUND_S`]: a TRIAL, one start to see whether the row can move without the
//!     answer. When the helper it brings ends with nothing moved ([`back_of`]) the mark comes back with its old words and what
//!     the helper found, and the next trial waits [`AGAIN`] times as long (1, 4, 16 hours). After [`TRIALS`] the
//!     row's lead is told once and time ends it no more. Lane-fill counts no such helper as a failure of its seat ([`trial_of`]).
//!
//! NEVER BY TIME: money, logins, deletions, the owner's own asks and holds, a row that is stood down, or one whose close waits
//! for its lead. A reason that names the owner or one of the three is ended by nobody's answer but his (or `UNBLOCKED:`).
//! A block that did not read stands.

use crate::record::Row;
use crate::verbs::close::has_word_bounded;
use fleetd_bones::row_block::ActiveBlock;
use fleetd_infra::regex::{python, Regex};
use serde_json::Value;
use std::path::Path;
use std::sync::OnceLock;

/// Seconds a block stands with no answer before its first trial: an hour, the longest a row may wait on one silent seat.
const BOUND_S: f64 = 3600.0;
/// How many times as long each next trial waits: 1, 4 and 16 hours.
const AGAIN: f64 = 4.0;
/// How many times in a row time alone ends one block, with no answer between.
const TRIALS: usize = 3;
/// The most blocks one look ends by time: each may start a helper.
const BY_TIME_A_LOOK: usize = 5;
const MACHINES: [&str; 3] = ["fleetd", "liveseen", "admin"];
const NOBODY: &str = "UNBLOCKED: nobody answered";
const WAITED: &str = "It waited with: \"";

/// What one look does to a block, each with its words.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Act {
    /// It has its answer: the comment that ends it.
    Answered,
    /// Time alone ends it, for one trial: the comment that says so.
    Trial,
    /// Its trial brought nothing: the comment that puts it back.
    Returns,
    /// Its trials are used up: the line to the row's lead. Nothing is written on the row.
    Asks,
}

/// One block this look has something to do about: the row, its revision when it was read, the words, and who is told under which key.
pub(super) struct Ended {
    pub id: String,
    pub rev: u64,
    pub act: Act,
    pub text: String,
    pub to: String,
    pub key: String,
}

fn rx(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| python(pattern).expect("static block regex"))
}

/// Whether the lowercased `text` names the seat `name` whole: `fleet-demoxb-claude` is not `fleet-demobc-claude-32`.
fn names(text: &str, name: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let name = name.trim().to_ascii_lowercase();
    !name.is_empty()
        && text.match_indices(&name).any(|(i, hit)| !text[..i].ends_with(part) && !text[i + hit.len()..].starts_with(part))
}

/// Inflections and synonyms of money, logins and deletions beside `close_proposal::RESTRICTED_WORDS`.
const EXTRA_OWNER_WORDS: [&str; 16] = [
    "deletions", "deleting", "deleted", "signin", "sign-in", "oauth",
    "stripe", "refund", "refunds", "invoice", "invoices", "payout", "payouts",
    "destroy", "wipe", "purge",
];

/// Whether `reason` waits for the owner himself, or is about money, a login or a deletion.
fn his_own(reason: &str, owners: &[String]) -> bool {
    let low = reason.to_ascii_lowercase();
    has_word_bounded(&low, "owner")
        || owners.iter().map(|o| o.trim().to_ascii_lowercase()).any(|o| has_word_bounded(&low, &o) || (!o.is_empty() && has_word_bounded(&low, &format!("{o}s"))))
        || crate::close_proposal::RESTRICTED_WORDS.iter().any(|w| has_word_bounded(&low, w))
        || EXTRA_OWNER_WORDS.iter().any(|w| has_word_bounded(&low, w))
}

/// Whether `row` or `block` belongs to the owner (owner-authored block or stand-down, owner/money/login/deletion
/// wording, or a restricted row): never lifted automatically by time, `--after`, a teammate comment, or `clock_move`.
/// `said` is the whole comment that set the block, not the one line shown of it.
pub(crate) fn is_owner_guarded(row: &Row, said: &str, block_by: &str, owners: &[String]) -> bool {
    let human = |by: &str| fleetd_seats::wake::rest::is_owner_name(by, owners);
    let owner_rests = crate::update::hold_of(row).is_some_and(|h| human(by_of(h)));
    his_own(said, owners)
        || human(block_by)
        || owner_rests
        || crate::close_proposal::is_restricted_row(row, owners)
}

fn cut(text: &str, most: usize) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= most { one } else { format!("{} ...", one.chars().take(most).collect::<String>()) }
}

fn text_of(c: &Value) -> &str {
    c.get("text").and_then(Value::as_str).unwrap_or("")
}

fn by_of(c: &Value) -> &str {
    c.get("by").and_then(Value::as_str).unwrap_or("").trim()
}

fn when(c: &Value) -> Option<f64> {
    c.get("at").or_else(|| c.get("ts")).and_then(fleetd_bones::seat_passes::parse_ts_epoch)
}

/// What the row and the estate say beside the block.
pub(super) struct Around<'a> {
    pub now: f64,
    pub owners: &'a [String],
    pub is_lead: &'a dyn Fn(&str) -> bool,
    /// The row's close waits for its lead.
    pub proposed: bool,
}

/// When time alone ended the block of `row`, and the words it stood with; None once any later word of a block stands there.
fn time_end(row: &Row) -> Option<(f64, String)> {
    let word = |c: &&Value| fleetd_bones::row_block::block_said(text_of(c)).is_some() || text_of(c).lines().any(|l| l.trim_start().starts_with("UNBLOCKED:"));
    let c = row.get("comments").and_then(Value::as_array)?.iter().rev().find(word)
        .filter(|c| by_of(c).eq_ignore_ascii_case("fleetd") && text_of(c).starts_with(NOBODY))?;
    let (_, said) = text_of(c).split_once(WAITED)?;
    let words = said.split_once("\". Do what").map_or(said, |(words, _)| words);
    Some((when(c)?, words.to_owned()))
}

/// Whether a helper begun on `row` now is a trial: time alone ended its block, and none was begun since (`ran`: the last start).
pub(crate) fn trial_of(row: &Row, ran: Option<f64>) -> bool {
    time_end(row).is_some_and(|(at, _)| ran.is_none_or(|ran| ran < at))
}

/// The comment that puts a block back which time alone ended: one that is the owner's own ([`is_owner_guarded`]) at once, for
/// time should never have ended it; any other when its trial brought nothing (`trial`: the start of a helper that ended with
/// nothing moved), and nobody else has written on the row since.
fn back_of(row: &Row, trial: Option<f64>, around: &Around<'_>) -> Option<String> {
    let (at, words) = time_end(row)?;
    let owner = crate::record::owner_of(row);
    let after = || row.get("comments").and_then(Value::as_array).into_iter().flatten().filter(move |c| when(c).is_some_and(|t| t > at));
    let said = row.get("comments").and_then(Value::as_array).into_iter().flatten()
        .rfind(|c| when(c).is_some_and(|t| t <= at) && !by_of(c).eq_ignore_ascii_case("fleetd") && fleetd_bones::row_block::block_said(text_of(c)).is_some())
        .map_or("", text_of);
    if is_owner_guarded(row, &format!("{words}\n{said}"), owner, around.owners) {
        if after().any(|c| fleetd_seats::wake::rest::is_owner_name(by_of(c), around.owners)) {
            return None;
        }
        return Some(format!("BLOCKED: {words}\nTime ended this block, and only an answer may."));
    }
    trial.filter(|trial| *trial >= at)?;
    let stranger = |c: &Value| !by_of(c).eq_ignore_ascii_case(owner) && !MACHINES.iter().any(|m| by_of(c).eq_ignore_ascii_case(m));
    if around.proposed || after().any(stranger) {
        return None;
    }
    let found = after().rfind(|c| by_of(c).eq_ignore_ascii_case(owner))
        .map_or_else(|| "It left no word.".to_owned(), |c| format!("It found: \"{}\"", cut(text_of(c), 300)));
    Some(format!("BLOCKED: {words}\nThe helper begun when nobody answered ended with nothing moved. {found}"))
}

/// What ends `block` on `row`, or its line to the lead once its trials are used up; None while it stands.
pub(super) fn end_of(row: &Row, block: &ActiveBlock, around: &Around<'_>) -> Option<(String, Act)> {
    let same = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
    let machine = |by: &str| MACHINES.iter().any(|m| same(m, by));
    let human = |by: &str| fleetd_seats::wake::rest::is_owner_name(by, around.owners);
    let moved = row.get("clock_move").filter(|m| m.is_object());
    // A block that opens the next step carries no time of its own: it stands since that step was last moved.
    let since = block.at.or_else(|| moved.and_then(when)).or_else(|| row.get("created").and_then(Value::as_f64))?;
    let waited = format!("{WAITED}{}\"", cut(&block.reason, 200));
    // A block the program put back is still the owner's.
    let owner = crate::record::owner_of(row);
    let author = if machine(&block.by) { owner } else { block.by.as_str() };
    let guarded = is_owner_guarded(row, &block.said, author, around.owners);
    if !guarded && row.get("after_freed").and_then(Value::as_f64).is_some_and(|t| t >= since) {
        let items = super::after::items_of(row).join(", ");
        return Some((format!("UNBLOCKED: what it waits for has ended ({items}). {waited}"), Act::Answered));
    }
    let low = block.reason.to_ascii_lowercase();
    let comments = || row.get("comments").and_then(Value::as_array).into_iter().flatten();
    let answers = |by: &str| {
        !by.is_empty() && !same(by, author) && !machine(by)
            && (human(by) || (!guarded && ((around.is_lead)(by) || names(&low, by))))
    };
    if let Some(answer) = comments().rev().find(|c| {
        when(c).is_some_and(|t| t > since) && answers(by_of(c))
            && !text_of(c).trim_start().to_ascii_lowercase().starts_with("still waiting")
    }) {
        return Some((format!("UNBLOCKED: {} has answered: \"{}\". {waited}", by_of(answer), cut(text_of(answer), 300)), Act::Answered));
    }
    if let Some(by) = moved.filter(|m| when(m).is_some_and(|t| t > since)).map(by_of).filter(|by| !by.is_empty() && !same(by, author) && !machine(by) && (!guarded || human(by))) {
        return Some((format!("UNBLOCKED: {by} moved this row's next step after it. {waited}"), Act::Answered));
    }
    // A stand-down holds until its own time has passed; one the owner wrote, or one with no end, holds until it is lifted.
    let rests = crate::update::hold_of(row).is_some_and(|h| {
        human(by_of(h)) || h.get("until").and_then(fleetd_bones::seat_passes::parse_ts_epoch).is_none_or(|u| u > around.now)
    });
    let kept = guarded || around.proposed || rests;
    if kept {
        return None;
    }
    let passed = comments().rev()
        .take_while(|c| { let by = by_of(c); machine(by) || same(by, author) || same(by, owner) })
        .filter(|c| same(by_of(c), "fleetd") && text_of(c).starts_with(NOBODY))
        .count();
    let id = crate::record::s(row, "id");
    if passed >= TRIALS {
        return Some((format!("[ACT] {id} of {owner} is blocked, and {passed} helpers begun without the answer found nothing to do. {waited}. \
            Answer it on the row, hand it over, or say what it waits for: fab task update {id} --after task/N | live:SHA | at:TIME | his:call | his:back | his:computer. Until then nobody is started on it"), Act::Asks));
    }
    let bound = BOUND_S * AGAIN.powi(passed as i32);
    (around.now - since >= bound).then(|| {
        (format!("{NOBODY} within {}, so the work moves on. {waited}. Do what does not need it, and ask again by name. \
            If it waits for a row, a landing, a time or his call, say it where a program reads it: fab task update {id} --after task/N | live:SHA | at:TIME | his:call | his:back | his:computer",
            crate::clock::span(bound as u64)), Act::Trial)
    })
}

/// What there is to do at `now` about the blocks of the open rows.
pub(super) fn ended(rows: &super::offer::RowMap, global: &Path, now: f64) -> Vec<Ended> {
    let started = super::lanefill::Ledger::under(global);
    let owners = fleetd_seats::wake::rest::owner_names(global);
    let (mut out, mut by_time) = (Vec::new(), 0usize);
    for (id, row) in rows {
        // The union's ledgers take no word of this tick: only a native row carries a revision to write against.
        let Some(rev) = row.get("rev").and_then(Value::as_u64) else { continue };
        if super::row_ended(row) || fleetd_bones::row_block::after_wait(&**row).is_some() {
            continue;
        }
        let Ok(block) = crate::actuator::word_block(row, global) else { continue };
        let owner = crate::record::owner_of(row);
        if block.is_none() && time_end(row).is_none() {
            continue;
        }
        let project = crate::verbs::tagged_project(row);
        let is_lead = |by: &str| crate::actuator::is_project_lead(global, project, by);
        let around = Around { now, owners: &owners, is_lead: &is_lead, proposed: crate::close_proposal::proposal_stands(row, now, Some(global)) };
        let found = match &block {
            Some(block) => end_of(row, block, &around),
            None => back_of(row, started.trial_left_nothing(owner, id), &around).map(|text| (text, Act::Returns)),
        };
        let Some((text, act)) = found else { continue };
        if act == Act::Trial {
            by_time += 1;
            if by_time > BY_TIME_A_LOOK {
                continue;
            }
        }
        let lead = (act == Act::Asks).then(|| crate::actuator::project_lead(global, project)).flatten()
            .map(|lead| fleetd_seats::team::instead(global, project.unwrap_or_default(), lead, now));
        let key = match (act, &block) {
            (Act::Asks, Some(block)) => format!("block-asks/{id}/{}", block.at.unwrap_or(0.0) as i64),
            _ => format!("block-end/{id}/{rev}"),
        };
        out.push(Ended { id: id.clone(), rev, act, text, to: lead.unwrap_or_else(|| owner.to_owned()), key });
    }
    out
}

/// The rows, commits and times a `BLOCKED: ... waits for X` names in the shape `--after` takes, when it waits for nothing else.
pub(crate) fn items_in(reason: &str) -> Vec<String> {
    static WAITS: OnceLock<Regex> = OnceLock::new();
    let item = r"(?:task/\d+|live:[0-9a-fA-F]{7,40}|at:\S+|[0-9a-f]{9,40}|\d{4}-\d\d-\d\d(?:T[0-9:]+Z?)?)";
    let waits = rx(&WAITS, &format!(r"(?i)\bwait(?:s|ing)?\s+(?:for|until|on)\s+(?P<items>{item}(?:(?:\s*,\s*|\s+and\s+){item})*)\s*(?:$|[;:(]|\.(?:\s|$)|,\s)"));
    let Some(found) = waits.captures_iter(reason).next().and_then(|c| c.name("items").map(|m| m.as_str().to_owned())) else { return Vec::new() };
    found.replace(" and ", ",").split(',').map(str::trim).filter(|w| !w.is_empty()).map(|w| {
        let w = w.trim_end_matches(['.', ',', ';']);
        if w.contains('/') || w.starts_with("live:") || w.starts_with("at:") {
            w.to_owned()
        } else if w.contains('-') {
            format!("at:{w}")
        } else {
            format!("live:{w}")
        }
    }).collect()
}

/// Whether `reason` says whom or what it waits for: a seat, the lead, the owner, a row, a commit, a job, a time, a release.
fn names_a_wait(reason: &str, owners: &[String], known: &dyn Fn(&str) -> bool) -> bool {
    static THING: OnceLock<Regex> = OnceLock::new();
    let thing = rx(&THING, r"(?i)\b(?:[a-z][a-z0-9_-]*/\d+|[0-9a-f]{7,40}|job_\w+|\d{4}-\d\d-\d\d|\d{1,2}-\d\d|\d{1,2}(?::\d\d)?\s*(?:am|pm|z|h|hours?|days?)|\d\d:\d\d|lead|owner|release|reboot|restart)\b");
    let low = reason.to_ascii_lowercase();
    thing.is_match(reason)
        || his_own(reason, owners)
        || low.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).filter(|w| w.contains('-') || w.len() > 4).any(known)
}

fn words(text: &str) -> std::collections::BTreeSet<String> {
    text.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| w.len() > 2).map(str::to_owned).collect()
}

/// Why the comment door does not take `note` as a block on `row` by `by`: it says neither whom nor what it waits for, or it says
/// again what has been answered since. None for any other comment.
pub(crate) fn refusal(row: &Row, by: &str, note: &str, owners: &[String], known: &dyn Fn(&str) -> bool) -> Option<String> {
    let reason = fleetd_bones::row_block::block_said(note)?;
    let id = crate::record::s(row, "id");
    if !names_a_wait(&reason, owners, known) {
        return Some(format!("a BLOCKED says whom or what it waits for, and this one names nobody: for whom does {id} wait? \
            fab task comment {id} \"BLOCKED: waits for task/N: <why>\"; a seat's name, the lead, live:SHA or at:TIME may stand in place of task/N. If it waits for nobody, it is not blocked: do its next step, or propose its close. Nothing was written"));
    }
    // Said again after the answer: the last block by this seat, and the program's word that it was answered.
    let comments = row.get("comments").and_then(Value::as_array)?;
    let last = comments.iter().rposition(|c| by_of(c).eq_ignore_ascii_case(by) && fleetd_bones::row_block::block_said(text_of(c)).is_some())?;
    let answer = comments[last + 1..].iter().rfind(|c| {
        by_of(c).eq_ignore_ascii_case("fleetd") && text_of(c).starts_with("UNBLOCKED:") && !text_of(c).starts_with(NOBODY)
    })?;
    let (was, is) = (words(&fleetd_bones::row_block::block_said(text_of(&comments[last]))?), words(&reason));
    let (both, all) = (was.intersection(&is).count(), was.union(&is).count());
    (all > 0 && both * 10 >= all * 6).then(|| format!("{id} is not blocked by that any more: {}. Act on the answer; if something new is missing, say what and from whom. Nothing was written",
        text_of(answer).trim_start_matches("UNBLOCKED:").trim().trim_end_matches('.')))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_798_357_000.0;

    fn row(v: Value) -> Row {
        v.as_object().unwrap().clone()
    }

    fn around<'a>(owners: &'a [String], is_lead: &'a dyn Fn(&str) -> bool) -> Around<'a> {
        Around { now: NOW, owners, is_lead, proposed: false }
    }

    fn end(r: &Row) -> Option<(String, Act)> {
        let block = fleetd_bones::row_block::active_block(r, &[], |by| by == "lead-seat" || by == "seat-a")?;
        let owners = ["sam".to_owned()];
        end_of(r, &block, &around(&owners, &|by| by == "lead-seat"))
    }

    fn blocked(reason: &str, ago: f64, later: &[(&str, &str)]) -> Row {
        let mut comments = vec![json!({"by": "seat-a", "at": NOW - ago, "text": format!("BLOCKED: {reason}")})];
        comments.extend(later.iter().map(|(by, text)| json!({"by": by, "at": NOW - ago + 10.0, "text": text})));
        row(json!({"id": "task/7", "state": "open", "owner": "seat-a", "title": "a page", "comments": comments}))
    }

    /// danger: money: a block that waits for the owner, a payment, a login or a deletion was ended by the clock or by a teammate
    #[test]
    fn what_is_the_owners_own_is_never_ended_by_time_or_by_a_teammate() {
        for reason in [
            "waits for Sam's yes", "waits for sam", "Sams phone is needed", "waits on the owner",
            "waits for the payment to go through", "needs the login of seat-b", "the deletion of the old disk",
            "waits for deletions to be confirmed", "Stripe refund check", "needs sign-in",
            "waits for seat-b\nThen Sam says which.", "waits for seat-b\nIts last step is a deletion.",
        ] {
            let mut r = blocked(reason, 90_000.0, &[("lead-seat", "go on"), ("seat-b", "done")]);
            r.insert("after".into(), json!(["at:2026-12-27T00:00:00Z"]));
            r.insert("after_freed".into(), json!(NOW - 10.0));
            r.insert("clock_move".into(), json!({"by": "lead-seat", "at": NOW - 5.0}));
            assert_eq!(end(&r), None, "{reason}");
        }
        for (key, value) in [("labels", json!(["waits:owner"])), ("title", json!("Delete the old copies")), ("standdown", json!({"by": "sam", "reason": "rest", "ts": 1.0})), ("refs", json!(["owner-words:1"]))] {
            let mut r = blocked("waits for seat-b", 90_000.0, &[("lead-seat", "go on"), ("seat-b", "done")]);
            r.insert(key.into(), value);
            r.insert("after".into(), json!(["task/1"]));
            r.insert("after_freed".into(), json!(NOW - 10.0));
            r.insert("clock_move".into(), json!({"by": "lead-seat", "at": NOW - 5.0}));
            assert_eq!(end(&r), None, "{key}");
        }
        // One that time had ended before its second line was read comes back at once, and stands with that line.
        let owners = ["sam".to_owned()];
        let mut r = blocked("waits for seat-b\nThen Sam says which.", 90_000.0, &[("fleetd", "UNBLOCKED: nobody answered within 1 h. It waited with: \"waits for seat-b\". Do what does not need it")]);
        let back = back_of(&r, None, &around(&owners, &|_| false)).unwrap();
        r["comments"].as_array_mut().unwrap().push(json!({"by": "fleetd", "at": NOW - 80_000.0, "text": back}));
        assert_eq!(end(&r), None, "{back}");
        for by in ["sam", "owner"] {
            let mut r = row(json!({"id": "task/7", "state": "open", "owner": "seat-a", "title": "a page", "comments": [
                {"by": by, "at": NOW - 90_000.0, "text": "BLOCKED: hold until Tuesday"},
                {"by": "lead-seat", "at": NOW - 10.0, "text": "go on"}
            ], "after": ["task/1"], "after_freed": NOW - 5.0, "clock_move": {"by": "lead-seat", "at": NOW - 5.0}}));
            assert_eq!(end(&r), None, "authored by {by}");
            r["comments"].as_array_mut().unwrap().push(json!({"by": "sam", "at": NOW - 1.0, "text": "go ahead"}));
            if by != "sam" {
                assert!(end(&r).is_some_and(|(_, act)| act == Act::Answered));
            }
        }
        assert!(is_owner_guarded(&row(json!({"id": "task/7", "title": "a page"})), "waits for task/24648: then sam approves payment", "seat-a", &["sam".to_owned()]));
        assert!(end(&blocked("waits for Sam's yes", 90_000.0, &[("sam", "yes")])).is_some_and(|(_, act)| act == Act::Answered));
    }

    #[test]
    fn a_block_ends_at_the_answer_of_the_one_it_names_or_of_the_lead_and_at_its_bound() {
        let answered = |later: &[(&str, &str)]| end(&blocked("fleet-demoxb-claude must read it", 60.0, later)).map(|(text, _)| text);
        assert!(answered(&[("fleet-demoxb-claude", "read: fine")]).unwrap().starts_with("UNBLOCKED: fleet-demoxb-claude has answered: \"read: fine\""));
        assert!(answered(&[("lead-seat", "end it")]).is_some());
        let mut told = blocked("fleet-demoxb-claude must read it", 60.0, &[("lead-seat", "end it, no deletion is in it")]);
        told.insert("note".into(), json!("end it, no deletion is in it"));
        assert!(end(&told).is_some());
        for nobody in [("fleet-demobc-claude-32", "read"), ("seat-a", "a note of its own"), ("fleetd", "free"), ("fleet-demoxb-claude", "Still waiting for a machine")] {
            assert_eq!(answered(&[nobody]), None, "{nobody:?}");
        }
        assert_eq!(end(&blocked("fleet-demoxb-claude must read it", 3500.0, &[])), None);
        let first = end(&blocked("fleet-demoxb-claude must read it", 3700.0, &[])).unwrap();
        assert!(first.1 == Act::Trial && first.0.contains("fleet-demoxb-claude must read it"), "{first:?}");
    }

    #[test]
    fn a_trial_that_brings_nothing_puts_the_block_back_and_the_third_asks_the_lead() {
        let owners = ["sam".to_owned()];
        let is_lead = |by: &str| by == "lead-seat";
        let around = around(&owners, &is_lead);
        let mut r = blocked("fleet-demoxb-claude must read it", 50_000.0, &[]);
        let say = |r: &mut Row, by: &str, ago: f64, text: &str| r["comments"].as_array_mut().unwrap().push(json!({"by": by, "at": NOW - ago, "text": text}));
        let first = end(&r).unwrap().0;
        say(&mut r, "fleetd", 40_000.0, &first);
        assert!(trial_of(&r, None) && trial_of(&r, Some(NOW - 45_000.0)) && !trial_of(&r, Some(NOW - 39_000.0)));
        assert_eq!(back_of(&r, Some(NOW - 45_000.0), &around), None, "that helper came before the trial");
        say(&mut r, "seat-a", 38_000.0, "nothing to do here");
        let back = back_of(&r, Some(NOW - 39_000.0), &around).unwrap();
        assert!(back.starts_with("BLOCKED: fleet-demoxb-claude must read it\n") && back.contains("nothing to do here"), "{back}");
        let mut answered = r.clone();
        say(&mut answered, "fleet-demoxb-claude", 37_000.0, "read: fine");
        assert_eq!(back_of(&answered, Some(NOW - 39_000.0), &around), None);
        // One that was the owner's own comes back at once, with no helper; once it is lifted by a word, nothing brings it back.
        let mut his = blocked("the refund", 50_000.0, &[("fleetd", &first.replace("fleet-demoxb-claude must read it", "the refund"))]);
        assert!(back_of(&his, None, &around).unwrap().starts_with("BLOCKED: the refund\n"));
        say(&mut his, "sam", 10.0, "UNBLOCKED: it is paid");
        assert_eq!(back_of(&his, None, &around), None);

        // Back, it stands four times as long, its owner's later note is no answer, and the one it names still ends it.
        let mut young = r.clone();
        say(&mut young, "fleetd", 14_300.0, &back);
        say(&mut young, "seat-a", 100.0, "a note of its own");
        assert_eq!(end(&young), None);
        say(&mut young, "fleet-demoxb-claude", 50.0, "read: fine");
        assert_eq!(end(&young).unwrap().1, Act::Answered);
        say(&mut r, "fleetd", 14_500.0, &back);
        assert_eq!(end(&r).unwrap().1, Act::Trial);

        for ago in [10_000.0, 9_000.0] {
            say(&mut r, "fleetd", ago, &first);
            say(&mut r, "fleetd", ago - 500.0, &back);
        }
        let (line, act) = end(&r).unwrap();
        assert!(act == Act::Asks && line.contains("3 helpers") && line.contains("fleet-demoxb-claude must read it"), "{line}");
    }
}
