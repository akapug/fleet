//! Only money, logins, deletions, one-way migrations, wishes of the owner (`owner-ask`, `waits:owner`, owner-owned,
//! `second_time`), other-project rows, and incomplete rows still park as a look-first `close_proposal`. For
//! `owner-ask` rows, [`wake_lead`] still sends one keyed DM to the project's lead the same minute the proposal lands.

use crate::handoff;
use crate::verbs::tagged_project;
use crate::ledger::Row;
use serde_json::{json, Value};

/// Post-commit hint for the planner. Only the task id travels; the current row decides eligibility.
pub const PUBLISHED: &str = "task.close_proposal";

pub(crate) const ENDED_LOOK_OWED: &str = "ended, look owed";
pub const ENDED_LOOK_DROPPED: &str = "dropped";
/// Window within which another model family looks at a provisionally ended task (1 day).
pub(crate) const LOOK_WINDOW_S: f64 = 86_400.0;
pub const EVENT_LOOK_DROP_S: f64 = 30.0 * 86_400.0;

fn look_state(row: &Row) -> Option<&str> {
    row.get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("state"))
        .and_then(Value::as_str)
}

/// The event an `"ended, look owed"` row waits on (from a post-live `"NOT SEEN because: <event>"` comment), if any.
pub fn look_event(row: &Row) -> Option<&str> {
    row.get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("look_event"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Whether `text` carries `"EVENT CAME: ..."` at the start of the comment or any line (case-insensitive).
fn has_event_came_line(text: &str) -> bool {
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    text.lines().any(|line| {
        let stripped = line.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
        stripped.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("event came:"))
    })
}

fn look_event_ready_at(
    row: &Row,
    seat_aliases: Option<&std::collections::BTreeMap<String, String>>,
) -> Option<f64> {
    let close_at = look_owed_at(row);
    if look_event(row).is_none() {
        return Some(close_at);
    }
    if let Some(at) = row
        .get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("event_came_at"))
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
    {
        return Some(at);
    }
    let closer = row
        .get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("by"))
        .and_then(Value::as_str)
        .or_else(|| row.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
        .unwrap_or("")
        .trim();
    let comments = row.get("comments").and_then(Value::as_array)?;
    comments
        .iter()
        .filter_map(|c| {
            let at = c.get("at").and_then(Value::as_f64).filter(|t| t.is_finite())?;
            if at <= close_at {
                return None;
            }
            let text = c.get("text").and_then(Value::as_str)?;
            if has_event_came_line(text) {
                return Some(at);
            }
            let by = c.get("by").and_then(Value::as_str).unwrap_or("").trim();
            let same_closer = !closer.is_empty()
                && match seat_aliases {
                    Some(aliases) => fleetd_bones::seat_passes::lifecycle::same_seat(by, closer, aliases),
                    None => by.eq_ignore_ascii_case(closer),
                };
            (same_closer && crate::resident::liveseen::is_proved_seen_comment(row, text)).then_some(at)
        })
        .reduce(f64::min)
}

pub fn look_event_ready_with_aliases(
    row: &Row,
    seat_aliases: Option<&std::collections::BTreeMap<String, String>>,
) -> bool {
    look_event_ready_at(row, seat_aliases).is_some()
}

/// [`look_event_ready_with_aliases`] without rename aliases.
pub fn look_event_ready(row: &Row) -> bool {
    look_event_ready_at(row, None).is_some()
}

/// Epoch seconds when a look-ready row became owed a look (for non-event rows, `look_owed_at`; for event-came rows,
/// the timestamp of the unlocking post-close comment).
pub fn look_ready_at(row: &Row) -> f64 {
    look_event_ready_at(row, None).unwrap_or_else(|| look_owed_at(row))
}

/// Whether `row` is a closed event-waiting `"ended, look owed"` task that has waited 30 days without the event.
pub fn look_event_expired(row: &Row, now: f64) -> bool {
    if !crate::record::closed(row)
        || look_state(row) != Some(ENDED_LOOK_OWED)
        || look_event(row).is_none()
        || look_event_ready(row)
    {
        return false;
    }
    let at = look_owed_at(row);
    at > 0.0 && now.is_finite() && now - at >= EVENT_LOOK_DROP_S
}

