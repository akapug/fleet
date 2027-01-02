
use crate::argv::{Opt, Parsed};
use crate::goals::{self, Stop};
use crate::record::{closed, s, Expect, Record, Row};
use crate::settings::{Settings, FIELD_MAX};
use fleetd_infra::intent::PRIORITIES;
use crate::text::{collapse, repr};
use crate::verbs::{self, flag, obj, said, stamp, switch, Done};
use fleetd_infra::duty::Roster;
use serde_json::{json, Map, Value};
use std::path::Path;

pub(crate) const OPTS: [Opt; 21] = [
    Opt("--priority", "priority", true, false),
    Opt("--project", "project", true, false),
    Opt("--due", "due", true, false),
    Opt("--recheck", "recheck", true, false),
    Opt("--waits-for", "waits_for", true, false),
    Opt("--after", "after", true, false),
    Opt("--add-label", "add_label", true, false),
    Opt("--remove-label", "remove_label", true, false),
    Opt("--because", "because", true, false),
    Opt("--do", "do", true, false),
    Opt("--where", "where", true, false),
    Opt("--takes", "takes", true, false),
    Opt("--if-not", "if_not", true, false),
    Opt("--tried", "tried", true, false),
    // What is different this time, owed by a card that changes on a row he has answered (`fleet decide file`'s name for it).
    Opt("--asked-before", "asked_before", true, false),
    Opt("--ref", "ref", true, false),
    Opt("--replace-criterion", "replace_criteria", true, false),
    // What done is, ADDED to the row (never replaced, so a close's words cannot be loosened): the way a row filed
    // without it is made whole, alone or beside --ref.
    Opt("--criterion", "criteria", true, false),
    Opt("--intent", "intent", true, false),
    Opt("--look", "look", true, false),
    Opt("--look-must", "look_must", true, false),
];

/// Every repeatable option dest `fab task update` parses: the label edits AND the ref paths. `scan` collects an
/// append dest into a list (`push_field`) and any other dest into a scalar; `label_lists` reads `add_label`/
/// `remove_label` as a list, so a label edit parsed without its append dest reads as no edit at all. One set names
/// both, so a verb call cannot drop one while keeping the other.
pub(crate) const UPDATE_APPENDS: [&str; 6] = ["add_label", "remove_label", "ref", "criteria", "replace_criteria", "after"];

/// Maximum length of a user task/goal label.
const LABEL_MAX: usize = 64;

pub(crate) const OWN_PROJECT: &str = "fleet";

/// argparse's `choices=` for --priority (`intent::PRIORITIES`) and for --intent, whose words are
/// the one copy's (fleetd-infra `intent::INTENTS`): the words a row may state are the words every reader knows.
pub(crate) fn refused_choice(dest: &str, value: &str) -> Option<String> {
    if dest == "intent" && fleetd_infra::intent::read(value).is_none() {
        return Some(format!("invalid choice: {} (choose from probe = local, never ships, or scale = meant to ship)", repr(value)));
    }
    if dest != "priority" || PRIORITIES.contains(&value) {
        return None;
    }
    let ranks: Vec<String> = PRIORITIES.iter().map(|p| repr(p)).collect();
    Some(format!("invalid choice: {} (choose from {})", repr(value), ranks.join(", ")))
}

pub(crate) fn because(got: &Parsed) -> String {
    collapse(flag(&got.opts, "because").unwrap_or(""))
}

pub(crate) fn clock_asked(got: &Parsed) -> bool {
    got.opts.contains_key("due") || got.opts.contains_key("recheck")
}

pub(crate) fn labels_asked(got: &Parsed) -> bool {
    got.opts.contains_key("add_label") || got.opts.contains_key("remove_label")
}

/// The criteria `--criterion` named, in order. Empty when not asked.
pub(crate) fn criteria_asked(got: &Parsed) -> Vec<String> {
    got.opts.get("criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

pub(crate) fn replace_criterion_asked(got: &Parsed) -> Vec<String> {
    got.opts.get("replace_criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// The words `--after` named. Empty when not asked.
pub(crate) fn after_asked(got: &Parsed) -> Vec<&str> {
    got.opts.get("after").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
}

pub(crate) fn unwait_asked(got: &Parsed) -> bool {
    !clock_asked(got) && flag(&got.opts, "waits_for").is_some_and(|w| w.trim() == "none")
}

pub(crate) fn correction(got: &Parsed) -> Option<&'static str> {
    if !criteria_asked(got).is_empty() || !replace_criterion_asked(got).is_empty() {
        return Some("criteria");
    }
    if !ref_asked(got).is_empty() {
        return Some("ref");
    }
    got.opts.contains_key("intent").then_some("intent")
}

/// The rows the ref leg asks for: the paths `--ref` named, in order. Empty when the leg is not asked.
pub(crate) fn ref_asked(got: &Parsed) -> Vec<String> {
    got.opts.get("ref").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn clean_label(raw: &str) -> Result<String, String> {
    if raw.chars().any(char::is_control) {
        return Err(format!("invalid label {}: control characters are not allowed", repr(raw)));
    }
    let t = raw.trim();
    if t.is_empty() {
        return Err("label must be non-empty".into());
    }
    if t.len() > LABEL_MAX {
        return Err(format!("label {} exceeds {LABEL_MAX} characters", repr(t)));
    }
    if !t.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)) {
        return Err(format!(
            "invalid label {}: use only letters, digits, '.', '_', ':', '-'",
            repr(t)
        ));
    }
    if t == crate::settings::QA_LABEL {
        return Err(format!(
            "label {} is managed by the QA hold; use `fab task observed` to clear it",
            repr(t)
        ));
    }
    Ok(t.to_owned())
}

/// Validate, trim, deduplicate, and check add/remove label conflicts in-place on `fields`.
pub(crate) fn validate_labels(fields: &mut Map<String, Value>) -> Result<(), String> {
    let collect = |key: &str| -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        for item in fields.get(key).and_then(Value::as_array).into_iter().flatten() {
            let label = clean_label(item.as_str().unwrap_or(""))?;
            if !out.contains(&label) {
                out.push(label);
            }
        }
        Ok(out)
    };
    let add = collect("add_label")?;
    let remove = collect("remove_label")?;
    if let Some(both) = add.iter().find(|l| remove.contains(l)) {
        return Err(format!("label {} cannot be both added and removed in one update", repr(both)));
    }
    if fields.contains_key("add_label") {
        fields.insert("add_label".into(), Value::Array(add.into_iter().map(Value::from).collect()));
    }
    if fields.contains_key("remove_label") {
        fields.insert("remove_label".into(), Value::Array(remove.into_iter().map(Value::from).collect()));
    }
    Ok(())
}

pub(crate) fn label_lists(fields: &Map<String, Value>) -> (Vec<String>, Vec<String>) {
    let read = |key: &str| -> Vec<String> {
        fields
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    (read("add_label"), read("remove_label"))
}

pub(crate) fn label_args(got: &Parsed) -> (Vec<String>, Vec<String>) {
    label_lists(&got.opts)
}

const ONE_OF: &str = "--priority RANK, --project NAME, --due WHEN, --recheck DUR, label edits (--add-label/--remove-label), --ref PATH [--ref PATH]..., --criterion TEXT [--criterion TEXT]..., --replace-criterion TEXT [--replace-criterion TEXT]..., --intent probe|scale, --after task/N|live:SHA|at:STAMP|his:call|his:back|his:computer|none, --waits-for none, --do/--where/--takes/--if-not/--tried TEXT, or --look 'KIND ARG' --look-must 'PHRASE'";

pub(crate) fn checked(got: &mut Parsed, settings: &Settings) -> Result<(), String> {
    let labels = labels_asked(got);
    let refs = ref_asked(got);
    let criteria = criteria_asked(got);
    let replacing = replace_criterion_asked(got);
    let look = got.opts.contains_key("look");
    if !look && got.opts.contains_key("look_must") {
        return Err("--look-must needs --look 'KIND ARG'".into());
    }
    let asked = ["priority", "project", "due", "recheck", "intent"]
        .iter()
        .filter(|k| got.opts.contains_key(**k))
        .count()
        + usize::from(labels)
        + usize::from(!after_asked(got).is_empty())
        + usize::from(unwait_asked(got))
        + usize::from(!refs.is_empty() || !criteria.is_empty() || !replacing.is_empty())
        + usize::from(look);
    if asked != 1 {
        if look {
            return Err("update --look 'KIND ARG' --look-must 'PHRASE' --because TEXT cannot be combined with another edit".into());
        }
        if !criteria.is_empty() {
            return Err("update takes exactly one of --priority, --project, --due, --recheck, label edits (--add-label/--remove-label), --intent, or --criterion TEXT with --ref PATH".into());
        }
        if got.opts.contains_key("intent") {
            return Err("update takes exactly one of --priority, --project, --due, --recheck, label edits (--add-label/--remove-label), --ref PATH, or --intent probe|scale".into());
        }
        if !refs.is_empty() {
            return Err("update takes exactly one of --priority, --project, --due, --recheck, label edits (--add-label/--remove-label), or --ref PATH".into());
        }
        if labels {
            return Err("update takes exactly one of --priority, --project, --due, --recheck, or label edits (--add-label/--remove-label)".into());
        }
        let row = got.id.as_deref().unwrap_or("ID");
        return Err(format!(
            "update takes exactly one of {ONE_OF}, or `fleet step {row} --act TEXT` when the ask is a next step"
        ));
    }
    // Fault 4: the look's reading and its must are checked when the row is WRITTEN (one argument, nonempty must).
    if look {
        let reading = flag(&got.opts, "look").unwrap_or("");
        let must = flag(&got.opts, "look_must").unwrap_or("");
        crate::resident::lookrun::check_at_write(reading, must)?;
    }
    if labels {
        validate_labels(&mut got.opts)?;
    }
    let why = because(got);
    if look && why.is_empty() {
        return Err("--look needs --because TEXT naming why the reading changes".into());
    }
    if clock_asked(got) && why.is_empty() {
        return Err("--due or --recheck needs --because TEXT naming why the clock moves".into());
    }
    if got.opts.contains_key("intent") && why.is_empty() {
        return Err("--intent needs --because TEXT naming why the row's intent is corrected".into());
    }
    if !criteria.is_empty() {
        if why.is_empty() {
            return Err("--criterion needs --because TEXT naming why done is stated now".into());
        }
        let mut said: Vec<String> = Vec::new();
        for raw in &criteria {
            let text = crate::text::field(raw.trim());
            if text.is_empty() {
                return Err("--criterion names what done is".into());
            }
            if text.chars().count() > FIELD_MAX {
                return Err(format!("--criterion carries {} characters, over the {}-character bound", text.chars().count(), FIELD_MAX));
            }
            if !said.contains(&text) {
                said.push(text);
            }
        }
        got.opts.insert("criteria".into(), Value::Array(said.into_iter().map(Value::from).collect()));
    }
    let replace_criteria = replace_criterion_asked(got);
    if !replace_criteria.is_empty() {
        if why.is_empty() {
            return Err("--replace-criterion needs --because TEXT naming why done changes now".into());
        }
        let mut said: Vec<String> = Vec::new();
        for raw in &replace_criteria {
            let text = crate::text::field(raw.trim());
            if text.is_empty() {
                return Err("--replace-criterion names what done is".into());
            }
            if text.chars().count() > FIELD_MAX {
                return Err(format!("--replace-criterion carries {} characters, over the {}-character bound", text.chars().count(), FIELD_MAX));
            }
            if !said.contains(&text) {
                said.push(text);
            }
        }
        got.opts.insert("replace_criteria".into(), Value::Array(said.into_iter().map(Value::from).collect()));
    }
    if !refs.is_empty() {
        if why.is_empty() {
            return Err("--ref needs --because TEXT naming why the row's ref is corrected".into());
        }
        let mut validated: Vec<String> = Vec::new();
        for raw in &refs {
            // Accepts repo-relative paths and well-formed typed non-path refs (`mood:SEAT`, `meld:...`, `waits-on:...`)
            // while refusing bare/untyped non-path strings, URL schemes, and `claimed:` spoofing.
            let trimmed = raw.trim();
            let item = match crate::commitproof::validate_task_ref(raw) {
                Ok(crate::commitproof::TaskRef::Path(p) | crate::commitproof::TaskRef::Typed(p)) => p,
                // A slash word with no extension: only git can say it names a file, so the verb asks the row's
                // repositories before anything is written (`commitproof::untracked_ref`). Never override the
                // `FIELD_MAX` bound or whitespace/control-byte checks from `validate_task_ref`.
                Err(_)
                    if trimmed.chars().count() <= FIELD_MAX
                        && !trimmed.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
                        && crate::commitproof::slash_word(trimmed) =>
                {
                    trimmed.to_owned()
                }
                Err(refused) => return Err(refused),
            };
            if !validated.contains(&item) {
                validated.push(item);
            }
        }
        if validated.len() > crate::verbs::REFS_MAX {
            return Err(format!("a ref correction names {} refs, the most a record holds is {}", validated.len(), crate::verbs::REFS_MAX));
        }
        got.opts.insert("ref".into(), Value::Array(validated.into_iter().map(Value::from).collect()));
    }
    if let Some(rank) = flag(&got.opts, "priority") {
        if settings.exception_priorities.iter().any(|p| p == rank) && why.is_empty() {
            return Err(format!("--priority {rank} leaves the ledger gate's count (bones.goal.ledger_exception_priorities), so it needs --because TEXT naming who set it, why, and when to look again"));
        }
    }
    if let Some(project) = flag(&got.opts, "project").map(|p| p.trim().to_owned()) {
        if project.is_empty() {
            return Err("--project names the project the row moves to".into());
        }
        if why.is_empty() {
            return Err("--project needs --because TEXT naming why the row moves".into());
        }
        got.opts.insert("project".into(), Value::from(project));
    }
    Ok(())
}

pub(crate) fn moved_project(root: &Path, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("--project names the project the row moves to".into());
    }
    if name == OWN_PROJECT {
        return Ok(name.into());
    }
    // Through the front's file link when the root is a front's (fleetd_infra::fs::shared_target).
    let projects = match fleetd_infra::fs::shared_target(&root.join("registry.json")).and_then(|p| crate::custody::read_no_follow(&p)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(e) => return Err(unread(&crate::text::strerror(&e), name)),
        Ok(bytes) => match fleetd_infra::json::decode::<Value>(&bytes) {
            Ok(Value::Object(doc)) => doc.get("projects").cloned().unwrap_or(Value::Null),
            Ok(_) => return Err(unread("the registry document is not an object", name)),
            Err(e) => return Err(unread(&e.to_string(), name)),
        },
    };
    let mut names: Vec<String> = Vec::new();
    for (key, rec) in projects.as_object().into_iter().flatten() {
        names.push(key.clone());
        if let Some(n) = rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
            names.push(n.into());
        }
    }
    names.sort();
    names.dedup();
    if let Some(known) = names.iter().find(|n| n.as_str() == name) {
        return Ok(known.clone());
    }
    let today = crate::custodyserve::Today::of(root);
    if today.name(name) != name {
        return Ok(today.name(name).into());
    }
    let near = nearest(&names, name);
    let shown: Vec<&str> = names.iter().take(10).map(String::as_str).collect();
    let more = if names.len() > 10 { ", ..." } else { "" };
    Err(match near {
        Some(near) => format!(
            "unknown project {} (did you mean {}? the registry publishes: {}{more})",
            repr(name), repr(near), shown.join(", ")
        ),
        None => format!("unknown project {} (the registry publishes: {}{more})", repr(name), shown.join(", ")),
    })
}

/// The published name `name` most nearly reads as: the one with the smallest edit distance to it, when that distance
/// is small enough to be a misspelling of ONE name rather than a coincedence. A case-insensitive match counts as
/// distance 0 when the letters are the same and only the spelling differs.
fn nearest<'a>(names: &'a [String], name: &str) -> Option<&'a str> {
    let lower = name.to_lowercase();
    if let Some(exact) = names.iter().find(|n| n.to_lowercase() == lower) {
        return Some(exact);
    }
    let bound = (name.len() / 3).clamp(1, 4);
    let mut best: Option<(usize, &str)> = None;
    for candidate in names {
        let distance = distance(candidate, name);
        if distance > bound {
            continue;
        }
        if best.is_none_or(|(best_at, _)| distance < best_at) {
            best = Some((distance, candidate.as_str()));
        }
    }
    best.map(|(_, name)| name)
}

/// Levenshtein distance between two names, bounded above by `bound` (a name further than that is not a near one).
fn distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let mut prev: Vec<usize> = (0..=b.chars().count()).collect();
    for (i, ac) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.chars().count() + 1];
        for (j, bc) in b.chars().enumerate() {
            cur[j + 1] = if ac == bc { prev[j] } else { 1 + prev[j].min(prev[j + 1]).min(cur[j]) };
        }
        prev = cur;
    }
    prev[b.chars().count()]
}

fn unread(why: &str, name: &str) -> String {
    format!("the project registry is UNREAD (the reader FAILED, not a real hold): {why}; {} cannot be proven a project. Re-read with `fleet q projects` (or repair the registry file), or use the full id `task/N`, which always works.", repr(name))
}

/// Recheck the native task and its scope under the record lock, before editing it.
fn editable_row(r: &Record, id: &str, scope: Option<&str>) -> Result<Row, String> {
    let current = r.full(id)?.ok_or_else(|| format!("no task {id} in the native record or the routed task union"))?;
    if s(&current, "kind") != "task" {
        return Err(format!("{id} moved while it was read; run it again"));
    }
    if let Some(held) = current.get("scope").filter(|v| !v.is_null()) {
        if held.as_str() != scope {
            return Err("task belongs to a different native identity scope".into());
        }
    }
    Ok(current)
}

/// How many ended holds a row keeps in `standdown_history`, the oldest dropped first.
const HISTORY_KEEP: usize = 8;

/// `--until` as `fab task standdown` reads it: a future duration or UTC date, timestamp.
pub(crate) fn until_of(word: &str, now: f64) -> Result<f64, String> {
    crate::clock::parse_when(word, now)
        .filter(|u| *u > now && !crate::clock::iso(*u).is_empty())
        .ok_or_else(|| "--until must name a future UTC date, timestamp or duration (e.g. 4h)".to_owned())
}

/// The hold a row carries, when it carries one.
pub(crate) fn hold_of(row: &Row) -> Option<&Value> {
    row.get("standdown").filter(|v| !v.is_null())
}

/// The hold `fab task standdown ID REASON... --until WHEN` writes over the one `current` carries, if any.
pub(crate) fn hold_over(current: &Row, reason: &str, by: &str, until: Option<f64>, ends: Option<&str>, now: f64) -> Map<String, Value> {
    let old = hold_of(current).and_then(Value::as_object);
    let carried = |key: &str| old.and_then(|old| old.get(key)).filter(|v| !v.is_null());
    let reason = if reason.trim().is_empty() {
        carried("reason").and_then(Value::as_str).map(str::to_owned).unwrap_or_default()
    } else {
        reason.to_owned()
    };
    let same = old.map(|old| old.get("reason").and_then(Value::as_str).map(str::trim) == Some(reason.trim())).unwrap_or(false);
    let until = until.or_else(|| carried("until").and_then(|v| v.as_f64()));
    let ends = ends.map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned)
        .or_else(|| carried("ends").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned));
    // An unchanged reason is the same hold said again: it keeps the hand that set it and the time it was set.
    let (by, ts) = if same {
        (carried("by").cloned().unwrap_or_else(|| Value::from(by)), carried("ts").cloned().unwrap_or_else(|| Value::from(now)))
    } else {
        (Value::from(by), Value::from(now))
    };
    let mut hold = json!({"reason": reason, "until": until, "by": by, "ts": ts}).as_object().cloned().unwrap_or_default();
    if let Some(ends) = ends {
        hold.insert("ends".into(), Value::from(ends));
    }
    if let Some(old) = old {
        let mut size = reason.chars().count() + by.as_str().unwrap_or_default().chars().count() + "reason".len() + "by".len();
        for (key, carried) in [("lift", true), ("reason_test", same)] {
            if !carried { continue; }
            let Some(text) = old.get(key).filter(|v| !v.is_null()).and_then(Value::as_str).filter(|t| !t.trim().is_empty()) else { continue; };
            let adds = text.chars().count() + key.len();
            if size + adds > 4000 { continue; }
            size += adds;
            hold.insert(key.into(), Value::from(text));
        }
    }
    hold
}