/// One-line drop notice for an event-waiting look that passed 30 days without the event (or was already dropped).
pub fn look_drop_line(row: &Row, now: f64) -> Option<String> {
    if !crate::record::closed(row) {
        return None;
    }
    if look_state(row) == Some(ENDED_LOOK_DROPPED) {
        if let Some(line) = row
            .get("closed")
            .and_then(|c| c.get("look"))
            .and_then(|l| l.get("drop_line"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(line.to_owned());
        }
        let id = crate::record::s(row, "id");
        let ev = look_event(row).unwrap_or("event never arrived");
        return Some(format!("{id}: dropped from owed looks after 30 days without event ({ev})"));
    }
    if !look_event_expired(row, now) {
        return None;
    }
    let id = crate::record::s(row, "id");
    let ev = look_event(row)?;
    Some(format!("{id}: dropped from owed looks after 30 days without event ({ev})"))
}

/// Whether `row` is a closed task still owing a look at `now` (drops event-waiting rows after 30 days).
pub fn provisional_look_owed_at(row: &Row, now: f64) -> bool {
    crate::record::closed(row) && look_state(row) == Some(ENDED_LOOK_OWED) && !look_event_expired(row, now)
}

/// Whether `row` is a closed task currently marked `"ended, look owed"` and still owed now.
pub fn provisional_look_owed(row: &Row) -> bool {
    provisional_look_owed_at(row, crate::clock::now())
}

/// Whether a post-close look comment (`SEEN:` or `"still broken"` / wrong-end) may act on `row`.
pub(crate) fn can_apply_look_comment(row: &Row) -> bool {
    crate::record::closed(row) && matches!(look_state(row), Some(ENDED_LOOK_OWED | ENDED_LOOK_DROPPED))
}

/// Epoch seconds when a provisionally closed row's look became owed (oldest-first sort key for `run next`).
pub fn look_owed_at(row: &Row) -> f64 {
    row.get("closed")
        .and_then(|c| c.get("look"))
        .and_then(|l| l.get("at"))
        .and_then(Value::as_f64)
        .or_else(|| row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64))
        .or_else(|| row.get("at").and_then(Value::as_f64))
        .filter(|t| t.is_finite())
        .unwrap_or(0.0)
}

/// Drop one expired event-waiting `"ended, look owed"` row in the native task record, recording the one-line drop
/// on the row (`closed.look.state = "dropped"`, `drop_line`, and one comment). Idempotent.
/// native-only: the 30-day drop's write: only the native record stamps a row's rev, `closed.look.state = \"dropped\"`, and drop comment under the record's writer lock (`r.full`/`publish`), as `lookrun.rs::write_comment` and `notwhole.rs::reopen_stale` do; the pass's rows are `Tasks`' union view
pub fn drop_expired_look_in_record(
    root: &std::path::Path,
    settings: &crate::settings::Settings,
    id: &str,
    now: f64,
) -> Result<Option<String>, String> {
    use crate::record::{Expect, Record};
    let by = "liveseen";
    let store = crate::custody::Store::open(root, settings);
    store.task_write(id, by, "comment", || {
        let mut rec = Record::open(root, settings.clone())?;
        rec.locked(|r| {
            let Some(current) = r.full(id)? else { return Ok((None, false)) };
            if !look_event_expired(&current, now) {
                return Ok((None, false));
            }
            let Some(line) = look_drop_line(&current, now) else { return Ok((None, false)) };
            let mut next = current.clone();
            if let Some(look) = next
                .get_mut("closed")
                .and_then(Value::as_object_mut)
                .and_then(|c| c.get_mut("look"))
                .and_then(Value::as_object_mut)
            {
                look.insert("state".into(), json!(ENDED_LOOK_DROPPED));
                look.insert("dropped_at".into(), json!(now));
                look.insert("drop_line".into(), json!(line));
            }
            let comments = next.entry("comments").or_insert_with(|| json!([]));
            comments
                .as_array_mut()
                .ok_or_else(|| format!("{id}: malformed comments"))?
                .push(json!({"by": by, "text": line, "at": now}));
            crate::verbs::stamp(&mut next, "comment", by, json!(line), now);
            let rev = next.get("rev").and_then(Value::as_u64).unwrap_or(0);
            next.insert("rev".into(), Value::from(rev + 1));
            next.insert("touched".into(), Value::from(now));
            r.publish(next, Expect::Row(&current))?;
            Ok((Some(line), true))
        })
    })
}