/// `fab task standdown ID --end WHY`: the hold comes off `row` and stays in its history with who ended it, when and why.
pub(crate) fn end_hold(row: &mut Row, by: &str, why: &str, now: f64) -> Result<(), String> {
    let Some(hold) = hold_of(row).cloned() else { return Err("it is not stood down".into()); };
    let mut ended = hold.as_object().cloned().unwrap_or_default();
    ended.insert("ended_by".into(), Value::from(by));
    ended.insert("ended_at".into(), Value::from(now));
    ended.insert("ended_why".into(), Value::from(why));
    row.remove("standdown");
    let mut history: Vec<Value> = row.get("standdown_history").and_then(Value::as_array).cloned().unwrap_or_default();
    history.push(Value::Object(ended));
    let keep = history.len().saturating_sub(HISTORY_KEEP);
    row.insert("standdown_history".into(), Value::Array(history[keep..].to_vec()));
    Ok(())
}

/// The first words of an ended hold's reason, for the answer.
pub(crate) fn was_held(hold: &Value) -> String {
    hold.get("reason").and_then(Value::as_str).unwrap_or("").chars().take(120).collect()
}

/// The reason an end was asked with, when the call asks an end: `--end WHY` with a reason that is not blank.
pub(crate) fn end_asked(got: &Parsed) -> Option<String> {
    flag(&got.opts, "end").map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned)
}

pub(crate) fn writer_may(row: &Row, maker: Option<&str>, by: &str, what: &str) -> bool {
    let me = by.trim();
    if me.is_empty() || !maker.is_some_and(|m| m.eq_ignore_ascii_case(me)) {
        return false;
    }
    what != "end" || crate::finished::trunk_commit(row).is_none()
}

/// Who may stand a row down, renew its hold or end it (task/6062): the row's owner seat, its project's lead or the integrator, on both records.
pub(crate) fn may_touch_hold_with(root: &Path, st: &Settings, row: &Row, by: &str, ended: bool, maker: Option<&str>) -> Result<(), String> {
    let owner = crate::owner::owner_names(st);
    let his = |name: &str| {
        let name = name.trim().to_lowercase();
        !name.is_empty() && owner.contains(&name)
    };
    if !his(by) && his(hold_of(row).and_then(|h| h.get("by")).and_then(Value::as_str).unwrap_or_default()) {
        let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
        return Err(format!("{id} is stood down by the owner himself, so only he ends it or renews it: his word ends it, from his own door, fab task standdown {id} --end WHY"));
    }
    let writer = writer_may(row, maker, by, "hold");
    if !his(by) && !writer && !crate::handoff::may_move(root, st, row, by) {
        return Err(if ended { "only the row writer, row owner, project lead or integrator may end its stand-down".into() }
                   else { "only the row writer, row owner, project lead or integrator may stand it down".into() });
    }
    Ok(())
}

pub(crate) fn check_standdown_args(got: &Parsed, by: &str) -> Result<(Option<String>, String), String> {
    let ended = end_asked(got);
    if got.opts.contains_key("end") && ended.is_none() {
        return Err("--end needs the reason the hold ended".into());
    }
    if ended.is_some() && got.opts.contains_key("until") {
        return Err("--end ends the hold and takes no --until; a new hold is fab task standdown ID REASON --until WHEN".into());
    }
    if ended.is_some() && got.opts.contains_key("ends") {
        return Err("--end ends the hold and takes no --ends; a new hold is fab task standdown ID REASON --ends TEXT".into());
    }
    if ended.is_some() && !got.text.is_empty() {
        return Err(format!("--end takes the reason it is given and no reason text: {}", got.text.join(" ").chars().take(80).collect::<String>()));
    }
    let reason = collapse(&got.text.join(" "));
    let ends_asked = flag(&got.opts, "ends").map(str::trim).filter(|t| !t.is_empty()).is_some();
    if ended.is_none() && reason.is_empty() && !ends_asked {
        return Err("standdown needs a non-empty reason".into());
    }
    if reason.chars().count() + by.chars().count() + "reason".len() + "by".len() > 4000 {
        return Err("stand-down reason and author exceed the record's 4000-character bound".into());
    }
    Ok((ended, reason))
}

pub(crate) fn standdown(record: &mut Record, id: &str, by: &str, got: &Parsed, scope: Option<&str>) -> Result<Done, String> {
    let (ended, reason) = check_standdown_args(got, by)?;
    record.locked(|r| {
        let current = editable_row(r, id, scope)?;
        let maker = r.maker(id).map(str::to_owned);
        may_touch_hold_with(r.root(), &r.settings, &current, by, ended.is_some(), maker.as_deref())?;
        if closed(&current) {
            return Err(format!("{id} is {}; nothing to stand down", s(&current, "state")));
        }
        let now = crate::clock::now();
        if ended.is_none() && reason.is_empty() && hold_of(&current).is_none() {
            return Err(format!("{id} is not stood down; a stand-down needs a reason or a row already stood down"));
        }
        if let Some(why) = ended {
            let Some(hold) = hold_of(&current).cloned() else { return Err(format!("{id} is not stood down")); };
            let mut row = current.clone();
            end_hold(&mut row, by, &why, now)?;
            let was = was_held(&hold);
            let rev = current.get("rev").and_then(Value::as_u64).unwrap_or(0).checked_add(1)
                .ok_or("task revision cannot be advanced")?;
            row.insert("rev".into(), Value::from(rev));
            stamp(&mut row, "standdown_end", by, Value::from(format!("ended: {was}")), now);
            r.publish(row, Expect::Row(&current))?;
            return Ok(Done::Wrote(format!("stand-down ended {id} (was: {was})")));
        }
        let until = match flag(&got.opts, "until").map(str::trim).filter(|t| !t.is_empty()) {
            Some(word) => Some(until_of(word, now)?),
            None => None,
        };
        let ends = flag(&got.opts, "ends").map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned);
        let hold = Value::Object(hold_over(&current, &reason, by, until, ends.as_deref(), now));
        let same = |key: &str| current.get("standdown").and_then(|h| h.get(key)) == hold.get(key);
        if same("reason") && same("until") && same("by") && same("ends") {
            return Ok(Done::Unchanged(said("fab task standdown", &format!("stood down {id}"))));
        }
        let mut row = current.clone();
        row.insert("standdown".into(), hold.clone());
        let rev = current.get("rev").and_then(Value::as_u64).unwrap_or(0).checked_add(1)
            .ok_or("task revision cannot be advanced")?;
        row.insert("rev".into(), Value::from(rev));
        let stamped_reason = hold.get("reason").and_then(Value::as_str).unwrap_or("").to_owned();
        stamp(&mut row, "standdown", by, Value::from(stamped_reason), now);
        r.publish(row, Expect::Row(&current))?;
        Ok(Done::Wrote(match until {
            Some(until) => format!("stood down {id} until {}", crate::clock::iso(until)),
            None => match ends.as_deref() {
                Some(ends) => format!("stood down {id}; what ends it: {ends}"),
                None => format!("stood down {id} with no end; what ends it? Say it in the same words: `fab task standdown {id} --ends TEXT` (or renew it with `--until WHEN`, and end it with `--end WHY`)."),
            },
        }))
    })
}

pub(crate) fn update(
    record: &mut Record,
    id: &str,
    by: &str,
    got: &Parsed,
    scope: Option<&str>,
    roster: &dyn Roster,
    answered: bool,
    helper: Option<&str>,
) -> Result<(Done, Option<(String, String)>), String> {
    if fleetd_infra::owner_wait::CARD_ANSWERS.iter().any(|(key, _)| got.opts.contains_key(*key)) && !labels_asked(got) {
        let row = got.id.as_deref().unwrap_or("ID");
        return Err(format!(
            "fab task update {row} --do/--where/--takes/--if-not: a card answer is the answer of a card on his page, and this call asks no card; it would be dropped. For the row's next step: fleet step {row} --act TEXT --due WHEN. Nothing was written"
        ));
    }
    let why = because(got);
    record.locked(|r| {
        let current = editable_row(r, id, scope)?;
        let now = crate::clock::now();
        let maker = r.maker(id).map(str::to_owned);
        let filer = |what: &str| filer_may_correct(maker.as_deref(), &current, by, what);
        let mut proposal_ended = false;
        let (mut row, note, message) = if !criteria_asked(got).is_empty() || !replace_criterion_asked(got).is_empty() {
            if !may_correct(r.root(), &r.settings, &current, by) {
                return Err("only the row's owner, its project's lead or the integrator may correct its criteria".into());
            }
            if closed(&current) {
                return Err(format!("{} is {}; its criteria are stopped", s(&current, "id"), s(&current, "state")));
            }
            if current.get("criteria_goal").is_some_and(|v| !v.is_null()) {
                return Err("a criteria goal states its criteria through fab goal".into());
            }
            let mut held: Vec<Value> = current.get("criteria").and_then(Value::as_array).cloned().unwrap_or_default();
            let before = held.len();
            // What the row held BEFORE this ask, so "unchanged" is a fact about the LIST, never about a count: a
            // replacement that leaves FEWER criteria than the row held is a write, not an "already unchanged".
            let prior = held.clone();
            let asked = criteria_asked(got);
            let replaces = !replace_criterion_asked(got).is_empty();
            let mut history: Vec<Value> = Vec::new();
            if replaces {
                let mut held_history = current.get("criteria_history").and_then(Value::as_array).cloned().unwrap_or_default();
                if !held.is_empty() {
                    held_history.push(json!({"criteria": held.clone(), "by": by, "at": now, "because": why}));
                }
                history = held_history;
                // What this ask leaves: the criteria it names, beside any `--criterion` asked with them.
                held = replace_criterion_asked(got).into_iter().map(Value::from).collect();
            }
            for text in asked {
                if !held.iter().any(|h| h.as_str() == Some(&text)) {
                    held.push(Value::from(text));
                }
            }
            let now_len = held.len();
            let held_same = held == prior;
            let mut row = current.clone();
            if !history.is_empty() {
                row.insert("criteria_history".into(), Value::Array(history));
            }
            row.insert("criteria".into(), Value::Array(held));
            verbs::guard_text_over_bound(&row.iter().filter(|(k, _)| k.as_str() == "criteria").map(|(k, v)| (k.clone(), v.clone())).collect())?;
            verbs::guard_text_over_bound(&row.iter().filter(|(k, _)| k.as_str() == "criteria_history").map(|(k, v)| (k.clone(), v.clone())).collect())?;
            // A proposal was judged against the criteria it was made on; a lead must not confirm it against others.
            if !held_same && row.get("close_proposal").filter(|p| p.is_object()).is_some_and(|p| {
                crate::verbs::close::weighed_criteria(p.get("reason").and_then(Value::as_str).unwrap_or(""))
            }) {
                row.remove("close_proposal");
                proposal_ended = true;
            }
            let paths = ref_asked(got);
            let mut moved = false;
            if !paths.is_empty() {
                if let Some((mut with, old)) = ref_fields(&row, &paths)? {
                    with.insert("ref_correction".into(), json!({"from": old, "to": paths, "by": by, "at": now, "because": why}));
                    row = with;
                    moved = true;
                }
            }
            if held_same && !moved && !proposal_ended {
                return Ok((Done::Unchanged(said("fab task update", &format!("unchanged {id}"))), None));
            }
            let refs = if moved { format!(", ref -> {}", paths.join(", ")) } else { String::new() };
            let ended = if proposal_ended { "; ended pending close proposal" } else { "" };
            let delta = if replaces {
                format!("criteria now {now_len} (replaced {before})")
            } else {
                format!("criteria +{}", now_len - before)
            };
            (row, format!("{delta}{refs}{ended}: {why}"), format!("updated {id}: {delta}{refs}{ended}"))
        } else if !ref_asked(got).is_empty() {
            let paths = ref_asked(got);
            if !may_correct(r.root(), &r.settings, &current, by)
                && !may_add_mood_ref(r.root(), &r.settings, &current, by, &paths)
                && !filer("ref")
            {
                return Err("only the row's owner, its project's lead or the integrator may correct its ref".into());
            }
            if closed(&current) {
                return Err(format!("{} is {}; its ref is stopped", s(&current, "id"), s(&current, "state")));
            }
            let Some((mut row, old)) = ref_fields(&current, &paths)? else {
                return Ok((Done::Unchanged(said("fab task update", &format!("unchanged {id}"))), None));
            };
            let shown = |list: &[String]| if list.is_empty() { "none".to_owned() } else { list.join(", ") };
            row.insert(
                "ref_correction".into(),
                json!({"from": old, "to": paths, "by": by, "at": now, "because": why}),
            );
            (
                row,
                format!("ref {} -> {}: {why}", shown(&old), shown(&paths)),
                format!("corrected {id}'s ref to {}", shown(&paths)),
            )
        } else if let Some(intent) = flag(&got.opts, "intent") {
            // Asked again on the row under the lock, as the ref leg is. A closed row is corrected too: the door reads the
            // intent of whatever row a lane is bound to, so a refusal here would leave that lane no way back.
            if !may_correct(r.root(), &r.settings, &current, by) && !filer("intent") {
                return Err("only the row's owner, its project's lead or the integrator may correct its intent".into());
            }
            let old = current.get("intent").and_then(Value::as_str);
            // The one reading: the ask is taken when it names the stage the row already reads as, whatever
            // spelling it holds, so correcting an old-word row to `probe` is unchanged, not a rewrite.
            let to = fleetd_infra::intent::read(intent).expect("refused_choice took a word this reader knows");
            if old.and_then(fleetd_infra::intent::read) == Some(to) {
                return Ok((Done::Unchanged(said("fab task update", &format!("unchanged {id}"))), None));
            }
            let mut row = current.clone();
            // Written as the stage the word reads as, so a correction never re-files the old spelling. The
            // record keeps the raw `from`, so nothing already written is rewritten.
            row.insert("intent".into(), Value::from(to));
            row.insert("intent_correction".into(), json!({"from": old, "to": to, "by": by, "at": now, "because": why}));
            (
                row,
                format!("intent {} -> {to}: {why}", old.unwrap_or("none")),
                format!("corrected {id}'s intent to {to}"),
            )
        } else if clock_asked(got) {
            let (row, near) = match clock_fields(r, &current, got, by, &why, now, roster) {
                Ok(row) => row,
                Err(Stop::Same(line)) => return Ok((Done::Unchanged(line), None)),
                Err(Stop::No(why) | Stop::Held { why, .. }) => return Err(why),
            };
            let near = near.map(|n| format!("{n}\n")).unwrap_or_default();
            (row, format!("clock move: {why}"), format!("updated {id}\n{near}").trim_end().to_owned())
        } else if let Some(target) = flag(&got.opts, "project") {
            let Some((row, old)) = move_fields(&current, target, by, now, &why) else {
                return Ok((Done::Unchanged(said("fab task update", &format!("unchanged {id}"))), None));
            };
            // Another project's lead may move the row from then on, so a write grant's row asks who moves it there.
            if let Some(why) = crate::handoff::grant_refusal(r.root(), &r.settings, &current, by, by) {
                return Err(why);
            }
            let note = format!("project {} -> {target}: {why}", old.as_deref().unwrap_or("unscoped"));
            (row, note, format!("moved {id} to project {target}"))
        } else if !after_asked(got).is_empty() {
            // `after_landed`: who asked landed every commit named, from this row's lane (`verbs::fenced`).
            let landed = switch(&got.opts, "after_landed");
            let corrects = may_correct(r.root(), &r.settings, &current, by);
            if !corrects && !landed {
                return Err(wait_refusal(id));
            }
            if closed(&current) {
                return Err(format!("{} is {}; it waits for nothing", s(&current, "id"), s(&current, "state")));
            }
            // Judged and resolved before the lock (`verbs::fenced`); `none` arrives as itself.
            let mut items: Vec<&str> = after_asked(got).into_iter().filter(|w| *w != "none").collect();
            // Who only landed the change adds to what the row waits for, and takes nothing off it.
            if !corrects && fleetd_bones::row_block::after_wait(&current).is_some() {
                let mut held = crate::resident::after::items_of(&current);
                if held.iter().any(|h| h.starts_with("live:")) && current.get("after_repo") != got.opts.get("after_repo") {
                    return Err(format!("{id} already waits for a live commit from a different repository; use a separate row for this landing"));
                }
                held.retain(|h| !items.contains(h));
                held.append(&mut items);
                items = held;
            }
            let mut row = current.clone();
            row.remove("after_freed");
            row.remove("after_begun");
            row.remove("after_repo");
            if items.is_empty() {
                row.remove("after");
            } else {
                row.insert("after".into(), Value::from(items.clone()));
                if let Some(repo) = flag(&got.opts, "after_repo") {
                    row.insert("after_repo".into(), Value::from(repo));
                }
            }
            let shown = if items.is_empty() { "nothing".to_owned() } else { items.join(", ") };
            if row == current {
                return Ok((Done::Unchanged(said("fab task update", &format!("unchanged {id}, it waits for {shown}"))), None));
            }
            (row, format!("waits for {shown}"), format!("updated {id}: waits for {shown}"))
        } else if unwait_asked(got) {
            if !may_correct(r.root(), &r.settings, &current, by) {
                return Err(wait_refusal(id));
            }
            if closed(&current) {
                return Err(format!("{} is {}; it waits for nothing", s(&current, "id"), s(&current, "state")));
            }
            let mut row = current.clone();
            // A moved clock's `because` holds its row too while the date is ahead: a wait, taken off with the text.
            row.remove("waits_for");
            row.remove("clock_move");
            if row == current {
                let shown = if current.get("after_freed").is_some_and(|v| !v.is_null()) {
                    "nothing".to_owned()
                } else {
                    let held = crate::resident::after::items_of(&current);
                    if held.is_empty() { "nothing".to_owned() } else { held.join(", ") }
                };
                return Ok((Done::Unchanged(said("fab task update", &format!("unchanged {id}, it waits for {shown}"))), None));
            }
            (row, "waits for nothing".to_owned(), format!("updated {id}: waits for nothing"))
        } else if let Some(look) = flag(&got.opts, "look") {
            if !may_correct(r.root(), &r.settings, &current, by) {
                return Err("only the row's owner, its project's lead or the integrator may set its look".into());
            }
            if closed(&current) {
                return Err(format!("{} is {}; its look is stopped", s(&current, "id"), s(&current, "state")));
            }
            let look = look.trim();
            let must = flag(&got.opts, "look_must").unwrap_or("").trim();
            crate::resident::lookrun::check_at_write(look, must)?;
            let mut row = current.clone();
            row.insert("look".into(), Value::from(look));
            row.insert("look_must".into(), Value::from(must));
            (row, format!("look {look}: {why}"), format!("updated {id}: look {look}"))
        } else if labels_asked(got) {
            let (add, remove) = label_args(got);
            let mut joined = fleetd_infra::owner_wait::card_answers_on(&current, &got.opts);
            // A row he has answered asks him again only by a card that reads differently, and says what is new in it.
            if fleetd_infra::owner_wait::card_of(&joined) != fleetd_infra::owner_wait::card_of(&current) {
                match flag(&got.opts, "asked_before").map(str::trim).filter(|w| !w.is_empty()) {
                    Some(new) => { joined.insert("asked_before".into(), Value::from(new)); }
                    None if answered => return Err(format!("he has answered {id}; a card that asks him again says what is new: --asked-before \"<what is different this time>\"")),
                    None => {}
                }
            }
            let whole = serde_json::Value::from(joined.clone());
            let written = label_fields(&joined, &add, &remove, by, now, &why);
            // A card enters his page only with what to do, where, how long, and what happens if not. Taking the label
            // off, closing, and changing any other field of an old card are never judged.
            let on_page = fleetd_infra::owner_wait::asked_for_answers(&current, written.as_ref().map_or(&joined, |(row, _)| row), &got.opts);
            let judged = if on_page { fleetd_infra::owner_wait::judge_card(&whole) } else { Default::default() };
            if on_page && !judged.enters() {
                return Err(fleetd_infra::owner_wait::card_refusal("fab task update", &whole, &judged));
            }
            let told = on_page.then(|| fleetd_infra::owner_wait::card_note("fab task update", &judged))
                .flatten().map(|n| format!("\n{n}")).unwrap_or_default();
            // Already on his page: correcting its four answers is still a write, with its own witness.
            let (row, note) = match &written {
                Some((row, note)) => (row.clone(), note.clone()),
                None => (joined.clone(), "card answers".to_owned()),
            };
            if written.is_none() && joined == current {
                return Ok((Done::Unchanged(said("fab task update", &format!("unchanged {id}"))), None));
            }
            (row, note, format!("updated {id}{told}"))
        } else {
            let rank = flag(&got.opts, "priority").unwrap_or_default();
            let held = obj(&current, "priority_because").map(|h| s(h, "because")).unwrap_or("");
            if s(&current, "priority") == rank && (why.is_empty() || why == held) {
                return Ok((Done::Unchanged(said("fab task update", &format!("unchanged {id}"))), None));
            }
            let mut row = current.clone();
            row.insert("priority".into(), Value::from(rank));
            let note = if why.is_empty() {
                row.remove("priority_because");
                format!("priority {rank}")
            } else {
                row.insert("priority_because".into(), json!({"because": why, "by": by, "at": now}));
                format!("priority {rank}: {why}")
            };
            (row, note, format!("updated {id}"))
        };
        if let Some(asker) = crate::fromoutside::asker(r.root(), by, helper) {
            crate::fromoutside::wrote(&mut row, &current, &asker);
        } else {
            crate::fromoutside::taken_up(&mut row, r.root(), by, helper);
            crate::fromoutside::unstamp(&mut row, r);
        }
        stamp(&mut row, "update", by, Value::from(note), now);
        row.insert("rev".into(), Value::from(current.get("rev").and_then(Value::as_u64).unwrap_or(0) + 1));
        // Work begins when the priority is set or the row enters the fleet's own projects; a label or another project name
        // on a row that was already one of them begins nothing (a clean-up of project names opened seven meetings).
        if !clock_asked(got) && (flag(&got.opts, "priority").is_some() || !crate::automeld::eligible(&current, &r.settings)) {
            crate::automeld::prepare(&mut row, "update", by, &r.settings);
        }
        let pending_tell = proposal_ended
            .then(|| crate::close_proposal::ended_by_criteria_tell(r.root(), &row, by))
            .flatten();
        r.publish(row, Expect::Row(&current))?;
        Ok((Done::Wrote(message), pending_tell))
    })
}