/// Sweep `rows` and drop every expired event-waiting `"ended, look owed"` native row past 30 days with one line.
pub fn drop_expired_event_looks(
    root: &std::path::Path,
    settings: &crate::settings::Settings,
    rows: &std::collections::BTreeMap<String, std::sync::Arc<Row>>,
    now: f64,
) -> Result<Vec<String>, String> {
    let mut dropped = Vec::new();
    for (id, row) in rows {
        if !look_event_expired(row, now) {
            continue;
        }
        if let Some(line) = drop_expired_look_in_record(root, settings, id, now)? {
            dropped.push(line);
        }
    }
    Ok(dropped)
}

/// Precomputed family comparison for a post-close look comment (computed outside the writer lock).
pub(crate) struct LookCheck {
    pub looker_family: Option<String>,
    pub other_family: bool,
    /// The row is no money, login, delete or owner's-ask look, so a test run is a look too.
    pub test_counts: bool,
}

/// Outcome of applying a comment written onto a closed `"ended, look owed"` row.
pub(crate) enum LookOutcome {
    Reopened { closer: String, reason: String },
    Looked,
    EventCame,
    Waits { event: String },
    Note,
    StillOwed { why: &'static str },
    None,
}

/// Apply a post-close look comment on an `"ended, look owed"` row (reusing the existing comment stream, no second list): - A wrong-end look (`NOT SEEN:`, `NOT MET:`, `SEEN IN PART`, `WRONG END:`, line-anchored `still broken`) opens the row again by itself with the reason and records `reopened_wrong_end` + increments `wrong_end_reopens`.
pub(crate) fn apply_look_comment(
    row: &mut Row,
    by: &str,
    note: &str,
    now: f64,
    check: &LookCheck,
) -> LookOutcome {
    if !can_apply_look_comment(row) {
        return LookOutcome::None;
    }
    if let Some(reason) = crate::resident::liveseen::wrong_end_reason(note) {
        let waits = crate::resident::liveseen::is_because_reason(&reason);
        if let Some(event) = waits.then(|| crate::resident::liveseen::not_seen_because_event(note)).flatten() {
            if look_state(row) == Some(ENDED_LOOK_OWED) {
                if let Some(look) = row.get_mut("closed").and_then(|c| c.get_mut("look")).and_then(Value::as_object_mut) {
                    look.insert("look_event".into(), json!(event));
                    look.remove("event_came_at");
                    look.remove("event_came_by");
                }
            }
            return LookOutcome::Waits { event };
        }
        let closer = record_reopen_of_provisional(row, by, check.looker_family.as_deref(), &reason, now);
        row.insert("state".into(), Value::from("open"));
        if !reason.is_empty() {
            row.insert("next".into(), Value::from(reason.as_str()));
            row.insert("next_at".into(), Value::from(now));
        }
        row.remove("close_proposal");
        crate::resident::after::clear_wait(row);
        return LookOutcome::Reopened { closer, reason };
    }
    if crate::resident::liveseen::not_prefix_note(note) {
        return LookOutcome::Note;
    }
    if check.other_family && crate::resident::liveseen::is_proved_look(row, note, check.test_counts) {
        if let Some(look) = row
            .get_mut("closed")
            .and_then(Value::as_object_mut)
            .and_then(|c| c.get_mut("look"))
            .and_then(Value::as_object_mut)
        {
            look.insert("state".into(), json!("looked"));
            look.insert("looked_by".into(), json!(by));
            if let Some(fam) = check.looker_family.as_deref() {
                look.insert("looked_family".into(), json!(fam));
            }
            look.insert("looked_at".into(), json!(now));
        }
        return LookOutcome::Looked;
    }
    if look_state(row) == Some(ENDED_LOOK_OWED) && look_event(row).is_some() {
        let already = row
            .get("closed")
            .and_then(|c| c.get("look"))
            .and_then(|l| l.get("event_came_at"))
            .and_then(Value::as_f64)
            .is_some();
        let closer = row
            .get("closed")
            .and_then(|c| c.get("look"))
            .and_then(|l| l.get("by"))
            .and_then(Value::as_str)
            .or_else(|| row.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        let closer_seen = !closer.is_empty()
            && by.trim().eq_ignore_ascii_case(closer)
            && crate::resident::liveseen::is_proved_seen_comment(row, note);
        if !already && (has_event_came_line(note) || closer_seen) {
            if let Some(look) = row
                .get_mut("closed")
                .and_then(Value::as_object_mut)
                .and_then(|c| c.get_mut("look"))
                .and_then(Value::as_object_mut)
            {
                look.insert("event_came_at".into(), json!(now));
                look.insert("event_came_by".into(), json!(by));
                look.insert("due_by".into(), json!(now + LOOK_WINDOW_S));
            }
            return LookOutcome::EventCame;
        }
    }
    if look_state(row) == Some(ENDED_LOOK_OWED) {
        if crate::resident::liveseen::seen_lack(row, note).is_some() {
            return LookOutcome::None;
        }
        let why = if crate::resident::liveseen::is_proved_look(row, note, check.test_counts) {
            "another model family must look"
        } else {
            "comment did not begin with SEEN:"
        };
        return LookOutcome::StillOwed { why };
    }
    LookOutcome::None
}

/// Record that an `"ended, look owed"` close was opened again (either automatically by a wrong-end comment or via
/// `fab task reopen`), returning the seat that had closed it.
pub(crate) fn record_reopen_of_provisional(
    row: &mut Row,
    by: &str,
    family: Option<&str>,
    reason: &str,
    now: f64,
) -> String {
    let closer = row
        .get("closed")
        .and_then(|c| c.get("by"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let closed_at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64);
    if let Some(look) = row
        .get_mut("closed")
        .and_then(Value::as_object_mut)
        .and_then(|c| c.get_mut("look"))
        .and_then(Value::as_object_mut)
    {
        look.insert("state".into(), json!("reopened"));
        look.insert("reopened_by".into(), json!(by));
        if let Some(fam) = family {
            look.insert("reopened_family".into(), json!(fam));
        }
        look.insert("reopened_at".into(), json!(now));
        look.insert("reason".into(), json!(reason));
    }
    let mut stamp = json!({
        "by": by,
        "at": now,
        "reason": reason,
        "closed_by": closer,
    });
    if let Some(fam) = family {
        stamp["family"] = json!(fam);
    }
    if let Some(at) = closed_at {
        stamp["closed_at"] = json!(at);
    }
    row.insert("reopened_wrong_end".into(), stamp);
    let prev = row.get("wrong_end_reopens").and_then(Value::as_u64).unwrap_or(0);
    row.insert("wrong_end_reopens".into(), json!(prev + 1));
    row.insert("reopen_at".into(), json!(now));
    closer
}

/// Tell the project's lead, once, that `id` carries a close proposal an owner-ask row cannot wait on. Returns the line
/// the caller prints about it, or None when the row carries no owner-ask label (every other row's way in is the lead's
/// digest, `stale::proposals`).
///
/// The lead is the project's authored lead (`Tasks::project_lead`, the read `resident::ownerwait` composes with); the
/// text is the caller's own answer line, so what the seat read and what the lead is told are the same words.
pub(crate) fn wake_lead(t: &crate::Tasks, row: &Row, project: Option<&str>, id: &str, said: &str) -> Option<String> {
    let label = fleetd_infra::owner_wait::OWNER_ASK_LABEL;
    if !crate::resident::ownerwait::is_owner_ask(row, label) {
        return None;
    }
    // The project `close::decide` resolved, else the row's own label; both read through the row's own fields.
    let project = project
        .map(str::to_owned)
        .or_else(|| tagged_project(row).map(str::to_owned))
        .filter(|p| !p.trim().is_empty());
    let Some(project) = project else {
        return Some(format!("  {id} carries the {label} label and names no project, so it names no lead: name one with fab task update {id} --project NAME --because TEXT"));
    };
    let Ok(lead) = t.lead_now(&project) else {
        return Some(format!("  {project}'s lead did not read, so {id} is NOT told; tell it yourself"));
    };
    let lead = lead.trim().to_owned();
    if lead.is_empty() {
        return Some(format!("  {project} has no registered lead, so {id} is NOT told; name one: fleet team set {project} --add SEAT:lead:FAMILY --reason TEXT --apply"));
    }
    let owner = row.get("owner").and_then(Value::as_str).unwrap_or("");
    if lead.eq_ignore_ascii_case(owner) {
        return Some(format!("  you are {project}'s lead and hold {id}, so nobody else is told: repeat the close yourself"));
    }
    let at = row.get("close_proposal").and_then(|p| p.get("at")).and_then(Value::as_f64).unwrap_or(0.0);
    Some(handoff::post_with(
        t,
        &lead,
        &format!("{said} (proposal filed {at} by {}, for {project})", row.get("by").and_then(Value::as_str).unwrap_or("an unnamed seat")),
    ))
}

/// The DM `(owner, text)` to send once after a criteria update ends a pending close proposal whose
/// reason no longer matches the row's current criteria. Unowned rows and self-updates tell nobody
/// (matching `handoff::tell_new_owner` and `report::filed_tell`, rename-aware via `same_seat`).
pub(crate) fn ended_by_criteria_tell(root: &std::path::Path, row: &Row, by: &str) -> Option<(String, String)> {
    let owner = crate::record::owner_of(row);
    if owner.is_empty() || owner.eq_ignore_ascii_case("unowned") {
        return None;
    }
    let seat_aliases = fleetd_seats::record::current_names(root);
    if fleetd_bones::seat_passes::lifecycle::same_seat(owner, by, &seat_aliases) {
        return None;
    }
    let id = crate::record::s(row, "id");
    let list: Vec<&str> = row
        .get("criteria")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect();
    Some((
        owner.to_owned(),
        format!(
            "[ACT] {id}: {by} updated done criteria, so the pending close proposal ended because its reason no longer matches; close again citing each criterion: {}",
            list.join("; ")
        ),
    ))
}

pub(crate) fn proposal_stands(row: &Row, now: f64, root: Option<&std::path::Path>) -> bool {
    let proj = tagged_project(row)
        .or_else(|| row.get("close_proposal").and_then(|p| p.get("project")).and_then(Value::as_str));
    fleetd_bones::seat_passes::lifecycle::close_proposal_stands(row, now, |by| {
        root.is_some_and(|r| crate::actuator::is_project_lead(r, proj, by))
    })
}

pub fn proposal_unanswered(
    row: &Row,
    root: Option<&std::path::Path>,
    seat_aliases: &std::collections::BTreeMap<String, String>,
) -> bool {
    let proj = tagged_project(row)
        .or_else(|| row.get("close_proposal").and_then(|p| p.get("project")).and_then(Value::as_str));
    fleetd_bones::seat_passes::lifecycle::close_proposal_unanswered(row, seat_aliases, |by| {
        root.is_some_and(|r| crate::actuator::is_project_lead_with_aliases(r, proj, by, seat_aliases))
    })
}

pub(crate) fn is_look_first_proposal(row: &Row, owners: &[String]) -> bool {
    if row
        .get("close_proposal")
        .and_then(|p| p.get("look_first"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    if fleetd_infra::owner_wait::marked_waits_on_owner(&Value::Object(row.clone()))
        || crate::secondtime::opened_here(row)
        || row
            .get(crate::secondtime::FIELD)
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty())
        || crate::verbs::close::names_owner_words_record(row, owners)
    {
        return true;
    }
    for key in ["labels", "dangers"] {
        if let Some(items) = row.get(key).and_then(Value::as_array) {
            for word in items.iter().filter_map(Value::as_str) {
                if word.trim().eq_ignore_ascii_case("owner-ask")
                    || crate::verbs::close::restricted_label(word)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Money, logins, secrets and deletions, as a row's words say them.
pub(crate) const RESTRICTED_WORDS: [&str; 15] = [
    "money", "login", "logins", "credential", "credentials", "secret", "secrets",
    "delete", "deletes", "deletion", "password", "passwords", "billing", "payment", "payments",
];

pub fn is_restricted_look(row: &Row, owners: &[String]) -> bool {
    is_restricted(row, owners, &["title", "next", "note", "criterion"])
}

/// [`is_restricted_look`] by what the row is, without its `note`: that is the text of its last event, so a comment that
/// only mentions a deletion would make it another row.
pub(crate) fn is_restricted_row(row: &Row, owners: &[String]) -> bool {
    is_restricted(row, owners, &["title", "next", "criterion"])
}

fn is_restricted(row: &Row, owners: &[String], texts: &[&str]) -> bool {
    if is_look_first_proposal(row, owners) || crate::resident::lookrun::is_owner_row(row, owners) {
        return true;
    }
    let has_any = |text: &str| {
        let low = text.to_ascii_lowercase();
        RESTRICTED_WORDS.iter().any(|w| crate::verbs::close::has_word_bounded(&low, w))
    };
    for key in texts {
        if row.get(*key).and_then(Value::as_str).is_some_and(has_any) {
            return true;
        }
    }
    for key in ["criteria", "labels", "dangers"] {
        if row
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(has_any)
        {
            return true;
        }
    }
    false
}