/// The one reading of "the moved clock names an external wait" (also resident/offer.rs `held_out_why`): a
/// wait/held/parked/pending word + on/for/behind/until (blocked + on/by/behind), an optional article and an
/// optional "reply/answer/word from", then the name.
pub(crate) const WAIT_PATTERN: &str = r"(?i)\b(?:(?:waits?|waiting|held|holds?|holding|parked|pending)\s+(?:on|for|behind|until)|blocked\s+(?:on|by|behind))\s+(?:(?:a|an|the)\s+)?(?:reply\s+from\s+|answer\s+from\s+|word\s+from\s+)?[A-Za-z][A-Za-z0-9_'-]*";

/// `find_iter` of [`WAIT_PATTERN`] over the because; the match's last word is the name.
fn wait_names(because: &str) -> Vec<String> {
    static WAIT: std::sync::OnceLock<fleetd_infra::regex::Regex> = std::sync::OnceLock::new();
    let re = WAIT.get_or_init(|| {
        fleetd_infra::regex::python(WAIT_PATTERN).expect("a fixed pattern")
    });
    re.find_iter(because).filter_map(|m| {
        // "not "/"never " ahead of the wait phrase is a denial, not a wait (land_cited's reading):
        // "Not waiting on Ember" records no wait on Ember, while "knot waiting on Zed" or
        // "whenever waiting on Zed" is not negated because a word boundary is required.
        let head = because[..m.start()].trim_end();
        let negated = head.len() < m.start()
            && head
                .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .is_some_and(|w| w.eq_ignore_ascii_case("not") || w.eq_ignore_ascii_case("never"));
        if negated {
            return None;
        }
        m.as_str().split_whitespace().last().map(str::to_owned)
    }).collect()
}

/// The possessive the wait phrase may carry ("neon's read") names the person, not a different word.
fn wait_person_name(raw: &str) -> String {
    let mut name = raw;
    if let Some(t) = name.strip_suffix("'s").or_else(|| name.strip_suffix("’s")) {
        name = t;
    } else if let Some(t) = name.strip_suffix('\'').or_else(|| name.strip_suffix('’')) {
        name = t;
    }
    name.to_owned()
}

fn criterion_names(row: &Row, name: &str) -> bool {
    let needle = name.to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    row.get("criteria").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str)
        .any(|c| {
            let hay = c.to_lowercase();
            hay.match_indices(&needle).any(|(at, _)| {
                !hay[..at].ends_with(word) && !hay[at + needle.len()..].starts_with(word)
            })
        })
}

fn named_day(row: &Row, written: f64) -> Option<i64> {
    let mut texts: Vec<&str> = ["criteria", "next", "note", "check", "act"]
        .iter()
        .filter_map(|k| row.get(*k).and_then(Value::as_str))
        .collect();
    texts.extend(row.get("criteria").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str));
    texts.iter()
        .flat_map(|t| crate::resident::offer::days_named(t, written))
        .min_by_key(|day| (day - (written / 86_400.0).floor() as i64).abs())
}

fn clock_wait_refusal(row: &Row, because: &str, roster: &dyn Roster) -> Option<String> {
    for raw in wait_names(because) {
        let name = wait_person_name(&raw);
        if name.len() < 2 {
            continue;
        }
        match roster.seat_label(&name) {
            // A seat may hold the wait; an unread roster never reads "no seat" on a guess.
            Some(Some(_)) | None => continue,
            Some(None) => {}
        }
        if criterion_names(row, &name) {
            continue;
        }
        let person = (name.starts_with(|c: char| c.is_ascii_uppercase())
            && name.chars().any(|c| c.is_ascii_lowercase()))
            || roster.known(&name) == Some(true);
        if person {
            return Some(format!(
                "a clock move cannot make {} wait on {}: {} is not a seat and the row's criterion does not name them — \
                 wait on the seat that carries it, or have the criterion name {}",
                s(row, "id"), name, name, name
            ));
        }
    }
    None
}

/// The refusal of a clock move that ran past `task.due_move_max_h`. The limit is not the mover's to loosen, so the
/// text carries the way on: a stand-down holds the row until a duration or a UTC date WITHOUT moving its clock
/// (argv.rs:111 gives `standdown` its `--until`), and `--end` takes the
/// hold off again. A refusal that names no way on sends the mover back to the same wall.
fn far_move_refusal(row: &Row, hours: f64) -> String {
    let id = s(row, "id");
    format!(
        "clock move exceeds task.due_move_max_h ({hours} hours); hold the row until then instead: \
         fab task standdown {id} REASON --until WHEN holds it until that duration or UTC date without moving \
         its clock, and fab task standdown {id} --end WHY ends the hold"
    )
}

fn clock_fields(
    r: &Record,
    row: &Row,
    got: &Parsed,
    by: &str,
    why: &str,
    now: f64,
    roster: &dyn Roster,
) -> Result<(Row, Option<String>), Stop> {
    if !crate::handoff::may_move(r.root(), &r.settings, row, by) {
        let (owner, id) = (s(row, "owner"), s(row, "id"));
        return Err(Stop::No(format!(
            "only the row owner ({owner}), project lead or integrator may move its clock; ask them on the row: fab task comment {id} WHY"
        )));
    }
    if closed(row) {
        return Err(Stop::No(format!("{} is {}; its clock is stopped", s(row, "id"), s(row, "state"))));
    }
    let mut fields = Map::new();
    for k in ["due", "recheck"] {
        if let Some(v) = got.opts.get(k) {
            fields.insert(k.into(), v.clone());
        }
    }
    let reason = flag(&got.opts, "waits_for").unwrap_or("").trim().to_owned();
    if !reason.is_empty() {
        fields.insert("waits_for".into(), Value::from(reason));
    }
    let mut notes = Vec::new();
    let mut new = goals::revised(r, row, &fields, by, roster, now, false, &mut notes)?;
    // The one line `revised` said when it brought a far date near, which `update` says and then forgets.
    let near = notes.iter().find_map(|n| n.strip_prefix("due_far ").map(str::to_owned));
    if let Some(refusal) = clock_wait_refusal(row, why, roster) {
        return Err(Stop::No(refusal));
    }
    new.insert("rev".into(), row.get("rev").cloned().unwrap_or(Value::Null));
    let pick = |rec: &Row| -> Map<String, Value> {
        ["due", "recheck_s", "touched"].iter().map(|k| ((*k).to_owned(), rec.get(*k).cloned().unwrap_or(Value::Null))).collect()
    };
    let (before, after) = (pick(row), pick(&new));
    let limit = r.settings.due_move_max_h * 3600.0;
    let mut rebased = false;
    let mut named_date: Option<String> = None;
    let zone = fleetd_chat::askdue::zone(&fleetd_chat::settings::Settings::new(r.root()));
    let asked_due = got
        .opts
        .get("due")
        .and_then(Value::as_str)
        .and_then(|w| crate::clock::parse_when_zone(w, now, &zone));
    for key in ["due", "recheck_s"] {
        if key == "recheck_s" && !fields.contains_key("recheck") {
            continue;
        }
        let mut new_at = after[key].as_f64();
        if key == "due" {
            if let Some(asked) = asked_due {
                new_at = Some(asked);
            }
        }
        let Some(mut new_at) = new_at else { continue };
        let mut old_at = before[key].as_f64();
        if key == "recheck_s" {
            old_at = old_at.map(|o| before["touched"].as_f64().unwrap_or(0.0) + o);
            new_at += after["touched"].as_f64().unwrap_or(0.0);
        }
        let base = match old_at {
            Some(old) if key == "due" && old < now => {
                rebased = true;
                now
            }
            Some(old) => old,
            None => now,
        };
        if new_at - base > limit {
            let noon = 12.0 * 3600.0;
            let named = named_day(row, now).filter(|day| {
                let (y, m, d) = fleetd_infra::time::civil_from_days(*day);
                let day_end = zone.day_end(y, m, d).map(|t| t as f64).unwrap_or((*day as f64) * 86_400.0 + noon);
                new_at <= ((*day as f64) * 86_400.0 + noon).max(day_end)
            });
            match named {
                Some(day) => {
                    let (y, m, d) = fleetd_infra::time::civil_from_days(day);
                    named_date = Some(format!("{y:04}-{m:02}-{d:02}"));
                }
                None => return Err(Stop::No(far_move_refusal(row, limit / 3600.0))),
            }
        }
    }
    let mut moved = json!({"from": before, "to": after, "by": by, "at": now, "because": why});
    if rebased {
        moved["from_expired"] = Value::Bool(true);
    }
    if let Some(day) = named_date {
        moved["named_date"] = Value::from(day);
    }
    if let Some(waits) = flag(&got.opts, "waits_for").map(str::trim).filter(|w| !w.is_empty() && *w != "none") {
        moved["waits_for"] = Value::from(waits);
    }
    new.insert("clock_move".into(), moved);
    Ok((new, near))
}

pub(crate) fn move_fields(row: &Row, target: &str, by: &str, now: f64, why: &str) -> Option<(Row, Option<String>)> {
    let tag = |k: &str| row.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    let old = tag("about").or_else(|| tag("project")).map(str::to_owned).or_else(|| {
        Some(s(row, "project").trim().to_owned()).filter(|p| !p.is_empty())
    });
    if old.as_deref() == Some(target) {
        return None;
    }
    let mut new = row.clone();
    new.insert("project".into(), Value::from(target));
    new.insert("project_move".into(), json!({"from": old, "to": target, "by": by, "at": now, "because": why}));
    new.remove(crate::handoff::HANDED_LAND);
    if tag("about").is_some() {
        new.insert("about".into(), Value::from(target));
    }
    Some((new, old))
}

/// Why a seat that may not say what `id` waits for is refused, with the way it has.
fn wait_refusal(id: &str) -> String {
    format!(
        "only the row's owner, its project's lead or the integrator may say what it waits for, and who landed a change from this row's lane, that commit alone (--after live:SHA); say it on the row instead: fab task comment {id} \"landed SHA; to look at once it is live\""
    )
}

pub(crate) fn may_correct(root: &Path, st: &Settings, row: &Row, by: &str) -> bool {
    crate::handoff::may_move(root, st, row, by)
}

pub(crate) fn filer_may_correct(maker: Option<&str>, row: &Row, by: &str, what: &str) -> bool {
    if !matches!(what, "intent" | "ref") {
        return false;
    }
    let me = by.trim();
    if me.is_empty() || !crate::record::owner_of(row).is_empty() {
        return false;
    }
    maker.is_some_and(|m| m.eq_ignore_ascii_case(me))
}

pub(crate) fn may_add_mood_ref(root: &Path, st: &Settings, row: &Row, by: &str, wanted: &[String]) -> bool {
    let me = by.trim();
    if me.is_empty() || st.mood_lead_seat.trim().is_empty() || !st.mood_lead_seat.trim().eq_ignore_ascii_case(me) {
        return false;
    }
    if wanted.is_empty() || !wanted.iter().all(|w| w.starts_with("mood:") && w.len() > "mood:".len()) {
        return false;
    }
    let Some(project) = verbs::tagged_project(row) else {
        return false;
    };
    if seat_in_project(root, me, project) {
        return true;
    }
    // Also admit when `by` is an authored team member of `project` in the project registry.
    let Ok(pop) = crate::lanes::projects(root) else {
        return false;
    };
    let Some((key, rec)) = pop
        .iter()
        .find(|(k, r)| r.get("name").and_then(Value::as_str).unwrap_or(k).eq_ignore_ascii_case(project))
    else {
        return false;
    };
    let Some(path) = rec.get("path").and_then(Value::as_str) else {
        return false;
    };
    let (Ok(share_min), Ok(share_max)) = (
        i64::try_from(st.lanes.share_min),
        i64::try_from(st.lanes.share_max),
    ) else {
        return false;
    };
    if share_min > share_max {
        return false;
    }
    let policy = fleetd_seats::team::Policy { share_min, share_max, roles: st.lanes.team_roles.clone() };
    fleetd_seats::team::team_at(root, key, path, &policy)
        .ok()
        .flatten()
        .is_some_and(|team| {
            team.members
                .iter()
                .any(|m| m.get("seat").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case(me)))
        })
}

fn seat_in_project(root: &Path, seat: &str, project: &str) -> bool {
    if seat.contains(['/', '\\']) || seat.contains("..") {
        return false;
    }
    let path = root.join("fleetd-front/seats").join(format!("{seat}.json"));
    let Ok((raw, false)) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) else {
        return false;
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&raw) else {
        return false;
    };
    ["project", "room"].iter().any(|k| {
        doc.get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|v| !v.is_empty() && v.eq_ignore_ascii_case(project))
    })
}

pub(crate) fn ref_fields(row: &Row, wanted: &[String]) -> Result<Option<(Row, Vec<String>)>, String> {
    let mut new_paths: Vec<String> = Vec::new();
    let mut new_typed: Vec<String> = Vec::new();
    for item in wanted {
        match crate::commitproof::ref_word(item) {
            Some(crate::commitproof::TaskRef::Path(p)) => {
                if !new_paths.contains(&p) {
                    new_paths.push(p);
                }
            }
            Some(crate::commitproof::TaskRef::Typed(t)) => {
                if !new_typed.contains(&t) {
                    new_typed.push(t);
                }
            }
            None => {
                return Err(format!(
                    "--ref {} names neither a path nor a well-formed typed ref; name a repo-relative path (a slash, no scheme, no leading `/` or `~`) or a typed ref (`scheme:value` other than `claimed:`, `lane/NAME`, `task/N`, `goal/N`, `stack/...`)",
                    repr(item)
                ));
            }
        }
    }
    let mut held_paths: Vec<String> = Vec::new();
    let mut held_raw_paths: Vec<Value> = Vec::new();
    let mut carried: Vec<Value> = Vec::new();
    for held_ref in row.get("refs").and_then(Value::as_array).into_iter().flatten() {
        match held_ref.as_str().and_then(crate::commitproof::ref_word) {
            Some(crate::commitproof::TaskRef::Path(path)) => {
                if !held_paths.contains(&path) {
                    held_paths.push(path);
                }
                held_raw_paths.push(held_ref.clone());
            }
            _ => carried.push(held_ref.clone()),
        }
    }
    let replace_paths = !new_paths.is_empty();
    let paths_changed = replace_paths && held_paths != new_paths;
    let mut typed_added = false;
    for t in &new_typed {
        if !carried.iter().any(|v| v.as_str() == Some(t.as_str())) {
            carried.push(Value::from(t.clone()));
            typed_added = true;
        }
    }
    if !paths_changed && !typed_added {
        return Ok(None);
    }
    let mut refs: Vec<Value> = if replace_paths {
        new_paths.into_iter().map(Value::from).collect()
    } else {
        held_raw_paths
    };
    refs.extend(carried);
    if refs.len() > crate::verbs::REFS_MAX {
        return Err(format!(
            "{id} holds {} refs, the most a row holds ({}); nothing was written. \
             Take one off with `fab task update {id} --remove-label WORD` for a label or a typed ref (`mood:`, `pain:`, `friction-cause:`, `task/N`), \
             or correct the whole set with `fab task update {id} --ref PATH --ref PATH... --because TEXT`, which replaces the row's path refs.",
            refs.len(),
            crate::verbs::REFS_MAX,
            id = row.get("id").and_then(Value::as_str).unwrap_or("this row"),
        ));
    }
    let mut new = row.clone();
    new.insert("refs".into(), Value::Array(refs));
    let old = if replace_paths { held_paths } else { Vec::new() };
    Ok(Some((new, old)))
}

/// Apply validated `--add-label` / `--remove-label` mutations idempotently with a `label_update` witness and audit note.
pub(crate) fn label_fields(
    row: &Row,
    add: &[String],
    remove: &[String],
    by: &str,
    now: f64,
    why: &str,
) -> Option<(Row, String)> {
    let mut labels: Vec<Value> = row.get("labels").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut refs: Vec<Value> = row.get("refs").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut removed = Vec::new();
    let mut removed_refs = Vec::new();
    for target in remove {
        let before_labels = labels.len();
        labels.retain(|l| l.as_str() != Some(target.as_str()));
        if labels.len() != before_labels {
            removed.push(target.clone());
            continue;
        }
        let before_refs = refs.len();
        refs.retain(|r| !(r.as_str() == Some(target.as_str()) && !is_path_ref(r)));
        if refs.len() != before_refs {
            removed_refs.push(target.clone());
        }
    }
    let mut added = Vec::new();
    for target in add {
        if !labels.iter().any(|l| l.as_str() == Some(target.as_str())) {
            labels.push(Value::from(target.as_str()));
            added.push(target.clone());
        }
    }
    if added.is_empty() && removed.is_empty() && removed_refs.is_empty() {
        return None;
    }
    let mut new = row.clone();
    new.insert("labels".into(), Value::Array(labels));
    new.insert("refs".into(), Value::Array(refs));
    let mut witness = json!({"added": added, "removed": removed, "removed_refs": removed_refs, "by": by, "at": now});
    if !why.is_empty() {
        witness["because"] = Value::from(why);
    }
    new.insert("label_update".into(), witness);
    let summary: Vec<String> = added
        .iter()
        .map(|l| format!("+{l}"))
        .chain(removed.iter().map(|l| format!("-{l}")))
        .chain(removed_refs.iter().map(|r| format!("-{r} (ref)")))
        .collect();
    let note = if why.is_empty() {
        format!("labels {}", summary.join(" "))
    } else {
        format!("labels {}: {why}", summary.join(" "))
    };
    Some((new, note))
}

/// Whether a ref is a path ref (as opposed to a typed non-path ref like `mood:SEAT` or `task/N`).
fn is_path_ref(ref_value: &Value) -> bool {
    ref_value
        .as_str()
        .and_then(crate::commitproof::classify_ref)
        .is_some_and(|c| matches!(c, crate::commitproof::TaskRef::Path(_)))
}

#[cfg(test)]
mod remove_label_ref_tests {
    use super::label_fields;
    use serde_json::{json, Value};

    // danger: refusal: refusing an absent-label removal breaks the idempotent "already unchanged" the front door expects.
    #[test]
    fn remove_label_takes_off_a_typed_ref_and_skips_a_word_that_stands_nowhere() {
        let has = |v: &serde_json::Map<String, Value>, w: &str| v.get("refs").and_then(Value::as_array).unwrap().iter().any(|r| r.as_str() == Some(w));
        let take = |row: Value, add: &[&str], off: &[&str]| {
            let (a, o): (Vec<String>, Vec<String>) = (add.iter().map(|s| s.to_string()).collect(), off.iter().map(|s| s.to_string()).collect());
            label_fields(row.as_object().unwrap(), &a, &o, "seat-a", 1000.0, "")
        };
        let typed = json!({"id": "task/25688", "refs": ["mood:slow-build", "pain:room-gone", "rust/crates/fleetd-tasks/src/update.rs"]});
        let (updated, note) = take(typed, &[], &["mood:slow-build"]).unwrap();
        assert!(!has(&updated, "mood:slow-build") && note.contains("-mood:slow-build"), "typed ref removed, note names it: {note}");
        assert!(has(&updated, "pain:room-gone") && has(&updated, "rust/crates/fleetd-tasks/src/update.rs"), "the others stay: {updated:?}");
        // A path ref goes only by --ref with --because, and a word that stands nowhere is skipped: both are the
        // idempotent None, never a refusal.
        let path_row = json!({"id": "task/1", "refs": ["rust/crates/fleetd-tasks/src/update.rs"]});
        assert!(take(path_row, &[], &["rust/crates/fleetd-tasks/src/update.rs"]).is_none(), "a path ref stands nowhere: idempotent None");
        let sparse = json!({"id": "task/2", "refs": ["mood:slow-build"]});
        assert!(take(sparse.clone(), &[], &["nonexistent-word"]).is_none(), "a word that stands nowhere is skipped, not refused");
        let (updated, note) = take(sparse, &["gate-4"], &["nonexistent-word"]).unwrap();
        assert!(updated["labels"].as_array().unwrap().iter().any(|l| l.as_str() == Some("gate-4")) && note.contains("+gate-4"), "the add beside an absent removal must write: {updated:?} {note}");
    }
}

#[cfg(test)]
mod criteria_replace_tests {
    use super::update;
    use crate::argv;
    use crate::record::{Expect, Record, Row};
    use crate::settings::Settings;
    use crate::verbs::Done;
    use fleetd_infra::duty::Roster;
    use serde_json::{json, Value};

    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    /// danger: refusal: without this a criterion a row has outgrown can never be taken off, and every close after
    /// it must quote the withdrawn one word for word or be refused.
    #[test]
    fn a_criterion_given_with_a_reason_replaces_one_and_the_withdrawn_stays_in_history() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-criteria-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let filed = json!({
            "id": "task/1", "kind": "task", "state": "open", "owner": "tester", "project": "fleet",
            "at": 1_700_000_000.0, "created": 1_700_000_000.0, "ev": "add", "by": "tester", "title": "hello",
            "criteria": ["the old criterion"],
        });
        let mut record = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();
        record.publish(filed.as_object().unwrap().clone(), Expect::Absent).unwrap();
        let cur: Row = record.full("task/1").unwrap().unwrap();
        assert_eq!(cur.get("criteria").and_then(Value::as_array).map(Vec::len), Some(1));

        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            argv::parse_with_appends(&args, &super::OPTS, false, &super::UPDATE_APPENDS, &|_, _| None)
                .expect("the call parses")
        };

        // 1. `--criterion --because` ADDS: it owes a reason, and a reason withdraws NOTHING.
        let got = parse(&["task/1", "--criterion", "the added one", "--because", "done is stated now"]);
        let (done, _tell) = update(&mut record, "task/1", "tester", &got, None, &NoRoster, false, None).expect("the add lands");
        assert!(matches!(done, Done::Wrote(_)), "an add writes");
        let row = record.full("task/1").unwrap().unwrap();
        assert_eq!(row.get("criteria").and_then(Value::as_array).map(Vec::len), Some(2), "with a reason it still adds");
        assert!(row.get("criteria_history").is_none(), "a reason withdraws nothing");

        // 2. `--replace-criterion` REPLACES: the row owes the new one only, and the two it withdrew are witnessed.
        let got = parse(&["task/1", "--replace-criterion", "the one now owed", "--because", "the other two are done"]);
        let (done, _tell) = update(&mut record, "task/1", "tester", &got, None, &NoRoster, false, None).expect("the replace lands");
        assert!(matches!(done, Done::Wrote(_)), "a replace writes");
        let row = record.full("task/1").unwrap().unwrap();
        let held = row.get("criteria").and_then(Value::as_array).cloned().unwrap_or_default();
        assert_eq!(held.len(), 1, "the row owes only what is held now: {held:?}");
        assert_eq!(held[0].as_str(), Some("the one now owed"));
        let history = row.get("criteria_history").and_then(Value::as_array).cloned().unwrap_or_default();
        assert_eq!(history.len(), 1, "the withdrawn criteria stay on the row: {history:?}");
        let withdrawn = history[0].get("criteria").and_then(Value::as_array).cloned().unwrap_or_default();
        assert_eq!(withdrawn.len(), 2, "both withdrawn criteria are witnessed: {withdrawn:?}");
        assert_eq!(history[0].get("because").and_then(Value::as_str), Some("the other two are done"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: refusal: without this any seat may wipe the criteria another seat's row owes, and the close that
    /// follows quotes words the stranger took away.
    #[test]
    fn a_replace_criterion_by_a_stranger_is_refused() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-criteria-stranger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let filed = json!({
            "id": "task/1", "kind": "task", "state": "open", "owner": "tester", "project": "fleet",
            "at": 1_700_000_000.0, "created": 1_700_000_000.0, "ev": "add", "by": "tester", "title": "hello",
            "criteria": ["the owed criterion"],
        });
        let mut record = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();
        record.publish(filed.as_object().unwrap().clone(), Expect::Absent).unwrap();

        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            argv::parse_with_appends(&args, &super::OPTS, false, &super::UPDATE_APPENDS, &|_, _| None)
                .expect("the call parses")
        };
        let got = parse(&["task/1", "--replace-criterion", "a stranger's criterion", "--because", "no reason of mine"]);
        // The fence before the lock names WHAT is being corrected, so a stranger is told what they may not touch.
        assert_eq!(super::correction(&got), Some("criteria"), "a replace ask is a criteria ask, so the fence refuses it");
        let err = update(&mut record, "task/1", "stranger", &got, None, &NoRoster, false, None)
            .err()
            .expect("a stranger may not correct another seat's criteria");
        assert!(err.contains("only the row's owner"), "the refusal names who may: {err}");
        let row = record.full("task/1").unwrap().unwrap();
        let held = row.get("criteria").and_then(Value::as_array).cloned().unwrap_or_default();
        assert_eq!(held.len(), 1, "the stranger's call wrote nothing: {held:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod ref_fields_tests {
    use super::ref_fields;
    use serde_json::{json, Map, Value};

    // danger: refusal: without this a ref the verb passed through is dropped without a word and the row holds no ref.
    #[test]
    fn a_ref_without_an_ending_is_held_and_the_same_again_says_unchanged() {
        let empty: Value = json!({"id": "task/26671"});
        let held = |row: &Map<String, Value>, words: &[&str]| {
            let wanted: Vec<String> = words.iter().map(|w| (*w).to_owned()).collect();
            ref_fields(row, &wanted).unwrap()
        };
        let empty_row = empty.as_object().unwrap();
        // An empty row gets the word and holds it: the correction writes a ref where the row had none.
        let (new, old) = held(empty_row, &["scripts/public-release"]).expect("the correction writes");
        assert!(old.is_empty(), "an empty row corrects from nothing: {old:?}");
        assert_eq!(new["refs"], json!(["scripts/public-release"]), "the held row holds the ref the row asked for");
        // The same word again says unchanged: the row holds exactly what is asked, so there is nothing to write.
        assert!(held(&new, &["scripts/public-release"]).is_none(), "the same again is unchanged");
        // A typed ref is appended idempotently without dropping the path refs the row holds, and a word the reading
        // cannot read is an error that names it, never silence.
        let typed = json!({"id": "task/1", "refs": ["rust/crates/fleetd-tasks/src/update.rs"]});
        let (new, _old) = held(typed.as_object().unwrap(), &["mood:slow-build"]).expect("a typed ref is appended");
        assert_eq!(new["refs"], json!(["rust/crates/fleetd-tasks/src/update.rs", "mood:slow-build"]), "the typed ref stands beside the path ref");
        let err = ref_fields(empty_row, &["not a ref".to_owned()]).unwrap_err();
        assert!(err.contains("not a ref"), "the error names the word: {err}");
    }

    // danger: refusal: without this, a slash-containing --ref over FIELD_MAX or carrying whitespace/control bytes
    // overrides validate_task_ref's error in update::checked and writes an unbounded or malformed ref to the ledger.
    #[test]
    fn slash_word_fallback_does_not_bypass_field_max_or_control_checks() {
        let settings = crate::settings::Settings::from_values(&Map::new()).unwrap();
        let run = |raw: &str| {
            let args: Vec<String> = ["task/1", "--ref", raw, "--because", "test bound"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let mut got = crate::argv::parse_with_appends(
                &args,
                &super::OPTS,
                false,
                &super::UPDATE_APPENDS,
                &|_, _| None,
            )
            .expect("the call parses");
            super::checked(&mut got, &settings)
        };
        let over_path = format!("a/{}.rs", "x".repeat(crate::settings::FIELD_MAX));
        let err = run(&over_path).expect_err("path ref over FIELD_MAX must be refused");
        assert!(err.contains("character bound"), "expected FIELD_MAX refusal, got: {err}");
        let over_dir = format!("a/b/{}", "x".repeat(crate::settings::FIELD_MAX));
        let err = run(&over_dir).expect_err("dir ref over FIELD_MAX must be refused");
        assert!(err.contains("character bound"), "expected FIELD_MAX refusal, got: {err}");
        let over_extless = format!("scripts/{}", "x".repeat(crate::settings::FIELD_MAX));
        let err = run(&over_extless).expect_err("extensionless ref over FIELD_MAX must be refused");
        assert!(err.contains("character bound"), "expected FIELD_MAX refusal, got: {err}");
        assert!(run("scripts/foo\nbar").is_err(), "embedded newline in slash word must be refused");
        assert!(run("scripts/foo bar").is_err(), "embedded space in slash word must be refused");
        assert!(run("scripts/public-release").is_ok(), "clean extensionless slash word still passes checked");
    }
}

#[cfg(test)]
mod due_move_zone_tests {
    use super::{clock_fields, Stop};
    use crate::argv;
    use crate::record::{Expect, Record, Row};
    use crate::settings::Settings;
    use fleetd_infra::duty::Roster;
    use serde_json::{json, Value};

    /// The roster answers UNKNOWN for every name, as the criteria legs use: the clock leg asks no roster right.
    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    /// The row names no date, so the named-day exception does not carry it.
    ///
    /// danger: refusal: without this a move to a bare date runs past the hold by the hours between 0:00 UTC and the
    /// day's end on the owner's clock, and the late row it should hold is moved.
    #[test]
    fn a_bare_date_move_is_measured_at_the_end_of_that_day_on_the_owners_clock() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-due-move-zone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The owner's clock is America/Los_Angeles; the move limit is the default 24 h, named here so the reading is
        // the owner's, not a guess at the default.
        std::fs::write(
            dir.join("settings.json"),
            json!({"task.due_move_max_h": 24, "clock.zone": "America/Los_Angeles"}).to_string(),
        )
        .unwrap();
        let now = fleetd_infra::time::parse_ts_epoch("2026-12-29T07:00:00Z").expect("stamp");
        let filed = json!({
            "id": "task/1", "kind": "task", "state": "open", "owner": "seat-a", "project": "fleet",
            "at": now, "created": now, "ev": "add", "by": "seat-a", "title": "the move row",
            "next": "do it", "due": now, "touched": now, "rev": 1,
        });
        let mut record = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();
        record.publish(filed.as_object().unwrap().clone(), Expect::Absent).unwrap();
        let cur: Row = record.full("task/1").unwrap().unwrap();

        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            argv::parse_with_appends(&args, &super::OPTS, false, &super::UPDATE_APPENDS, &|_, _| None)
                .expect("the call parses")
        };

        // THE TOOTH: a move to a bare date whose END of day is past the limit refuses, though its 0:00 UTC is not.
        let got = parse(&["task/1", "--due", "2026-12-30", "--because", "the owner moved it"]);
        let err = match clock_fields(&record, &cur, &got, "seat-a", "the owner moved it", now, &NoRoster) {
            Err(Stop::No(why)) => why,
            Err(Stop::Same(_)) | Err(Stop::Held { .. }) | Ok(_) => {
                panic!("the move past the limit must refuse with a Stop::No")
            }
        };
        assert!(
            err.contains("clock move exceeds task.due_move_max_h"),
            "the refusal names the limit it measured on: {err}"
        );
        // The refused move wrote nothing: the row keeps its due.
        let after: Row = record.full("task/1").unwrap().unwrap();
        assert_eq!(after.get("due").and_then(Value::as_f64), Some(now), "the refused move wrote nothing");

        // A move INSIDE the limit still writes: a duration is measured from now, and 23 h is inside 24 h.
        let inside = parse(&["task/1", "--due", "23h", "--because", "the owner moved it a little"]);
        let (row, _near) = match clock_fields(&record, &cur, &inside, "seat-a", "the owner moved it a little", now, &NoRoster) {
            Ok(pair) => pair,
            Err(_) => panic!("a duration inside the limit writes"),
        };
        assert_eq!(row.get("due").and_then(Value::as_f64), Some(now + 23.0 * 3600.0), "the duration move wrote");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod named_date_tests {
    use super::named_day;
    use crate::record::Row;
    use serde_json::json;

    /// danger: refusal: without this test a late row runs away by a week on any date a mover writes into his reason.
    #[test]
    fn a_date_named_in_the_rows_own_words_is_read_and_one_named_nowhere_is_not() {
        let written = 1798153206.0;
        let row = Row::from_iter([(
            "criteria".to_owned(),
            json!(["a sort by hand as on 12-24 (24 of 143 rows were done and still open) finds under 5 a week later"]),
        )]);
        let day = named_day(&row, written).unwrap();
        let (y, m, d) = fleetd_infra::time::civil_from_days(day);
        assert_eq!((y, m, d), (2026, 12, 24));
        // The note the lead wrote on 14625 names the day its clock moved to.
        let row = Row::from_iter([("note".to_owned(), json!("a week later means 12-31. Due moves there; quote the count that day"))]);
        let (y, m, d) = fleetd_infra::time::civil_from_days(named_day(&row, written).unwrap());
        assert_eq!((y, m, d), (2026, 12, 31));
        // THE TOOTH: a row that names no date names none, and its clock stays under the hold.
        let row = Row::from_iter([("criteria".to_owned(), json!(["the ceiling live; one week without a net rise"]))]);
        assert!(named_day(&row, written).is_none());
        let row = Row::from_iter([("next".to_owned(), json!("after 12-30 minutes, quote the count"))]);
        assert!(named_day(&row, written).is_none());
    }
}

#[cfg(test)]
mod wait_guard_tests {
    use super::{may_correct, wait_names, wait_person_name};
    use crate::settings::Settings;
    use serde_json::{json, Map, Value};
    use std::path::Path;

    #[test]
    fn may_correct_refuses_empty_actor_on_unowned_row() {
        let st = Settings::from_values(&Map::new()).unwrap();
        for owner in ["", "UNOWNED", "-"] {
            let row: Map<String, Value> = json!({"id": "task/1", "owner": owner, "project": "fleet"})
                .as_object()
                .unwrap()
                .clone();
            assert!(!may_correct(Path::new("/nonexistent"), &st, &row, ""), "empty actor must not match {owner:?}");
            assert!(!may_correct(Path::new("/nonexistent"), &st, &row, "   "), "whitespace actor must not match {owner:?}");
        }
    }

    #[test]
    fn wait_person_name_strips_curly_apostrophe_without_utf8_panic() {
        assert_eq!(wait_person_name("Chris’"), "Chris");
        assert_eq!(wait_person_name("Chris'"), "Chris");
        assert_eq!(wait_person_name("Ember’s"), "Ember");
        assert_eq!(wait_person_name("Ember's"), "Ember");
    }

    #[test]
    fn wait_names_requires_word_boundary_for_negation() {
        assert_eq!(wait_names("not waiting on Zed"), Vec::<String>::new());
        assert_eq!(wait_names("never held for Zed"), Vec::<String>::new());
        assert_eq!(wait_names("knot waiting on Zed"), vec!["Zed".to_owned()]);
        assert_eq!(wait_names("whenever waiting on Zed"), vec!["Zed".to_owned()]);
    }
}

#[cfg(test)]
mod update_drops_no_word {
    use super::update;
    use crate::argv;
    use crate::record::{Expect, Record, Row};
    use crate::settings::Settings;
    use crate::verbs::Done;
    use fleetd_infra::duty::Roster;
    use serde_json::{json, Value};

    /// The roster answers UNKNOWN for every name: the clock leg asks no roster right, and the card leg asks none either.
    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    /// danger: refusal: without this a `--do` asked beside a clock move is silently dropped, the call answers
    /// "updated", and nobody is told the word never reached the row.
    #[test]
    fn a_do_with_a_due_is_refused_in_one_line_and_writes_nothing() {
        let dir = std::env::temp_dir().join(format!("fleetd-tasks-drops-no-word-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_700_000_000.0;
        let filed = json!({
            "id": "task/1", "kind": "task", "state": "open", "owner": "tester", "project": "fleet",
            "at": now, "created": now, "ev": "add", "by": "tester", "title": "hello", "rev": 1,
        });
        let mut record = Record::open(&dir, Settings::load(&dir).unwrap()).unwrap();
        record.publish(filed.as_object().unwrap().clone(), Expect::Absent).unwrap();

        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            argv::parse_with_appends(&args, &super::OPTS, false, &super::UPDATE_APPENDS, &|_, _| None)
                .expect("the call parses")
        };

        // THE TOOTH: a `--do` beside a clock move is refused in one line that names the call that works, and the row
        // is unchanged — the word is never dropped into silence.
        let got = parse(&["task/1", "--do", "look at the night", "--due", "2027-01-04T18:00:00Z", "--because", "moved it"]);
        let err = update(&mut record, "task/1", "tester", &got, None, &NoRoster, false, None)
            .err()
            .expect("a card answer beside a clock move is refused");
        assert_eq!(err.lines().count(), 1, "the refusal is one line: {err}");
        assert!(err.contains("fleet step task/1 --act TEXT --due WHEN"), "the refusal names the call that works: {err}");
        let row: Row = record.full("task/1").unwrap().unwrap();
        assert_eq!(row.get("rev").and_then(Value::as_u64), Some(1), "the row is unchanged: {row:?}");
        assert!(row.get("do").is_none() && row.get("due").is_none(), "nothing was written: {row:?}");

        // The same for a card answer beside --priority and beside --criterion.
        let got = parse(&["task/1", "--do", "look at the night", "--priority", "P3"]);
        let err = update(&mut record, "task/1", "tester", &got, None, &NoRoster, false, None)
            .err()
            .expect("a card answer beside --priority is refused");
        assert!(err.contains("fleet step task/1 --act TEXT"), "names the call that works: {err}");
        let got = parse(&["task/1", "--do", "look at the night", "--criterion", "done is this", "--because", "stated now"]);
        let err = update(&mut record, "task/1", "tester", &got, None, &NoRoster, false, None)
            .err()
            .expect("a card answer beside --criterion is refused");
        assert!(err.contains("fleet step task/1 --act TEXT"), "names the call that works: {err}");

        // --add-label waits:owner with the four answers goes on: the label leg reads its card, and the row is written.
        let got = parse(&["task/1", "--add-label", "waits:owner", "--do", "Pick the tag for the gate",
            "--where", "the Settings page", "--takes", "about a minute", "--if-not", "the gate stays untagged"]);
        let (done, _tell) = update(&mut record, "task/1", "tester", &got, None, &NoRoster, false, None)
            .expect("the label leg takes its card answers");
        assert!(matches!(done, Done::Wrote(_)), "the card write goes on");
        let row: Row = record.full("task/1").unwrap().unwrap();
        assert_eq!(row.get("do").and_then(Value::as_str), Some("Pick the tag for the gate"), "the card answer is held: {row:?}");
        assert!(row.get("where").is_some() && row.get("takes").is_some() && row.get("if_not").is_some(), "the four answers stand: {row:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
