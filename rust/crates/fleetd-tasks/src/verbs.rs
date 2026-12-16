//! The task verbs, as gen3 answers them: `fab task show|list|history|add` (fleetd/follow.py cmd_task) and the fenced
//! writes `claim|comment|close|observed|update` (fleetd/taskverbs.py command, fleetd/follow.py Follow.claim; a row the
//! routed union holds is written in its own legacy ledger, crate::legacy; update's leg is crate::update), behind the
//! gates fleetd/ownerops.py puts in front of every task op. Each answers stdout, stderr and an exit code.
//!
//! Not built yet, each refused by name rather than ignored: reading the routed union (crate::union) from
//! `list --evidence` and `--force` (the override door). `--affects` admits through `fleetd_seats::restlive::admit`
//! over `HomeAuthority`, and a close or observation that cites a commit is proven by crate::commitproof before the write.
//!
//! RETIRED, never to be ported (owner 12-12 05:35Z, ledger proposal point 5): gen3's add-fold, which landed an add on the
//! open row whose title shared words with it (follow.add_fold_min_shared, follow.add_fold_min_overlap, follow.add_closest,
//! and `--new` to opt out). A spaced sample of 20 folds read 12 as a different case (ledger-eval-1212), so it hid new work
//! inside unrelated rows. An add files its own row; a machine producer's repeats count into one row only by its exact
//! cause (`fab task report --cause`, crate::report).

mod close;

use crate::argv::{self, Opt, TASK_FLAGS, TASK_USAGE};
use crate::clock::{ago, iso, now, parse_duration, parse_when};
use crate::legacy::{self, Home};
use crate::record::{closed, f, s, Expect, Record, Row};
use crate::settings::Settings;
use crate::text::{self, field, repr};
use crate::Caller;
use crate::Tasks;
use fleetd_infra::duty::{Refusal, Roster};
use std::path::Path;
use serde_json::{json, Map, Value};
pub(crate) use fleetd_infra::json::truthy;

/// The claim ref a seat's `fab task claim` writes (gen3 CLAIM_REF), the helper pool's own spelling.
pub(crate) const CLAIM_REF: &str = "claimed:";
/// Refs one record carries (gen3 REFS_MAX) and criteria it keeps (gen3 `_record`'s slice): the row's shape.
pub(crate) const REFS_MAX: usize = 12;
pub(crate) const CRITERIA_MAX: usize = 7;
/// How much of a row's next act and title a list line keeps (gen3 NEXT_CELL_CHARS and `list_title`).
const NEXT_CELL_CHARS: usize = 36;
const LIST_TITLE_CHARS: usize = 70;
/// gen3 unchanged.TAIL: the one line a verb whose target already holds the ask answers.
const UNCHANGED_TAIL: &str = "nothing was written and nobody was told";
pub(crate) const FIRST_RECORD: &str = "A task enters the record with `fab task add TITLE --act TEXT --due WHEN` (which mints the next task/N) or `fleet step task/N --act TEXT --due WHEN` on an id you hold; a goal with `fab goal add`";

/// What a verb says: its stdout and stderr lines, in order within each, and its exit code.
#[derive(Default)]
pub struct Say {
    out: Vec<String>,
    err: Vec<String>,
    pub code: i32,
}

impl Say {
    pub(crate) fn out(&mut self, text: &str) {
        self.out.extend(text.split('\n').map(str::to_owned));
    }

    pub(crate) fn err(&mut self, text: &str) {
        self.err.extend(text.split('\n').map(str::to_owned));
    }

    pub(crate) fn fail(mut self, code: i32, text: &str) -> Say {
        self.err(text);
        self.code = code;
        self
    }

    /// Its stdout lines, as gen3's owner.run answers them (chatops._answer `lines`).
    pub fn lines(&self) -> &[String] {
        &self.out
    }

    /// Its stderr lines (chatops._answer `notes`).
    pub fn notes(&self) -> &[String] {
        &self.err
    }

    pub fn stdout(&self) -> String {
        self.out.iter().map(|l| format!("{l}\n")).collect()
    }

    pub fn stderr(&self) -> String {
        self.err.iter().map(|l| format!("{l}\n")).collect()
    }
}

/// gen3 unchanged.said: the one line a verb whose target already holds the ask answers.
pub(crate) fn said(subject: &str, state: &str) -> String {
    format!("{subject}: already {state}: {UNCHANGED_TAIL}")
}

/// Outcome error from a task op: either a typed protocol refusal (e.g. `AUTH_DENIED` when a key was revoked while
/// a commit proof ran outside the writer lock, gen3 55d7c3c40b9d) or an unreadable task record (`task_unavailable`).
pub(crate) enum TaskError {
    Refused(Refusal),
    Unavailable(String),
}

impl From<String> for TaskError {
    fn from(why: String) -> Self {
        TaskError::Unavailable(why)
    }
}

/// Re-admit the proved caller against the live identity store after stepping outside the writer lock (gen3 55d7c3c40b9d):
/// a key revoked, session closed, or grant withdrawn while a commit proof ran refuses `AUTH_DENIED` and writes nothing.
fn readmit_caller(raw_caller: Option<&Value>, roster: &dyn Roster) -> Result<(), Refusal> {
    let Some(raw) = raw_caller else { return Ok(()); };
    let cap = raw.get("capabilities").and_then(Value::as_array)
        .and_then(|caps| caps.iter().filter_map(Value::as_str).find(|c| *c == "events.append")
            .or_else(|| caps.iter().filter_map(Value::as_str).next()))
        .unwrap_or("events.append");
    roster.authorize(raw, cap)
}

fn check_readmit(recheck_caller: Option<&Value>, roster: &dyn Roster, auth_refusal: &mut Option<Refusal>) -> Result<(), String> {
    if let Err(refusal) = readmit_caller(recheck_caller, roster) {
        let reason = refusal.reason;
        *auth_refusal = Some(refusal);
        return Err(reason.to_owned());
    }
    Ok(())
}

fn nonempty<'a>(rec: &'a Row, key: &str, default: &'a str) -> &'a str {
    let v = s(rec, key);
    if v.is_empty() { default } else { v }
}

fn emit_json<E>(say: &mut Say, encoded: Result<Vec<u8>, E>) {
    say.out(&String::from_utf8_lossy(&encoded.unwrap_or_default()));
}

fn has_check(rec: &Row) -> bool {
    rec.get("check").is_some_and(|c| !c.is_null() && c != &json!({}))
}

fn amend_note(verb: &str, got: &argv::Parsed) -> String {
    if verb == "observed" {
        flag(&got.opts, "evidence").unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        got.text.join(" ")
    }
}

fn resolve_single_id(record: &Record, verb: &str, words: &[String], bare_tail: &str) -> Result<String, String> {
    if words.len() != 1 {
        return Err(format!("fab task {verb}: name one ID\n{TASK_USAGE}"));
    }
    match task_id(&words[0], record) {
        Err(why) => Err(format!("fab task {verb}: {why}{bare_tail}")),
        Ok(None) => Err(not_an_id(verb, &words[0])),
        Ok(Some(rid)) => Ok(rid),
    }
}

/// One task op. `cwd` is the caller's working directory, which the commit-citation door asks first when it belongs to the
/// row's project (gen3 taskverbs.commit_proof). Err is a record that could not be read: UNKNOWN, never absent.
#[cfg(test)]
pub(crate) fn task(
    t: &Tasks,
    verb: &str,
    args: &[String],
    caller: &Caller,
    roster: &dyn Roster,
    cwd: Option<&str>,
) -> Result<Say, String> {
    match task_call(t, verb, args, caller, None, roster, cwd) {
        Ok(say) => Ok(say),
        Err(TaskError::Unavailable(why)) => Err(why),
        Err(TaskError::Refused(r)) => Err(format!(
            "{}: {}",
            r.reason,
            r.detail.unwrap_or_default()
        )),
    }
}

pub(crate) fn task_call(
    t: &Tasks,
    verb: &str,
    args: &[String],
    caller: &Caller,
    raw_caller: Option<&Value>,
    roster: &dyn Roster,
    cwd: Option<&str>,
) -> Result<Say, TaskError> {
    let mut say = Say::default();
    if argv::asks_help(args) {
        say.out(if verb == "standdown" {
            "usage: fab task standdown ID REASON... --until WHEN\nHold a native task until a future duration or UTC date/timestamp without changing its state."
        } else {
            TASK_USAGE
        });
        return Ok(say);
    }
    // `handoff` is its own door (gen3 ownerops routes it to Follow.handoff/handoff_many and taskverbs.legacy_handoff):
    // one row or a family moves owner in whichever ledger holds it, and the seats involved are told by DM.
    if verb == "handoff" {
        return crate::handoff::handoff(t, args, caller, roster).map_err(TaskError::Unavailable);
    }
    if verb == "close" || verb == "observed" {
        let flag = args.iter().take_while(|w| *w != "--").map(|w| w.split('=').next().unwrap_or(w))
            .find(|f| ["--by-run", "--screenshot", "--page"].contains(f));
        if let Some(flag) = flag {
            return Ok(say.fail(2, &format!("fab task {verb}: {flag} waits on the native proof seam; no attestation was recorded")));
        }
    }
    // These verbs' own parsers read their options, including --flag=VALUE, without the generic guard.
    let mut words = vec![verb.to_owned()];
    words.extend_from_slice(args);
    if let Some(refused) = (!matches!(verb, "update" | "standdown")).then(|| argv::unknown_flag(&words)).flatten() {
        return Ok(say.fail(2, &refused));
    }
    if matches!(verb, "claim" | "comment" | "close" | "observed" | "standdown" | "update") {
        return fenced(t, say, verb, args, caller, raw_caller, roster, cwd);
    }
    // Show and list read the same routed rows as fenced writes; add mints past every id the routed union holds.
    // The union's lock is always taken before the record's.
    let union = matches!(verb, "add" | "report" | "show" | "list")
        .then(|| Settings::load(t.root()).and_then(|st| t.union_rows(&st)));
    let domain = t.custody_domain.lock().unwrap_or_else(|e| e.into_inner()).clone();
    t.with_record(|record| {
        record.refresh()?;
        Ok(match verb {
            "show" | "list" | "priorities" | "history" | "add" => {
                cmd_task(record, t.root(), domain.as_ref(), say, verb, args, caller, roster, union.as_ref(), cwd)
            }
            "place" => crate::places::command(record, t.root(), say, args, caller)?,
            _ => crate::report::command(record, say, args, caller, roster, union.as_ref()),
        })
    })
    .map_err(TaskError::Unavailable)
}

/// gen3 TASK_LEG_FLAGS: the fields each leg reads; another leg's flag is refused rather than ignored.
fn leg_flags(verb: &str) -> &'static [&'static str] {
    match verb {
        "show" => &["json", "project", "ledger"],
        "list" => &["json", "all", "owner", "mine", "project", "all_projects", "evidence"],
        "add" => &["next", "due", "recheck", "priority", "title", "criteria", "owner", "project", "refs", "affects", "go_live_down"],
        "priorities" => &["json", "all", "owner", "mine", "project", "all_projects"],
        "history" => &["json"],
        _ => &[],
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_task(
    record: &mut Record, root: &Path, domain: Option<&crate::custodyserve::Domain>, mut say: Say, verb: &str, args: &[String],
    caller: &Caller, roster: &dyn Roster, union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>, cwd: Option<&str>,
) -> Say {
    if args.len() == 1 && args[0] == "help" {
        say.err(TASK_USAGE);
        say.code = if verb == "history" { 2 } else { 0 };
        return say;
    }
    let (fields, words) = match argv::take(args, &TASK_FLAGS) {
        Ok(taken) => taken,
        Err(e) => return say.fail(2, &format!("fab task {verb}: {e}")),
    };
    let mut foreign: Vec<&String> = fields.keys().filter(|k| !leg_flags(verb).contains(&k.as_str())).collect();
    foreign.sort();
    if !foreign.is_empty() {
        let named: Vec<String> = foreign.iter().map(|k| format!("--{}", k.replace('_', "-"))).collect();
        let be = if foreign.len() == 1 { "is" } else { "are" };
        return say.fail(2, &format!("fab task {verb}: {} {be} not read by this verb\n{TASK_USAGE}", named.join(", ")));
    }
    if let Some(stray) = words.iter().find(|w| w.starts_with('-')) {
        return say.fail(2, &format!("fab task {verb}: unknown flag {stray}\n{TASK_USAGE}"));
    }
    match verb {
        "add" => add(record, root, domain, say, fields, words, caller, roster, union, cwd),
        "show" => show(record, say, &fields, &words, union),
        "history" => history(record, say, &fields, &words),
        _ => list(record, say, verb, &fields, &words, caller, union),
    }
}

pub(crate) fn flag<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    fields.get(key).and_then(Value::as_str)
}

pub(crate) fn switch(fields: &Map<String, Value>, key: &str) -> bool {
    fields.get(key) == Some(&Value::Bool(true))
}

/// The N of a `task/N` id (gen3 `_taken_ids`: the id's own tail, when it is all digits).
pub(crate) fn task_number(id: &str) -> Option<u64> {
    id.strip_prefix("task/")
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
}

/// gen3 `task_id`: task/N, goal/N and a project's own id stand as written; a bare N names only the caller's own
/// project's record, and gen5 has no project registry yet, so a bare number refuses, naming every record numbered N.
fn task_id(token: &str, record: &Record) -> Result<Option<String>, String> {
    let t = token.trim();
    let digits = t.strip_prefix('#').unwrap_or(t);
    if !number(digits) {
        return Ok((goal_id(t) || full_task_id(t)).then(|| t.to_owned()));
    }
    let mut named: Vec<&str> = record.ids().filter(|id| id.rsplit('/').next() == Some(digits)).map(String::as_str).collect();
    named.sort_by(|a, b| (!a.starts_with("task/"), *a).cmp(&(!b.starts_with("task/"), *b)));
    let named = if named.is_empty() { format!("none: no record is numbered {digits}") } else { named.join(", ") };
    Err(format!("{t} is a bare number, and a bare number names only a record of your own project: no cwd named the caller's project. Name the full id: {named}"))
}

/// `task_id` for a door that names its own message on a token no record reads: the resolved id, or why it is not one
/// (`task_id`'s bare-number refusal, or this verb's "not a task id" for a word that names no id shape).
pub(crate) fn resolve_task_id(token: &str, record: &Record) -> Result<String, String> {
    match task_id(token, record)? {
        Some(rid) => Ok(rid),
        None => Err(format!(
            "{} is not a task id: want task/N, N, #N or goal/N",
            repr(token)
        )),
    }
}

fn number(n: &str) -> bool {
    !n.is_empty() && n.len() <= 9 && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
}

/// gen3 GOAL_ID: goal/N.
pub(crate) fn goal_id(t: &str) -> bool {
    t.strip_prefix("goal/").is_some_and(number)
}

/// gen3 TASK_ID: a lowercase prefix of up to 41 characters, a slash, N.
pub(crate) fn full_task_id(t: &str) -> bool {
    let Some((prefix, n)) = t.split_once('/') else {
        return false;
    };
    let first_ok = prefix.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit());
    first_ok
        && prefix.len() <= 41
        && prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
        && number(n)
}

fn not_an_id(verb: &str, word: &str) -> String {
    format!(
        "fab task {verb}: {} is not a task id: want task/N, N, #N or goal/N",
        repr(word)
    )
}

// ---- reads ----------------------------------------------------------------------------------------------------

fn show(
    record: &Record, mut say: Say, fields: &Map<String, Value>, words: &[String],
    union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>,
) -> Say {
    let rid = match resolve_single_id(record, "show", words, ". Nothing was read") {
        Ok(rid) => rid,
        Err(msg) => return say.fail(2, &msg),
    };
    let want = flag(fields, "ledger");
    if let Some(other) = want.filter(|w| !matches!(*w, "native" | "union")) {
        return say.fail(2, &format!("fab task show: --ledger {} is not a ledger this verb reads; it answers from two — `native` (the clock record `fleet step` writes) or `union` (the routed task fold the ledger gate counts)\n{TASK_USAGE}", repr(other)));
    }
    let native = record.get(&rid);
    let legacy = match union {
        Some(Ok(rows)) if rows.bound || want != Some("union") => rows.get(&rid),
        Some(Err(why)) if want == Some("union") || (want.is_none() && native.is_none_or(closed)) => {
            return say.fail(2, &format!("fab task show: routed task union UNKNOWN: {why}"));
        }
        _ if want == Some("union") => {
            return say.fail(2, "fab task show --ledger union: this record is not bound to a task fold, so there is no union row to read. Nothing was read");
        }
        _ => None,
    };
    // The same precedence as `fab task close`. An explicit ledger never substitutes a row from the other one.
    let (rec, is_legacy) = match want {
        Some("native") => (native, false),
        Some("union") => (legacy, true),
        _ => match legacy::pick(native, legacy) {
            Home::Native => (native, false),
            Home::Legacy => (legacy, true),
            Home::Absent => (None, false),
        },
    };
    let Some(rec) = rec else {
        let looked = match want {
            Some("union") => "the routed task union",
            Some("native") => "the native record",
            _ => "the native record and the routed task union",
        };
        return say.fail(1, &format!("fab task show: no record {rid} in {looked}. A task enters the native record with `fleet step {rid} --act TEXT --due WHEN`; `fab task list` shows what is open"));
    };
    if switch(fields, "json") {
        let shown = if is_legacy { rec.clone() } else { shown_row(record, rec, now()) };
        emit_json(&mut say, fleetd_infra::json::encode(&shown));
    } else if is_legacy {
        say.out(&format!("{} [{}] {} (routed task union)", s(rec, "id"), s(rec, "status"), label(rec)));
        for key in ["owner", "priority", "project", "next", "note", "closed_reason"] {
            let value = s(rec, key);
            if !value.is_empty() { say.out(&format!("  {key:<13} {value}")); }
        }
    } else {
        for line in show_lines(record, rec) { say.out(&line); }
    }
    if !switch(fields, "json") {
        if let Some(p) = obj(rec, "close_proposal") {
            say.out(&format!("  NOT closed: {} proposed {}; project lead must confirm with the same evidence", s(p, "by"), s(p, "reason")));
        }
    }
    say
}

fn history(record: &Record, mut say: Say, fields: &Map<String, Value>, words: &[String]) -> Say {
    let rid = match resolve_single_id(record, "history", words, "") {
        Ok(rid) => rid,
        Err(msg) => return say.fail(2, &msg),
    };
    let hist = match record.history(&rid) {
        Ok(hist) => hist,
        Err(why) => return say.fail(1, &format!("fab task history: {why}")),
    };
    if hist.is_empty() { return say.fail(1, &format!("fab task: no record history {rid}")); }
    if switch(fields, "json") {
        emit_json(&mut say, fleetd_infra::json::encode(&hist));
        return say;
    }
    for h in &hist {
        say.out(&format!("{}  {:<9} {:<16} {}", iso(f(h, "at").unwrap_or(0.0)), s(h, "ev"), text::cut(s(h, "by"), 16), s(h, "note")));
    }
    say
}

/// The project a row is tagged with (gen3 taskrows.tagged_project): its `about`, else its `project`; untagged is None.
/// gen3 follow.py `_rank`: the `fab task priorities` sort key. Rank order in the live `tasks.priorities` set (a rank
/// it does not hold sorts after every one it does), then the next clock event, then filing order, then the id.
fn rank<'a>(record: &Record, row: &'a Row) -> (usize, f64, f64, &'a str) {
    let ranks = &record.settings.priorities;
    let at = row.get("priority").and_then(Value::as_str).and_then(|p| ranks.iter().position(|r| r == p));
    (
        at.unwrap_or(ranks.len()),
        deadline(record, row).map_or(f64::INFINITY, |d| d.0),
        row.get("created").and_then(Value::as_f64).filter(|c| *c != 0.0).unwrap_or(0.0),
        s(row, "id"),
    )
}

pub(crate) fn tagged_project(row: &Row) -> Option<&str> {
    [s(row, "about"), s(row, "project")]
        .into_iter()
        .find(|p| !p.is_empty())
}

/// `fab task list` and `fab task priorities` (gen3 follow.py cmd_task's shared leg): the same rows, the second sorted by
/// rank, deadline and filing order (`rank`). `list` also tails the routed union's rows no live native id supersedes
/// (gen3 `_canonical_listed`): a per-project row such as demo/101 lists as it is, open rows by default and closed
/// rows with --all. `priorities` reads the native record alone, as gen3's does.
fn list(
    record: &Record, mut say: Say, verb: &str, fields: &Map<String, Value>, words: &[String], caller: &Caller,
    union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>,
) -> Say {
    if let Some(word) = words.first() {
        return say.fail(2, &format!("fab task {verb}: unexpected {}\n{TASK_USAGE}", repr(word)));
    }
    let project = flag(fields, "project");
    if switch(fields, "all_projects") {
        if let Some(p) = project {
            return say.fail(2, &format!("fab task {verb}: --project {p} and --all-projects name two different scopes and cannot be combined; pass --project {p} for that project's rows, or --all-projects for every project's"));
        }
    }
    if switch(fields, "evidence") {
        let narrowed: Vec<&str> = [
            ("--owner", fields.contains_key("owner")), ("--mine", switch(fields, "mine")),
            ("--project", project.is_some()), ("--all-projects", switch(fields, "all_projects")), ("--all", switch(fields, "all")),
        ].into_iter().filter_map(|(flag, on)| on.then_some(flag)).collect();
        if !narrowed.is_empty() {
            return say.fail(2, &format!("fab task list: --evidence counts the fold's ended rows and cannot be narrowed by {} — it answers the whole fold or nothing", narrowed.join(", ")));
        }
        return say.fail(2, "fab task list --evidence: this record is not bound to a task fold, so the count is UNKNOWN, not zero");
    }
    let owner = if switch(fields, "mine") {
        let Some(name) = caller.name else {
            return say.fail(2, &format!("fab task {verb} --mine: no seat key was proved on this call, so there is no 'mine'"));
        };
        Some(name)
    } else {
        flag(fields, "owner")
    };
    let project = project.filter(|_| !switch(fields, "all_projects"));
    let all = switch(fields, "all");
    let mut rows: Vec<&Row> = record.items(all).into_iter()
        .filter(|r| owner.is_none_or(|o| s(r, "owner") == o) && project.is_none_or(|p| tagged_project(r) == Some(p)))
        .collect();
    if verb == "priorities" {
        rows.sort_by(|a, b| rank(record, a).partial_cmp(&rank(record, b)).unwrap_or(std::cmp::Ordering::Equal));
    }
    // gen3 `_canonical_listed`: the fold's rows no native id in this listing's open/closed scope supersedes, narrowed
    // by the same owner and project. The owner filter applies only after the supersession set is computed, so a
    // handoff's old owner cannot rediscover the row through its obsolete union copy. Only `list` reads the fold;
    // `priorities` does not, as gen3's does not.
    let urows = if verb == "list" {
        Some(match union {
            Some(Ok(rows)) => std::sync::Arc::clone(rows),
            Some(Err(why)) => return say.fail(2, &format!("fab task list: the canonical task fold is UNKNOWN: {why}")),
            None => return say.fail(2, "fab task list: this record is not bound to a task fold, so the union tail is UNKNOWN, not absent"),
        })
    } else {
        None
    };
    let mut listed: Vec<&Row> = Vec::new();
    if let Some(fold) = urows.as_ref() {
        let native_ids: std::collections::HashSet<&str> = record.items(all).iter().map(|r| s(r, "id")).collect();
        listed = fold.rows.iter()
            .filter(|(key, row)| {
                let rid = row.get("id").and_then(Value::as_str).unwrap_or(key.as_str());
                if native_ids.contains(rid) || (!all && !legacy::open(row)) {
                    return false;
                }
                if owner.is_some_and(|o| s(row, "owner") != o) {
                    return false;
                }
                project.is_none_or(|p| tagged_project(row) == Some(p))
            })
            .map(|(_, row)| &**row)
            .collect();
    }
    let now = now();
    if switch(fields, "json") {
        let mut shown: Vec<Row> = rows.iter().map(|r| shown_row(record, r, now)).collect();
        shown.extend(listed.iter().map(|r| (*r).clone()));
        emit_json(&mut say, fleetd_infra::json::encode(&shown));
        return say;
    }
    if rows.is_empty() && listed.is_empty() {
        let open = if all { "" } else { "open " };
        let whose = owner.map(|o| format!(" owned by {o}")).unwrap_or_default();
        say.out(&format!("no {open}records{whose}. {FIRST_RECORD}"));
        return say;
    }
    for rec in rows {
        let shown = shown_state(record, rec, now);
        // A row the reader holds as abandoned(stale) owes no live due date: its clock reads stopped, not "due in 8h"
        // (owner 12-12, ledger follow-on item 1). The stored due still rides in --json, which carries the whole row.
        let d = if shown == STALE {
            "-".to_owned()
        } else {
            deadline(record, rec).map(|(at, what)| {
                let stamp = iso(at);
                format!("{what} {}", stamp.get(5..16).unwrap_or(&stamp))
            }).unwrap_or_else(|| "-".into())
        };
        say.out(&format!("{:<3} {:<12} {:<9} {:<16} {:<18} {:<36} {}",
            nonempty(rec, "priority", "-"), s(rec, "id"), shown, text::cut(s(rec, "owner"), 16), d, next_cell(rec), list_title(rec)));
    }
    for rec in listed {
        // gen3's listed line: the fold row's own hot fields in the same columns, the clock column "-" (a union row
        // carries no native deadline), and the title cut raw at 70 rather than suppressed when it repeats its id.
        let field = |key: &str| rec.get(key).filter(|v| truthy(v)).map(plain).unwrap_or_default();
        let dash = |v: String| if v.is_empty() { "-".to_owned() } else { v };
        say.out(&format!("{:<3} {:<12} {:<9} {:<16} {:<18} {:<36} {}",
            dash(field("priority")), dash(field("id")), dash(field("status")), text::cut(&field("owner"), 16), "-", next_cell(rec), text::cut(&field("title"), 70)));
    }
    say
}

pub(crate) fn next_cell(rec: &Row) -> String {
    let act = s(rec, "next").split_whitespace().collect::<Vec<_>>().join(" ");
    if act.is_empty() { "-".into() } else if act.chars().count() <= NEXT_CELL_CHARS { act } else { format!("{}…", text::cut(&act, NEXT_CELL_CHARS - 1)) }
}

pub(crate) fn list_title(rec: &Row) -> String {
    let title = s(rec, "title");
    if title.is_empty() || title == s(rec, "id") { String::new() } else { text::cut(title, LIST_TITLE_CHARS) }
}

pub(crate) fn label(rec: &Row) -> String {
    let title = s(rec, "title");
    if !title.is_empty() && title != s(rec, "id") { title.to_owned() } else { format!("next: {}", nonempty(rec, "next", "not named")) }
}

pub(crate) fn obj<'a>(rec: &'a Row, key: &str) -> Option<&'a Row> {
    rec.get(key)
        .and_then(Value::as_object)
        .filter(|o| !o.is_empty())
}

/// gen3 `deadline`: the record's next clock event (epoch, what): due, stale, round, retry, lead or phone.
/// What a reader shows for a stale row (owner 12-12 05:35Z, ledger proposal point 4).
pub(crate) const STALE: &str = "abandoned(stale)";

/// RECHECK, NOT DUE (owner 12-12 05:35Z, ledger proposal point 4): the state `list`, `show` and `priorities` show for
/// `rec` at `now`. An open task row nobody has spoken for in `tasks.stale_days` (`spoken_at`) reads `abandoned(stale)`; a
/// row gen3's due pager marked `late` (its `goal-steps` `late` event) otherwise reads `open`, because a fixed due date no
/// longer makes a row late (12-12: 386 of 494 live rows were past due, median 4.2 days). Derived on every read and never
/// written, so a comment, a commit naming the row or a reopen restores it, and no row is deleted.
pub(crate) fn shown_state(record: &Record, rec: &Row, now: f64) -> String {
    let state = s(rec, "state");
    if s(rec, "kind") != "task" || !matches!(state, "open" | "active" | "late") {
        return state.to_owned();
    }
    if record.settings.stale_days > 0.0 && now >= stale_at(record, rec) {
        return STALE.to_owned();
    }
    if state == "late" { "open".to_owned() } else { state.to_owned() }
}

/// When an open task row turns stale: `tasks.stale_days` past the last time it was spoken for (0 turns the clock off:
/// `shown_state` asks this only when it is on).
pub(crate) fn stale_at(record: &Record, rec: &Row) -> f64 {
    spoken_at(rec) + record.settings.stale_days * 86_400.0
}

/// The last time a row was spoken for: its filing, its newest comment, its newest observation (a seat's, or a commit on
/// the trunk naming it: fleetd-gates land meter `trunk_cites`), or its last add (`fleet step` reopens a row by adding it
/// again). A claim, a handoff or a clock move is bookkeeping, not a word on the work, so it never counts.
pub(crate) fn spoken_at(rec: &Row) -> f64 {
    let comments = rec.get("comments").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|c| c.get("at").or_else(|| c.get("ts")).and_then(Value::as_f64));
    let observed = obj(rec, "observed").and_then(|o| f(o, "ts"));
    let added = matches!(s(rec, "ev"), "add" | "comment" | "observed").then(|| f(rec, "at")).flatten();
    [f(rec, "created"), observed, added].into_iter().flatten().chain(comments).fold(0.0, f64::max)
}

/// A row as a reader shows it: `state` is `shown_state`, and the state the record holds rides beside it as `recorded_state`
/// when the two differ.
pub(crate) fn shown_row(record: &Record, rec: &Row, now: f64) -> Row {
    let mut row = rec.clone();
    let shown = shown_state(record, rec, now);
    if shown != s(rec, "state") {
        row.insert("recorded_state".into(), Value::from(s(rec, "state")));
        row.insert("state".into(), Value::from(shown));
    }
    row
}

pub(crate) fn deadline(record: &Record, rec: &Row) -> Option<(f64, &'static str)> {
    let state = s(rec, "state");
    if closed(rec) || state == "met" {
        return None;
    }
    let mut cands: Vec<(f64, &'static str)> = Vec::new();
    let paged = obj(rec, "paged");
    if let Some(p) = paged {
        let tries = p.get("tries").and_then(Value::as_u64).unwrap_or(0);
        if p.get("delivered") == Some(&Value::Bool(false)) && tries < record.settings.page_tries {
            cands.push((
                f(p, "at").unwrap_or(0.0) + record.settings.page_retry_s,
                "retry",
            ));
        }
    }
    let (told, led) = (obj(rec, "told"), obj(rec, "led"));
    if (state == "late" || state == "orphaned") && paged.is_none() {
        match (told.and_then(|t| f(t, "page_at")), led) {
            (Some(page_at), None) => cands.push((page_at, "lead")),
            (_, Some(l)) if f(l, "phone_at").is_some() => {
                cands.push((f(l, "phone_at").unwrap_or(0.0), "phone"))
            }
            _ => {}
        }
    }
    let earliest = |c: Vec<(f64, &'static str)>| {
        c.into_iter()
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)))
    };
    if state == "orphaned" {
        return earliest(cands);
    }
    let recheck = f(rec, "recheck_s").filter(|r| *r != 0.0);
    if state != "late" {
        if let Some(due) = f(rec, "due") { cands.push((due, "due")); }
        if let (Some(r), false) = (recheck, has_check(rec)) {
            cands.push((f(rec, "touched").unwrap_or(0.0) + r, "stale"));
        }
    }
    if let Some(at) = round_at(rec) { cands.push((at, "round")); }
    earliest(cands)
}

/// When a checked goal's next round is due (gen3 `deadline`'s round leg): its last touch plus its recheck, while it is
/// neither closed, met nor orphaned. The goal loop (crate::goalround) runs the round then.
pub(crate) fn round_at(rec: &Row) -> Option<f64> {
    if closed(rec) || matches!(s(rec, "state"), "met" | "orphaned") { return None; }
    let recheck = f(rec, "recheck_s").filter(|r| *r != 0.0)?;
    has_check(rec).then(|| f(rec, "touched").unwrap_or(0.0) + recheck)
}

/// Python's %g for the numbers a row carries: whole numbers without a point.
fn g(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

pub(crate) fn show_lines(record: &Record, rec: &Row) -> Vec<String> {
    let now = now();
    let shown = shown_state(record, rec, now);
    let state = shown.as_str();
    let priority = s(rec, "priority");
    let mut out = vec![
        format!("{} [{}] {}", s(rec, "id"), state, label(rec)),
        format!("  owner     {}{}", s(rec, "owner"), if priority.is_empty() { String::new() } else { format!("  priority {priority}") }),
        format!("  next      {}", nonempty(rec, "next", "not named")),
        // An abandoned(stale) row owes no live due date and no running clock (owner 12-12, ledger follow-on item 1);
        // the stored due still rides in --json, which carries the whole row.
        format!("  due       {}", if state == STALE { "none".to_owned() } else { f(rec, "due").map_or("none".into(), |d| format!("{} ({})", iso(d), ago(now - d))) }),
        format!("  recheck   {}", f(rec, "recheck_s").filter(|r| *r != 0.0).map_or("none".into(), |r| format!("every {}", ago(-r).replace(" from now", "")))),
        format!("  clock     {}", if state == STALE { format!("stopped ({state})") } else { deadline(record, rec).map_or(format!("stopped ({state})"), |(at, what)| format!("{what} at {}", iso(at))) }),
    ];
    if let Some(c) = obj(rec, "check") {
        let (bar, repo) = (obj(c, "bar"), s(c, "repo"));
        out.push(format!("  check     {}  bar {}{}{}", s(c, "cmd"), bar.map_or("", |b| s(b, "op")),
            g(bar.and_then(|b| f(b, "value")).unwrap_or(0.0)), if repo.is_empty() { String::new() } else { format!("  repo {repo}") }));
        if !s(c, "host").is_empty() {
            out.push(format!("  host      {}  (host-bound: every round runs there, or records RED)", s(c, "host")));
        }
        for path in c.get("inputs").and_then(Value::as_array).into_iter().flatten() {
            out.push(format!("  input     {}", path.as_str().unwrap_or("")));
        }
    }
    if let Some(r) = obj(rec, "round") {
        let pass = r.get("pass") == Some(&Value::Bool(true));
        let what = match f(r, "metric") {
            Some(m) => format!("{} vs {}", g(m), r.get("bar").map(plain).unwrap_or_default()),
            None => s(r, "why").to_owned(),
        };
        let rounds = rec.get("rounds").and_then(Value::as_u64).unwrap_or(0);
        out.push(format!("  last      round {rounds} {} {what} at {}", if pass { "PASS" } else { "FAIL" }, iso(f(r, "at").unwrap_or(0.0))));
        if !s(r, "next_bar").is_empty() {
            out.push(format!("  next bar  {} proposed (accept: fab goal revise {} --bar '{}')", s(r, "next_bar"), s(rec, "id"), s(r, "next_bar")));
        }
    }
    for (key, word) in [("criteria", "criterion"), ("refs", "ref      ")] {
        for item in rec.get(key).and_then(Value::as_array).into_iter().flatten() {
            out.push(format!("  {word} {}", plain(item)));
        }
    }
    for (key, word) in [("continues", "continues"), ("slowed", "slowed   ")] {
        if rec.get(key).is_some_and(truthy) {
            out.push(format!("  {word} {}", plain(&rec[key])));
        }
    }
    if let Some(t) = obj(rec, "told") {
        out.push(format!("  told      {} at {}; its project lead is told at {} if nothing moves",
            plain(t.get("why").unwrap_or(&Value::Null)), iso(f(t, "at").unwrap_or(0.0)), iso(f(t, "page_at").unwrap_or(0.0))));
    }
    if let Some(l) = obj(rec, "led") {
        let phone = match f(l, "phone_at") {
            Some(at) if at != 0.0 => format!("; the phone rung at {}", iso(at)),
            _ => "; no phone rung (not one of follow.phone_priorities)".into(),
        };
        out.push(format!("  lead      {} at {} ({}){phone}", nonempty(l, "lead", "UNREAD"), iso(f(l, "at").unwrap_or(0.0)), nonempty(l, "how", "?")));
    }
    if let Some(p) = obj(rec, "paged") {
        if p.get("held").is_some_and(truthy) {
            out.push(format!("  phone     held at {}: {}", iso(f(p, "at").unwrap_or(0.0)), plain(&p["held"])));
        } else {
            let delivered = match p.get("delivered") {
                Some(Value::Bool(true)) => "delivered",
                Some(Value::Bool(false)) => "undelivered",
                _ => "sending",
            };
            out.push(format!("  paged     {} at {}, {delivered}", plain(p.get("why").unwrap_or(&Value::Null)), iso(f(p, "at").unwrap_or(0.0))));
        }
    }
    if let (Some(qa), false) = (obj(rec, "qa_close"), closed(rec)) {
        let (command, who) = qa_remedy(s(rec, "id"));
        out.push(format!("  QA        NOT closed: {}; {who}: `{command}`", s(qa, "why")));
    }
    if let Some(o) = obj(rec, "observed") { out.push(format!("  observed  by {}: {}", s(o, "by"), s(o, "evidence"))); }
    if let Some(c) = obj(rec, "closed") { out.push(format!("  closed    {state} by {}: {}", s(c, "by"), s(c, "why"))); }
    if let Some(u) = obj(rec, "closed_unverified") {
        out.push(format!("  unverified {} (by {})", nonempty(u, "why", "closed on prose"), nonempty(u, "by", "unknown")));
    }
    let archive = crate::archive::Archive::of(&record.settings);
    out.extend(crate::archive::summary_line(rec, archive.dir.as_deref()).map(|l| l[2..].to_owned()));
    let comments: Vec<&Row> = rec.get("comments").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_object).filter(|c| c.get("text").is_some_and(truthy)).collect();
    if !comments.is_empty() {
        let shown = record.settings.show_comment_count.min(comments.len());
        out.push(format!("  comments {} (last {shown} shown)", comments.len()));
        for c in &comments[comments.len() - shown..] {
            out.push(format!("  comment   {} {}: {}", nonempty(c, "by", "unknown"), iso(f(c, "at").unwrap_or(0.0)), plain(&c["text"])));
        }
    }
    let rounds = rec.get("rounds").and_then(Value::as_u64).unwrap_or(0);
    let rev = rec.get("rev").and_then(Value::as_u64).filter(|r| *r != 0).unwrap_or(1);
    out.push(format!("  rev {rev}, {rounds} round{}", if rounds == 1 { "" } else { "s" }));
    out
}

/// A member as Python's `%s` prints it, for the strings and numbers rows carry.
pub(crate) fn plain(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

// ---- add ------------------------------------------------------------------------------------------------------

/// Whose work a row filed from `cwd` is (gen3 follow.py cmd_task's add leg over `Scope`): the project the registry gives
/// that directory, `fleet` when none claims it or when it is one of fleet's own (`follow.ledger_seat_projects`). An unread
/// registry tags nothing: None, which the add prints as UNKNOWN. Err refuses a directory of an UMBRELLA project, whose
/// folder is there and is no git checkout: it holds other projects, so it names no one project's work.
fn filed_from(root: &Path, ours: &[String], cwd: Option<&str>) -> Result<Option<String>, String> {
    let Ok(projects) = crate::lanes::projects(root) else { return Ok(None) };
    let own = crate::update::OWN_PROJECT;
    let about = cwd.and_then(|cwd| fleetd_store::ProjectLens::new(root).project_for_cwd(cwd)).unwrap_or_else(|| own.to_owned());
    let about = if ours.contains(&about) { own.to_owned() } else { about };
    let folder = projects.get(&about).and_then(|p| p.get("path")).and_then(Value::as_str).filter(|f| !f.is_empty());
    match folder.filter(|f| Path::new(f).is_dir() && !Path::new(f).join(".git").exists()) {
        Some(folder) => Err(format!("this directory belongs to project {about}, whose folder {folder} holds other projects and is no git checkout, so it names no one project's work. Name the row's project: fab task add ... --project NAME (for example --project fleet)")),
        None => Ok(Some(about)),
    }
}

#[allow(clippy::too_many_arguments)]
fn add(
    record: &mut Record, root: &Path, domain: Option<&crate::custodyserve::Domain>, mut say: Say, mut fields: Map<String, Value>, words: Vec<String>,
    caller: &Caller, roster: &dyn Roster, union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>, cwd: Option<&str>,
) -> Say {
    let Some(by) = caller.name else {
        return say.fail(2, "fab task add: author UNKNOWN — no seat key was proved on this call. Nothing was written");
    };
    let title = flag(&fields, "title").filter(|t| !t.is_empty()).map(str::to_owned).unwrap_or_else(|| words.join(" "));
    if title.is_empty() { return say.fail(2, &format!("fab task add: a task needs a title\n{TASK_USAGE}")); }
    fields.insert("title".into(), Value::from(title));
    if let Some(project) = flag(&fields, "project").map(str::to_owned) {
        // A named project is proven the way a move proves it (gen3 follow.cmd_task over taskverbs._moved_project).
        let project = match crate::update::moved_project(root, &project) {
            Ok(project) => project,
            Err(e) => return say.fail(2, &format!("fab task add: {e}. Nothing was written")),
        };
        fields.insert("about".into(), Value::from(project.as_str()));
        fields.insert("project".into(), Value::from(project));
    } else {
        match filed_from(root, &record.settings.ledger_seat_projects, cwd) {
            Ok(Some(about)) => { fields.insert("about".into(), Value::from(about)); }
            Ok(None) => {}
            Err(e) => return say.fail(2, &format!("fab task add: {e}. Nothing was written")),
        }
    }
    if fields.get("refs").and_then(Value::as_array).is_some_and(|a| a.iter().any(|r| r.as_str() == Some("place:listed"))) {
        let has_project = !flag(&fields, "about").unwrap_or("").trim().is_empty();
        let owner = flag(&fields, "owner").unwrap_or(by).trim().to_owned();
        if !has_project && (owner.is_empty() || owner.to_lowercase() == "unowned") {
            return say.fail(2, "fab task add: a place:listed row requires a project or an owner");
        }
    }
    let now = now();
    let authority = fleetd_seats::restlive::HomeAuthority {
        global: root.to_path_buf(),
        state_root: domain.map_or_else(|| root.to_path_buf(), |d| d.state_root.clone()),
        chat_dir: domain.map(|d| d.chat_dir.clone()),
        integrator_seat: record.settings.integrator_seat.clone(),
        owner_names: crate::owner::owner_names(&record.settings),
        now,
    };
    let rec = match admit_with_authority(record, "task", &fields, by, now, roster, Some(&authority)) {
        Ok(rec) => rec,
        Err(e) => return say.fail(1, &format!("fab task add: {e}")),
    };
    let held: Vec<&String> = match union {
        Some(Err(why)) => return say.fail(1, &format!("fab task add: the canonical task fold is UNKNOWN: {why}; a new task id cannot be minted on a guess. Re-read with `fleet q tasks`, or name the row's id explicitly")),
        Some(Ok(rows)) => rows.rows.keys().collect(),
        None => Vec::new(),
    };
    let past = held.into_iter().filter_map(|id| task_number(id)).max().unwrap_or(0);
    let written = record.locked(|r| {
        let top = r.ids().filter_map(|id| task_number(id)).max().unwrap_or(0).max(past);
        let mut row = rec;
        row.insert("id".into(), Value::from(format!("task/{}", top + 1)));
        stamp(&mut row, "add", by, Value::Null, now);
        r.publish(row, Expect::Absent)
    });
    match written {
        Err(e) => say.fail(1, &format!("fab task add: {e}")),
        Ok(row) => {
            say.out(&format!("{} add [{}]", s(&row, "id"), s(&row, "state")));
            let about = s(&row, "about");
            say.out(&format!("  about {}", if about.is_empty() { "UNKNOWN" } else { about }));
            if !about.is_empty() {
                say.out(&format!("  retag with fab task update {} --project NAME --because TEXT", s(&row, "id")));
            }
            say
        }
    }
}

/// gen3 `follow._affects`: validate each seat name, dedup in order, and enforce `restlive::MAX`.
fn parse_affects(words: &[Value]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for word in words {
        let raw = word.as_str().map_or_else(|| plain(word), str::to_owned);
        let name = raw.trim();
        if !fleetd_seats::restlive::valid_name(name) {
            return Err(format!("--affects {} is not a seat name (letters, digits, . _ -)", repr(name)));
        }
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_owned());
        }
    }
    if out.len() > fleetd_seats::restlive::MAX {
        return Err(format!(
            "--affects names {} seats, the most a record holds is {}",
            out.len(),
            fleetd_seats::restlive::MAX
        ));
    }
    Ok(out)
}

/// gen3 `_admit` and `_record`: a new task's checked parts, or why it is refused. The id is minted under the lock.
pub(crate) fn admit(record: &Record, kind: &str, fields: &Map<String, Value>, by: &str, now: f64, roster: &dyn Roster) -> Result<Row, String> {
    admit_with_authority(record, kind, fields, by, now, roster, None)
}

fn admit_with_authority(
    record: &Record, kind: &str, fields: &Map<String, Value>, by: &str, now: f64, roster: &dyn Roster,
    authority: Option<&dyn fleetd_seats::restlive::Authority>,
) -> Result<Row, String> {
    // task/13909: over the bound the text is refused, not cut. The bound is a setting (`tasks.field_max`, gen3
    // `follow.TEXT_MAX` 600); the refusal names the bound and the length and points at --criterion, the door for the
    // long part, as the goal side refuses over `goals.field_max` (goalcriteria.rs).
    let max = record.settings.field_max;
    for key in ["title", "next", "criteria", "refs", "go_live_down", "about", "project"] {
        let Some(raw) = fields.get(key) else { continue };
        let words: Vec<&str> = match raw.as_array() {
            Some(items) => items.iter().filter_map(Value::as_str).collect(),
            None => vec![raw.as_str().unwrap_or("")],
        };
        for word in words {
            let n = crate::text::collapse(word).chars().count();
            if n > max {
                let flag = match key { "title" => "--title", "next" => "--act", "criteria" => "--criterion", "refs" => "--ref", "go_live_down" => "--go-live-down", _ => key };
                return Err(format!(
                    "{flag} carries {n} characters, over the {max}-character bound (tasks.field_max) — the record cuts silently no more; put the long part in --criterion and keep this field under {max}"
                ));
            }
        }
    }
    let title = field(flag(fields, "title").unwrap_or(""));
    let owner = field(flag(fields, "owner").filter(|o| !o.is_empty()).unwrap_or(by));
    let next = field(flag(fields, "next").unwrap_or(""));
    if title.is_empty() { return Err(format!("a {kind} needs a title")); }
    if kind == "task" && next.is_empty() { return Err("refused: a task needs its next act (--act TEXT)".into()); }
    let (due, recheck) = clock_of(record, fields, now)?;
    let check = crate::goals::check_of(&record.settings, fields, None)?;
    if check.is_some() && recheck.is_null() { return Err("a check reruns on --recheck DUR; give one".into()); }
    if let Some(p) = flag(fields, "priority") {
        if !record.settings.priorities.iter().any(|r| r == p) {
            return Err(format!("--priority is one of {}", record.settings.priorities.join(", ")));
        }
    }
    let affects = if let Some(raw) = fields.get("affects") {
        let words = raw.as_array().ok_or_else(|| "--affects must be a list of seat names".to_owned())?;
        let seats = parse_affects(words)?;
        if let Some(why) = fleetd_seats::restlive::admit(&seats, by, flag(fields, "go_live_down"), authority) {
            return Err(format!("refused: {why}"));
        }
        (!seats.is_empty()).then_some(seats)
    } else {
        if !flag(fields, "go_live_down").unwrap_or("").trim().is_empty() {
            return Err("--go-live-down names why the seats in --affects must be down; give --affects SEAT with it".into());
        }
        None
    };
    if owner.to_lowercase() != "unowned" {
        match roster.known(&owner) {
            None => return Err(format!("the seat roster is UNKNOWN, so owner {} can't be checked — nothing was recorded", repr(&owner))),
            Some(false) => return Err(format!("owner {} is not a seat on the roster — name the seat that holds this", repr(&owner))),
            Some(true) => {}
        }
    }
    let list = |key: &str, max: usize| -> Value {
        Value::Array(fields.get(key).and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(|w| Value::from(field(w))).take(max).collect())
    };
    let mut row = json!({
        "kind": kind, "title": title, "owner": owner, "next": next, "due": due, "recheck_s": recheck, "check": check,
        "criteria": list("criteria", CRITERIA_MAX), "refs": list("refs", REFS_MAX), "state": "open", "rev": 1, "created": now,
        "touched": now, "round": null, "rounds": 0, "slowed": null, "told": null, "paged": null, "closed": null,
        "priority": fields.get("priority").cloned().unwrap_or(Value::Null),
    });
    if let Some(seats) = affects {
        row["affects"] = Value::Array(seats.into_iter().map(Value::from).collect());
        row["go_live_down"] = Value::from(field(flag(fields, "go_live_down").unwrap_or("")));
        row["affects_by"] = Value::from(field(by));
    }
    for key in ["about", "project"] {
        if let Some(val) = flag(fields, key) { row[key] = Value::from(field(val)); }
    }
    Ok(row.as_object().cloned().unwrap_or_default())
}

/// gen3 `_clock`: (due, recheck_s) from --due / --recheck; neither is a refusal. A stamp's due is whole seconds, as
/// gen3 writes it.
pub(crate) fn clock_of(record: &Record, fields: &Map<String, Value>, now: f64) -> Result<(Value, Value), String> {
    let mut due = Value::Null;
    if let Some(word) = flag(fields, "due") {
        let at = parse_when(word, now).ok_or_else(|| format!("--due wants NNs/NNm/NNh/NNd or an ISO-8601 UTC time, got {}", repr(word)))?;
        if at <= now { return Err(format!("--due {word} is already past — a late item is filed late, not paged on arrival")); }
        due = if parse_duration(word).is_some() { Value::from(at) } else { Value::from(at as i64) };
    }
    let mut recheck = Value::Null;
    if let Some(word) = flag(fields, "recheck") {
        let n = parse_duration(word).ok_or_else(|| format!("--recheck wants NNs/NNm/NNh/NNd, got {}", repr(word)))?;
        if n < record.settings.recheck_min_s {
            return Err(format!("--recheck {word} is under follow.recheck_min_s ({}s)", record.settings.recheck_min_s));
        }
        recheck = Value::from(n);
    }
    if due.is_null() && recheck.is_null() {
        return Err("refused: no due time and no recheck time. Open work with no clock goes stale silently — give it --due WHEN or --recheck DUR".into());
    }
    Ok((due, recheck))
}

/// The event members every append carries (gen3 `_append_native` and `_publish`).
pub(crate) fn stamp(row: &mut Row, ev: &str, by: &str, note: Value, now: f64) {
    row.insert("ev".into(), Value::from(ev));
    row.insert("by".into(), Value::from(by));
    row.insert("note".into(), note);
    row.insert("at".into(), Value::from(now));
    row.insert("ts".into(), Value::from(iso(now)));
}

// ---- fenced writes --------------------------------------------------------------------------------------------

/// What a fenced write answers: a written message, an unchanged one (the said form), or a refusal (exit 2).
pub(crate) enum Done {
    Wrote(String),
    Unchanged(String),
}

/// gen3 taskverbs `command` over `_mutate`: the write goes where `route` says the id is. A live native record wins with no
/// legacy read; otherwise the routed union is read (before any lock: one write never holds two ledgers' locks) and
/// `legacy::pick` decides, so a row the gate counts is written in the legacy ledger it lives in (`legacy`). `update` reads
/// the same way (gen3 taskverbs.mutate routes it too): it once read no union, so a routed row `show` and `comment` reach
/// answered "no task" to it. Every native write passes the custody fence.
/// Err is a record that could not be read: UNKNOWN, never absent.
#[allow(clippy::too_many_arguments)]
fn fenced(t: &Tasks, mut say: Say, verb: &str, args: &[String], caller: &Caller, raw_caller: Option<&Value>, roster: &dyn Roster, cwd: Option<&str>) -> Result<Say, TaskError> {
    let (opts, text): (&[Opt], bool) = match verb {
        "update" => (&crate::update::OPTS, false),
        "standdown" => (&[Opt("--until", "until", true, true)], true),
        "claim" => (&[Opt("--because", "because", true, false), Opt("--force", "force", false, false),
            Opt("--reason", "reason", true, false), Opt("--apply", "apply", false, false)], false),
        "comment" => (&[], true),
        "close" => (&[Opt("--open-children-stay", "open_children_stay", false, false), Opt("--repo", "repo", true, false)], true),
        _ => (&[Opt("--evidence", "evidence", true, true), Opt("--close", "close", false, false),
            Opt("--open-children-stay", "open_children_stay", false, false), Opt("--repo", "repo", true, false)], false),
    };
    // update's choices are the record's settings, as they read at this call (main read them off the record).
    let settings = t.with_record(|r| Ok(r.settings.clone()))?;
    let appends: &[&str] = if verb == "update" { &crate::update::LABEL_APPENDS } else { &[] };
    let mut got = match argv::parse_with_appends(args, opts, text, appends, &|dest, value| {
        (verb == "update").then(|| crate::update::refused_choice(&settings, dest, value)).flatten()
    }) {
        Ok(got) => got,
        Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}"))),
    };
    if verb == "update" {
        if let Err(e) = crate::update::checked(&mut got, &settings) {
            return Ok(say.fail(2, &format!("fab task {verb}: {e}")));
        }
    }
    let id = got.id.clone().unwrap_or_default();
    if !full_task_id(&id) || goal_id(&id) {
        return Ok(say.fail(
            2,
            &format!("fab task {verb}: use a full canonical task id, not a bare number"),
        ));
    }
    let Some(by) = caller.name else {
        return Ok(say.fail(2, &format!("fab task {verb}: author UNKNOWN — no seat key was proved on this call. Nothing was written")));
    };
    if let Some(project) = flag(&got.opts, "project").filter(|_| verb == "update").map(str::to_owned) {
        match crate::update::moved_project(t.root(), &project) {
            Ok(project) => got.opts.insert("project".into(), Value::from(project)),
            Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}"))),
        };
    }
    let st = Settings::load(t.root())?;
    let native = t.with_record(|r| {
        r.refresh()?;
        Ok(r.get(&id).cloned())
    })?;
    // Stand-down writes only the native record. Never look up or mutate a legacy row for this verb.
    let rows = if verb == "standdown" || native.as_ref().is_some_and(|n| !closed(n)) {
        None
    } else {
        match t.union_rows(&st) {
            Ok(rows) => Some(rows),
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}"))),
        }
    };
    let home = legacy::pick(native.as_ref(), rows.as_ref().and_then(|u| u.get(&id)));
    if home == Home::Absent {
        let where_ = if verb == "standdown" { "the native record" } else { "the native record or the routed task union" };
        return Ok(say.fail(2, &format!("fab task {verb}: no task {id} in {where_}")));
    }
    // gen3's claim force leg (fleetd/follow.py + fleetd/override.py): `--force` takes the row past its holder through
    // the override door — the custody actuator fences the old holder and the append publishes under the same CAS.
    // A legacy row has no native witness to settle against, so the door refuses it by name.
    if verb == "claim" && switch(&got.opts, "force") {
        if home != Home::Native {
            return Ok(say.fail(2, &format!("fab task claim: --force moves a native row; {id} lives in a legacy ledger, whose claim has no fence")));
        }
        return claim_forced(t, say, &id, by, &got);
    }
    let fold = (verb == "close").then(|| text::fold_named(&got.text.join(" "))).flatten().map(|target| fold_verdict(t, &st, &target, None));
    // THE COMMIT-CITATION DOOR (gen3 taskverbs.commit_proof): a close or observation that cites a commit proves it before
    // anything is written. The note is the one the write amends (evidence for `observed`, the text for `close`). The row
    // the write will amend is the one this call read; the caller's cwd leads when it belongs to the row's project, and
    // `--repo DIR` names a checkout the tag alone cannot reach. A citation that does not verify refuses here; a verified
    // proof rides on the amended row.
    let note = amend_note(verb, &got);
    let Some(row) = (match home {
        Home::Legacy => rows.as_ref().and_then(|u| u.get(&id)),
        _ => native.as_ref(),
    }) else {
        return Ok(say.fail(2, &format!("fab task {verb}: task {id} moved; read it again")));
    };
    let closing = verb == "close" || (verb == "observed" && switch(&got.opts, "close"));
    let open = if home == Home::Legacy { legacy::open(row) } else { !closed(row) };
    let decision = if !st.strict_close || !closing {
        None
    } else if !open {
        // Even an idempotent retry must not close a row reopened before the writer lock.
        Some(close::Decision { row, proposal: None, way_out: String::new(), lead_word: None })
    } else {
        match close::decide(t, &st, row, caller, by, &note) {
            Ok(d) => Some(d),
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: {why}"))),
        }
    };
    let proof = if (verb == "close" || verb == "observed") && text::commit_cited(&note) {
        use crate::commitproof::{commit_proof, Purpose};
        let git = crate::git::Git { timeout: st.git_timeout };
        let purpose = match &decision {
            None => Purpose::Observation,
            Some(d) if !open || d.proposal.is_some() || d.lead_word.is_some() || row.contains_key("close_proposal") => Purpose::LeadReview,
            Some(_) => Purpose::Close,
        };
        let cites_in = if decision.is_some() { close::own_words(row, &note) } else { note.clone() };
        match commit_proof(t.root(), row, &cites_in, cwd, flag(&got.opts, "repo"), &st, &git, purpose) {
            Ok(Some(proof)) => Some(proof),
            Ok(None) => return Ok(say.fail(2, &format!("fab task {verb}: no verified commit"))),
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: {why}"))),
        }
    } else { None };
    let recheck = (proof.is_some() || decision.is_some()).then_some(raw_caller).flatten();
    let mut auth_refusal: Option<Refusal> = None;
    let done = match (home, rows.as_deref()) {
        (Home::Legacy, Some(rows)) => legacy_write(t, &st, rows, verb, &id, by, &got, fold, proof, recheck, roster, &mut auth_refusal, decision.as_ref()),
        // Lock custody before even taking the in-process record mutex: force and recovery use this order too.
        _ => crate::custody::Store::open(t.root(), &st).task_write(&id, by, verb, || {
            t.with_record(|record| {
                record.refresh()?;
                let done = match verb {
                    "claim" => claim(record, &id, by, &got.opts),
                    "standdown" => {
                        // The existing task edit grant, rechecked after waiting for the custody writer.
                        if let Err(refusal) = raw_caller.ok_or_else(|| Refusal::new("authentication_required"))
                            .and_then(|raw| roster.authorize(raw, "events.append"))
                        {
                            let reason = refusal.reason.to_owned();
                            auth_refusal = Some(refusal);
                            return Err(reason);
                        }
                        crate::update::standdown(record, &id, by, &got, caller.project_id)
                    }
                    "update" => crate::update::update(record, &id, by, &got, caller.project_id, roster),
                    _ => amend(record, verb, &id, by, &got, caller, recheck, roster, &mut auth_refusal, fold, proof, decision.as_ref()),
                }?;
                let wrote = matches!(done, Done::Wrote(_));
                Ok((done, wrote))
            })
        }),
    };
    if let Some(refusal) = auth_refusal {
        return Err(TaskError::Refused(refusal));
    }
    if let Some(d) = decision.as_ref().filter(|d| done.is_ok() && d.proposal.is_some()) {
        say.code = 2;
        say.out(&format!("{id} NOT closed: proposal recorded; the project lead must repeat the close with the same evidence; {}", d.way_out));
        return Ok(say);
    }
    match done {
        Ok(Done::Wrote(message)) => {
            say.out(&message);
            // Native claims already moved custody in the same transaction as the append.
            if home == Home::Legacy && verb == "claim" {
                let _ = t.with_custody(|c| c.actuator().moved(&id, by));
            }
        }
        Ok(Done::Unchanged(line)) => say.out(&line),
        Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}"))),
    }
    Ok(say)
}

/// gen3 `_legacy_claim` and `_legacy_amend`: the row amended in the ledger it lives in, under that ledger's own lock.
#[allow(clippy::too_many_arguments)]
fn legacy_write(
    t: &Tasks, st: &Settings, rows: &crate::union::Rows, verb: &str, id: &str, by: &str, got: &argv::Parsed,
    fold: Option<Result<(), String>>, proof: Option<Value>, recheck_caller: Option<&Value>, roster: &dyn Roster,
    auth_refusal: &mut Option<Refusal>, decision: Option<&close::Decision<'_>>,
) -> Result<Done, String> {
    let paths = crate::union::Paths::of(st)?;
    let (ledger, held) = legacy::home(rows, &paths, id)?;
    let mut write = legacy::Write::new(verb, id, by, got, &st.qa_label, fold, proof)?;
    let wrote = t.legacy_amend(st, &ledger, &held, |prev| {
        check_readmit(recheck_caller, roster, auth_refusal)?;
        if let Some(d) = decision {
            d.check(prev, !rows.aliases.is_empty())?;
            if let Some(proposal) = &d.proposal {
                if prev.get("close_proposal") == Some(proposal) { return Ok(None); }
                let mut next = legacy::derived(prev, now());
                next.insert("close_proposal".into(), proposal.clone());
                return Ok(Some(next));
            }
        }
        let mut next = write.change(prev, &ledger)?;
        if let Some(row) = next.as_mut().filter(|r| !legacy::open(r)) {
            close::settle(row, decision);
        }
        Ok(next)
    })?;
    let message = write.answer(wrote);
    Ok(if wrote { Done::Wrote(message) } else { Done::Unchanged(said(&format!("fab task {verb}"), &message)) })
}

/// gen3 Follow.claim: the one door a seat takes a row through, as one exclusive `claimed:<seat>` ref.
fn claim(
    record: &mut Record,
    id: &str,
    by: &str,
    opts: &Map<String, Value>,
) -> Result<Done, String> {
    if opts.contains_key("reason") && !switch(opts, "force") {
        return Err("--reason goes with --force".into());
    }
    // `fenced` routes every `--force` claim to `claim_forced` (the override door) before this runs; reaching here
    // with the switch set means the route broke, and a plain claim must never answer a forced ask.
    if switch(opts, "force") {
        return Err("internal: a forced claim reached the plain claim door; the override door routes it earlier".into());
    }
    let because = field(flag(opts, "because").unwrap_or(""));
    record.locked(|r| {
        let rec = r.get(id).cloned().ok_or_else(|| format!("no follow-through record {id}"))?;
        if closed(&rec) {
            return Err(format!("{id} is {}; nothing to claim", s(&rec, "state")));
        }
        let refs: Vec<Value> = rec.get("refs").and_then(Value::as_array).cloned().unwrap_or_default();
        if let Some(held) = refs.iter().filter_map(Value::as_str).find(|r| r.starts_with(CLAIM_REF)) {
            let holder = &held[CLAIM_REF.len()..];
            if holder.to_lowercase() == by.to_lowercase() {
                return Ok(Done::Unchanged(said("fab task claim", &format!("claimed by you ({held})"))));
            }
            return Err(format!("{id} is claimed by {holder} ({held}); a second taker is refused (--force --reason TEXT takes it)"));
        }
        if s(&rec, "owner").to_lowercase() == by.to_lowercase() {
            return Err(format!("{id} is already yours (owner {by}), so it is not unclaimed work to take"));
        }
        if refs.len() >= REFS_MAX {
            return Err(format!("{id} carries {} refs, the most a record holds", refs.len()));
        }
        let mut row = rec.clone();
        let mut refs = refs;
        refs.push(Value::from(format!("{CLAIM_REF}{}", field(by))));
        row.insert("refs".into(), Value::Array(refs));
        row.insert("rev".into(), Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1));
        let note = if because.is_empty() { format!("claimed by {by}") } else { because.clone() };
        stamp(&mut row, "claim", by, Value::from(note), now());
        r.publish(row, Expect::Row(&rec))?;
        Ok(Done::Wrote(format!("{id} is yours (claimed:{})", field(by))))
    })
}

/// Called under the custody lock. The record lock refreshes the witness after waiting for any writer.
fn force_witness(t: &Tasks, id: &str) -> Result<Value, String> {
    t.with_record(|record| record.locked(|r| Ok(r.get(id).cloned().map(Value::Object).unwrap_or(Value::Null))))
}

/// gen3 Follow.claim: prepare durably, then admit, publish and settle in one custody transaction. Recovery
/// samples the native witness in the same lock order. Notices are delivered after the transaction.
fn claim_forced(t: &Tasks, mut say: Say, id: &str, by: &str, got: &argv::Parsed) -> Result<Say, TaskError> {
    let st = Settings::load(t.root())?;
    // gen3 `_force_of` ran at dispatch, before the verb read anything: the ask's own refusals lead.
    let force = match crate::override_door::ask(by, flag(&got.opts, "reason"), "cli") {
        Ok(f) => f,
        Err(why) => return Ok(say.fail(2, &format!("fab task claim: {why}"))),
    };
    // Read failure is distinct from no pending receipt. Recovery can restore a lease, so read that afterwards.
    let prepared = match t.with_custody(|c| c.actuator().prepared_force(id)) {
        Ok(Ok(pending)) => pending,
        Ok(Err(why)) => return Ok(say.fail(2, &format!("fab task claim: UNKNOWN: {why}"))),
        Err(e) if e.contains("not bound") => {
            return Ok(say.fail(2, "fab task claim: UNKNOWN: no custody owner is bound to fence the old holder, so nothing was forced (two writers on one row is the failure a forced move must not make)"));
        }
        Err(e) => return Err(e.into()),
    };
    let (rec, source) = t.with_record(|r| {
        r.refresh()?;
        Ok((r.get(id).cloned(), r.path().to_path_buf()))
    })?;
    let Some(rec) = rec else {
        return Ok(say.fail(2, &format!("fab task claim: no follow-through record {id}")));
    };
    if closed(&rec) {
        return Ok(say.fail(2, &format!("fab task claim: {id} is {}; nothing to claim", s(&rec, "state"))));
    }
    let refs: Vec<Value> = rec.get("refs").and_then(Value::as_array).cloned().unwrap_or_default();
    let holder = refs.iter().filter_map(Value::as_str).find_map(|r| r.strip_prefix(CLAIM_REF));
    let already_held = holder.is_some_and(|h| h.to_lowercase() == by.to_lowercase());
    if already_held && prepared.is_none() {
        say.out(&said("fab task claim", &format!("claimed by you ({CLAIM_REF}{})", holder.unwrap_or_default())));
        return Ok(say);
    }
    // gen3 `force_check`: the row's project off the task fold, the lead off the authored registry, the owner names
    // off settings — and no capabilities, exactly as gen3's task-verb door binds `override.check`'s default `()`.
    let project = tagged_project(&rec);
    let lead = project.and_then(|p| t.project_lead(p).ok());
    if let Err(why) = crate::override_door::authorize(
        &force,
        project,
        &st.override_force_by,
        lead.as_deref(),
        &crate::owner::owner_names(&st),
        false,
    ) {
        return Ok(say.fail(2, &format!("fab task claim: {why}")));
    }
    if let Some(rid) = prepared {
        let recovered = t.with_custody(|c| c.actuator().recover_force(&rid, || force_witness(t, id)))?;
        if !matches!(recovered["state"].as_str(), Some("committed" | "undone")) {
            return Ok(say.fail(
                2,
                &format!(
                    "fab task claim: UNKNOWN: earlier force intent unresolved: {}",
                    recovered["why"].as_str().unwrap_or("")
                ),
            ));
        }
    }
    if already_held {
        say.out(&said("fab task claim", &format!("claimed by you ({CLAIM_REF}{})", holder.unwrap_or_default())));
        return Ok(say);
    }
    let lease = match t.with_custody(|c| c.actuator().lease_of(id))? {
        Ok(holder) => holder,
        Err(why) => return Ok(say.fail(2, &format!("fab task claim: UNKNOWN: {why}"))),
    };
    let old = holder.or_else(|| lease.as_deref().filter(|l| l.to_lowercase() != by.to_lowercase()));
    let Some(old) = old else {
        return Ok(say.fail(2, &format!("fab task claim: {id} has no other claimant to force it from; claim it without --force")));
    };
    // The planned append, exactly as gen3's `_forced` builds it: the mutated row stamped once, its at/ts carried
    // into the publish so the native witness compares equal.
    let because = field(flag(&got.opts, "because").unwrap_or(""));
    let to = field(by);
    let mut planned_refs: Vec<Value> = refs
        .iter()
        .filter(|r| !r.as_str().is_some_and(|r| r.starts_with(CLAIM_REF)))
        .cloned()
        .collect();
    planned_refs.push(Value::from(format!("{CLAIM_REF}{to}")));
    let mut planned = rec.clone();
    planned.insert("refs".into(), Value::Array(planned_refs));
    planned.insert(
        "rev".into(),
        Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1),
    );
    let note = format!(
        "{}; forced by {}: {}",
        if because.is_empty() { format!("claimed by {by}") } else { because },
        force.by,
        force.reason
    );
    stamp(&mut planned, "claim", by, Value::from(note), now());
    // gen3's undo hint names the handoff door that would put the row back, whatever kind asked.
    let undo = format!("fab task handoff {id} {old} --because 'undo forced move'");
    let native = crate::actuator::NativeIntent {
        source: source.to_string_lossy().into_owned(),
        before: Value::Object(rec.clone()),
        after: Value::Object(planned),
    };
    let forced = t.with_custody(|c| {
        // Keep the ledger locked until force returns: a record-only writer either precedes our fresh read
        // or observes the durable receipt in Record::publish. Nothing reacquires the fold while we hold it.
        let mut held = None;
        c.actuator().force(
            id,
            &to,
            &force,
            Some(old),
            lead.as_deref(),
            "claim",
            Some(undo),
            Some(native),
            || t.with_record(|r| {
                held = Some(r.writer_guard()?);
                r.refresh()?;
                Ok(r.get(id).cloned().map(Value::Object).unwrap_or(Value::Null))
            }),
            lease.as_deref(),
            switch(&got.opts, "apply"),
            None,
            Some(by),
        )
    })?;
    match forced["state"].as_str() {
        Some("proposed") => {
            // gen3's Proposed: nothing was claimed, exit 0, the one --apply that commits it is named.
            say.out(&format!(
                "forced move of {id}: proposed, nothing was written; apply it with: {}",
                forced["apply"].as_str().unwrap_or("")
            ));
            return Ok(say);
        }
        Some("acted") => {}
        _ => {
            return Ok(say.fail(
                2,
                &format!(
                    "fab task claim: the forced move was not recorded ({}: {}); nothing was written",
                    forced["state"].as_str().unwrap_or("?"),
                    forced["why"].as_str().unwrap_or("")
                ),
            ));
        }
    }
    let rid = forced["receipt_id"].as_str().unwrap_or("").to_owned();
    let undo_hint = forced["override"]["undo"].as_str().unwrap_or("").to_owned();
    let settled = t.with_custody(|c| {
        c.actuator().publish_and_settle_force(&rid, id, by, |planned| {
            t.with_record(|record| record.locked(|r| r.publish(planned, Expect::Row(&rec)).map(Value::Object)))
        })
    })?;
    if settled["state"] == "committed" {
        let _ = t.with_custody(|c| c.actuator().deliver(&rid));
    } else {
        // A failed append can have landed. Recovery reads under custody and delivers only on proof of commit.
        let recovered = t.with_custody(|c| c.actuator().recover_force(&rid, || force_witness(t, id)))?;
        if recovered["state"] != "committed" {
            let mut err = settled["why"].as_str().unwrap_or("forced move not committed").to_owned();
            if recovered["state"] != "undone" {
                err = format!("{err}; force recovery UNKNOWN: {}", recovered["why"].as_str().unwrap_or(""));
            }
            return Ok(say.fail(2, &format!("fab task claim: {err}")));
        }
    }
    say.out(&format!("{id} is yours (claimed:{to}), forced from {old}; {old} is fenced off it and told. Undo: {undo_hint}"));
    Ok(say)
}

/// gen3 taskverbs `_mutate` for comment, close and observed: one amended whole row, published under the lock.
#[allow(clippy::too_many_arguments)]
fn amend(
    record: &mut Record, verb: &str, id: &str, by: &str, got: &argv::Parsed, caller: &Caller,
    recheck_caller: Option<&Value>, roster: &dyn Roster, auth_refusal: &mut Option<Refusal>,
    fold: Option<Result<(), String>>, proof: Option<Value>, decision: Option<&close::Decision<'_>>,
) -> Result<Done, String> {
    let note = amend_note(verb, got);
    let closing = verb == "close" || switch(&got.opts, "close");
    let stay_asked = switch(&got.opts, "open_children_stay");
    record.locked(|r| {
        check_readmit(recheck_caller, roster, auth_refusal)?;
        let current = r.get(id).cloned().ok_or_else(|| format!("no task {id} in the native record or the routed task union"))?;
        if s(&current, "kind") != "task" {
            return Err(format!("{id} moved while it was read; run it again"));
        }
        if let Some(scope) = current.get("scope").filter(|v| !v.is_null()) {
            if scope.as_str() != caller.project_id {
                return Err("task belongs to a different native identity scope".into());
            }
        }
        if note.trim().is_empty() {
            return Err(format!("a {verb} needs nonempty {}", if verb == "observed" { "evidence" } else { "text" }));
        }
        if let Some(d) = decision { d.check(&current, false)?; }
        let now = now();
        let mut row = current.clone();
        let message;
        if let Some(proposal) = decision.and_then(|d| d.proposal.as_ref()) {
            if row.get("criteria_goal").is_some_and(truthy) {
                return Err("criteria goals do not take task close proposals".into());
            }
            if row.get("close_proposal") == Some(proposal) {
                return Ok(Done::Unchanged(format!("unchanged proposal on {id}")));
            }
            row.insert("close_proposal".into(), proposal.clone());
            message = format!("proposed close on {id}");
        } else if verb == "comment" {
            let mut comments: Vec<Value> = row.get("comments").and_then(Value::as_array).cloned().unwrap_or_default();
            if let Some(at) = comments.iter().rposition(|c| c.get("by").and_then(Value::as_str) == Some(by) && c.get("text").and_then(Value::as_str) == Some(note.as_str())) {
                return Ok(Done::Unchanged(said("fab task comment", &format!("unchanged {id} (comment {} carries this text)", at + 1))));
            }
            comments.push(json!({"by": by, "text": note, "at": now}));
            row.insert("comments".into(), Value::Array(comments));
            message = format!("commented on {id}");
        } else {
            let observed = obj(&row, "observed");
            if closed(&row) {
                let same_observation = observed.is_some_and(|o| s(o, "by") == by && s(o, "evidence") == note);
                if s(&row, "state") == "done" && (verb == "close" || same_observation) {
                    return Ok(Done::Unchanged(said(&format!("fab task {verb}"), &format!("unchanged {id}"))));
                }
                return Err(format!("task is already {}; nothing was recorded", s(&row, "state")));
            }
            let land = obj(&row, "landed").cloned().unwrap_or_default();
            if verb == "observed" && !closing {
                if let Some(o) = observed {
                    if s(o, "by") == by && s(o, "evidence") == note && o.get("sha") == land.get("sha").or(Some(&Value::Null)) {
                        return Ok(Done::Unchanged(said("fab task observed", &format!("unchanged {id}"))));
                    }
                }
            }
            if verb == "close" && bare_verdict(&note, &row) {
                return Err(format!("{} says only that the work is finished, and a close must say what was observed: name the path, the command, the count, the row or job id, or the quoted output that settles it (task/1117)", repr(&note)));
            }
            if row.get("criteria_goal").is_some_and(truthy) {
                return Err("criteria goals close only through fab goal report or owner-authorized supersede".into());
            }
            let qa = r.settings.qa_label.clone();
            let asked = obj(&row, "qa_close").cloned().unwrap_or_default();
            let stay = if closing { stay_asked } else { asked.get("open_children_stay") == Some(&Value::Bool(true)) };
            let children = if closing { open_children(r, id) } else { Vec::new() };
            if !children.is_empty() && !stay {
                return Err(format!("open sub-tasks: {}; close them first or explicitly use --open-children-stay", children.join(", ")));
            }
            let held = if verb == "close" && !qa.is_empty() { hold_why(&row, &note, fold.as_ref(), proof.is_some()) } else { None };
            let mut labels: Vec<Value> = row.get("labels").and_then(Value::as_array).cloned().unwrap_or_default();
            let has_qa = labels.iter().any(|l| l.as_str() == Some(qa.as_str()));
            if let Some(why) = held {
                if has_qa && s(&asked, "reason") == note && (asked.get("open_children_stay") == Some(&Value::Bool(true))) == stay {
                    return Ok(Done::Unchanged(said("fab task close", &format!("unchanged {id}; {qa}, NOT closed"))));
                }
                if !has_qa {
                    labels.push(Value::from(qa.as_str()));
                }
                row.insert("labels".into(), Value::Array(labels));
                row.insert("qa_close".into(), json!({"reason": note, "why": why, "ts": now, "by": by, "open_children_stay": stay}));
                message = format!("{id} is {qa}, NOT closed: {why}; record a check with fab task observed {id} --evidence TEXT --close");
            } else {
                if verb == "observed" {
                    let mut observed = json!({"evidence": note, "by": by, "ts": now, "owner": land.get("owner"),
                        "land": land.get("land"), "sha": land.get("sha")});
                    // THE PROOF RIDES ON THE ROW (task/12860), the same record the legacy path writes.
                    if let Some(proof) = &proof {
                        observed["commit"] = proof.clone();
                    }
                    row.insert("observed".into(), observed);
                    if row.contains_key("labels") {
                        labels.retain(|l| qa.is_empty() || l.as_str() != Some(qa.as_str()));
                        row.insert("labels".into(), Value::Array(labels));
                    }
                    row.remove("qa_close");
                }
                if closing {
                    close::settle(&mut row, decision);
                    row.insert("state".into(), Value::from("done"));
                    row.insert("closed".into(), json!({"why": note, "by": by, "at": now}));
                    if verb == "close" {
                        if let Some(proof) = &proof {
                            row.insert("closed_commit".into(), proof.clone());
                        }
                    }
                    if verb == "close" && !text::specific(&note) && !row_evidence(&row) {
                        row.insert("closed_unverified".into(), json!({"why": "closed on a described outcome with no checkable token", "by": by, "ts": now}));
                    } else {
                        row.remove("closed_unverified");
                    }
                    if !children.is_empty() {
                        row.insert("open_children_at_close".into(), json!(children));
                    }
                }
                message = format!("{}{id}", match (closing, verb) {
                    (true, "observed") => "observed and closed ",
                    (true, _) => "closed ",
                    _ => "observed ",
                });
            }
        }
        let event = if decision.is_some_and(|d| d.proposal.is_some()) { "close_proposal" } else { verb };
        stamp(&mut row, event, by, Value::from(note.as_str()), now);
        row.insert("rev".into(), Value::from(current.get("rev").and_then(Value::as_u64).unwrap_or(0) + 1));
        row.insert("touched".into(), Value::from(now));
        r.publish(row, Expect::Row(&current))?;
        Ok(Done::Wrote(message))
    })
}

/// gen3 follow._qa_remedy (d786b1ff): how a held close is cleared. A legacy goal (goal/N) is cleared by an independent
/// seat's `fab goal observed`; any other row by `fab task observed` with the landed sha or receipt.
pub(crate) fn qa_remedy(id: &str) -> (String, &'static str) {
    let goal = id
        .strip_prefix("goal/")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let command = format!("fab {} observed {id} --evidence EVIDENCE --close", if goal { "goal" } else { "task" });
    let who = if goal {
        "have an independent seat record what worked and cite the result or receipt"
    } else {
        "record a check with the landed sha or receipt"
    };
    (command, who)
}

/// gen3 bare_verdict: refused unless a comment on the row already carries the checkable token the verdict points at.
pub(crate) fn bare_verdict(note: &str, row: &Row) -> bool {
    text::bare_verdict(note)
        && !row
            .get("comments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|c| text::specific(c.get("text").and_then(Value::as_str).unwrap_or("")))
}

/// gen3 row_evidence: an observation, a land or a QA close is the row's own seen-working record.
pub(crate) fn row_evidence(row: &Row) -> bool {
    ["observed", "landed", "qa_close"]
        .iter()
        .any(|k| row.get(*k).is_some_and(Value::is_object))
}

/// gen3 open_children: the open rows below this one by `parent` or `continues`, transitively, sorted.
pub(crate) fn open_children(record: &Record, id: &str) -> Vec<String> {
    let mut below: std::collections::HashMap<&str, Vec<&Row>> = std::collections::HashMap::new();
    for row in record.records() {
        for link in ["parent", "continues"] {
            if let Some(up) = row
                .get(link)
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            {
                below.entry(up).or_default().push(row);
            }
        }
    }
    let (mut seen, mut pending, mut opened) =
        (vec![id.to_owned()], vec![id.to_owned()], Vec::new());
    while let Some(next) = pending.pop() {
        for child in below.get(next.as_str()).into_iter().flatten() {
            let cid = s(child, "id").to_owned();
            if seen.contains(&cid) {
                continue;
            }
            seen.push(cid.clone());
            pending.push(cid.clone());
            if !closed(child) {
                opened.push(cid);
            }
        }
    }
    opened.sort();
    opened
}

/// gen3 hold_why: why a close still owes a seen-working record. It fires only for a row that claimed a land: an
/// observation of the land the row carries now (gen3 observed.binds) waives it, and a close naming a fold is waived only on
/// `fold`, the verdict on the row it names resolved before any lock (`fold_verdict`); a fold with no verdict holds.
/// A COMMIT-PROVED CLOSE OWES NO SECOND STEP (owner 12-12 05:35Z, ledger proposal point 5): `proved` is a close whose cited
/// commit crate::commitproof found on the trunk, the seen-working record the hold would ask an `observed --close` for, so it
/// closes in one step (12-12: 22 commit-cited closes each parked as awaiting-qa and needed a second verb).
pub(crate) fn hold_why(row: &Row, reason: &str, fold: Option<&Result<(), String>>, proved: bool) -> Option<String> {
    if proved {
        return None;
    }
    let land_sha = obj(row, "landed").and_then(|l| l.get("sha")).unwrap_or(&Value::Null);
    if obj(row, "observed").is_some_and(|o| !o.is_empty() && o.get("sha").unwrap_or(&Value::Null) == land_sha) {
        return None;
    }
    if text::fold_named(reason).is_some() {
        return match fold {
            None => Some("the close names a fold, but no task record was read to prove the row it names exists".into()),
            Some(Err(why)) => Some(why.clone()),
            Some(Ok(())) => None,
        };
    }
    if let Some(qa) = obj(row, "qa_close") {
        return Some(qa.get("why").filter(|w| truthy(w)).map_or("a prior close still owes its check".into(), plain));
    }
    if obj(row, "landed").is_some() {
        return Some("its land is stamped on the row".into());
    }
    if text::land_cited(reason) {
        return Some("the close reason cites a land".into());
    }
    if row.get("comments").and_then(Value::as_array).into_iter().flatten()
        .any(|c| text::land_cited(c.get("text").and_then(Value::as_str).unwrap_or("")))
    {
        return Some("a comment cites a land".into());
    }
    None
}

/// gen3 fold_verdict: the row a fold close names, proven to exist in one of the two records a task verb reads (`route`),
/// read before any lock. An unreadable record is UNKNOWN, never absent.
fn fold_verdict(t: &Tasks, st: &Settings, target: &str, distinct_from: Option<&str>) -> Result<(), String> {
    let unknown = |why: String| format!("the fold names {target}, whose record is UNKNOWN: {why}");
    let native = t.with_record(|r| {
        r.refresh()?;
        Ok(r.get(target).cloned())
    }).map_err(unknown)?;
    let legacy = if native.as_ref().is_some_and(|n| !closed(n)) {
        None
    } else {
        let rows = t.union_rows(st).map_err(|why| unknown(format!("the canonical task fold is UNKNOWN: {why}")))?;
        rows.get(target).cloned()
    };
    match legacy::pick(native.as_ref(), legacy.as_ref()) {
        Home::Absent => Err(format!("the fold names {target}, which is in neither the native record nor the routed task union; a fold must name a row that exists")),
        Home::Legacy if legacy.as_ref().is_some_and(|r| distinct_from == Some(s(r, "id"))) => {
            Err(format!("{target} resolves to this same task; duplicate-of needs another task"))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
fn empty_union() -> Result<std::sync::Arc<crate::union::Rows>, String> {
    Ok(std::sync::Arc::new(crate::union::Rows::default()))
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn list_out_of_range_deadline_epoch_does_not_panic() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-iso-oob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = json!({
            "id": "task/1",
            "kind": "task",
            "state": "open",
            "ev": "add",
            "at": 1_796_000_000.0,
            "by": "seat-a",
            "title": "t",
            "due": 1e15,
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let rec = Record::open(&dir, st).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: None, session_id: None };
        let say = list(&rec, Say::default(), "list", &Map::new(), &[], &caller, Some(&empty_union()));
        assert_eq!(say.code, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod recheck_not_due_tests {
    use super::*;

    /// RECHECK, NOT DUE (owner 12-12 05:35Z, ledger proposal point 4): an open task row with no comment, no commit naming it
    /// and no reopen for tasks.stale_days reads abandoned(stale) in list (text and --json); a comment, an observation or a
    /// reopen keeps it open; a row gen3's due pager marked late reads open; a goal is untouched; nothing is written. And the
    /// read path shows such a row NO due date (list column "-", show "none" and a stopped clock) while a fresh row keeps its
    /// own (ledger follow-on item 1).
    #[test]
    fn a_row_nobody_spoke_for_in_stale_days_reads_abandoned_stale_and_a_word_restores_it() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-recheck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = now();
        let day = 86_400.0;
        let row = |id: &str, state: &str, created: f64, extra: Value| {
            let mut r = json!({"id": id, "kind": "task", "state": state, "ev": "add", "at": created, "by": "seat-a",
                "owner": "seat-a", "title": id, "next": "act", "created": created, "touched": created, "due": now - 10.0 * day});
            for (k, v) in extra.as_object().unwrap() { r[k] = v.clone(); }
            r
        };
        let rows = [
            row("task/1", "open", now - 20.0 * day, json!({})),
            row("task/2", "active", now - 20.0 * day, json!({"comments": [{"by": "seat-b", "text": "still on it", "at": now - day}]})),
            row("task/3", "late", now - 2.0 * day, json!({"ev": "late", "by": "goal-steps"})),
            row("task/4", "open", now - 20.0 * day, json!({"observed": {"evidence": "trunk: commit ...", "ts": now - 2.0 * day}})),
            row("task/5", "open", now - 30.0 * day, json!({"at": now - 3600.0})),
            // A reopen (`fleet step` on a closed id mints the row again: goals.rs create stamps a fresh `created`), then a
            // handoff: the last event is the handoff, and the reopen still speaks for the row.
            row("task/6", "open", now - 2.0 * day, json!({"ev": "handoff", "at": now - 3600.0, "by": "seat-b"})),
            json!({"id": "goal/1", "kind": "goal", "state": "late", "ev": "late", "at": now - 20.0 * day, "by": "goal-steps",
                "owner": "seat-a", "title": "g", "created": now - 20.0 * day, "due": now - 10.0 * day}),
        ];
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join("follow.jsonl"), &text).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let rec = Record::open(&dir, st).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: None, session_id: None };
        let mut fields = Map::new();
        fields.insert("json".into(), Value::Bool(true));
        let said = list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union()));
        let got: Vec<Value> = serde_json::from_str(&said.lines().join("\n")).unwrap();
        let state = |id: &str| got.iter().find(|r| r["id"] == id).map(|r| r["state"].as_str().unwrap_or("").to_owned()).unwrap_or_default();
        assert_eq!(state("task/1"), "abandoned(stale)", "{got:?}");
        assert_eq!(got.iter().find(|r| r["id"] == "task/1").unwrap()["recorded_state"], "open", "the record's own state rides beside");
        assert_eq!(state("task/2"), "active", "a comment inside stale_days keeps it");
        assert_eq!(state("task/3"), "open", "a past due date no longer makes a row late");
        assert_eq!(state("task/4"), "open", "a commit naming it (its observation) keeps it");
        assert_eq!(state("task/5"), "open", "a reopen (a fresh add) restores it");
        assert_eq!(state("task/6"), "open", "a handoff after a reopen leaves the reopen speaking for it");
        assert_eq!(state("goal/1"), "late", "a goal keeps its own clock");
        let plain = list(&rec, Say::default(), "list", &Map::new(), &[], &caller, Some(&empty_union()));
        assert!(plain.lines().iter().any(|l| l.contains("task/1") && l.contains("abandoned(stale)")), "{:?}", plain.lines());
        // Ledger follow-on item 1 (owner 12-12): the read path shows a row it holds as abandoned(stale) NO due date; a
        // fresh row keeps its own. On main the stale row's list due column reads "due <date>" and its show clock runs (red).
        let line1 = plain.lines().iter().find(|l| l.contains("task/1")).cloned().unwrap_or_default();
        assert!(!line1.contains("due"), "a stale row owes no due date in the list, got {line1:?}");
        let line2 = plain.lines().iter().find(|l| l.contains("task/2")).cloned().unwrap_or_default();
        assert!(line2.contains("due"), "a fresh row still shows its due, got {line2:?}");
        let shown1 = show_lines(&rec, rec.get("task/1").unwrap());
        let due1 = shown1.iter().find(|l| l.contains("due")).cloned().unwrap_or_default();
        assert!(due1.contains("none"), "a stale row shows no due date in show, got {due1:?}");
        let clock1 = shown1.iter().find(|l| l.contains("clock")).cloned().unwrap_or_default();
        assert!(clock1.contains("stopped"), "a stale row's clock reads stopped, got {clock1:?}");
        let shown2 = show_lines(&rec, rec.get("task/2").unwrap());
        let due2 = shown2.iter().find(|l| l.contains("due")).cloned().unwrap_or_default();
        assert!(!due2.contains("none"), "a fresh row shows its due date in show, got {due2:?}");
        assert_eq!(std::fs::read_to_string(dir.join("follow.jsonl")).unwrap(), text, "a read writes nothing");
        // tasks.stale_days 0 turns the clock off, as gen3 had none: the gen3-parity fixtures pin it so (12-14, the wall
        // clock passed their stamps plus 14 days and their open rows read stale). On main 0 is refused (min 1): red.
        let mut off = Map::new();
        off.insert("tasks.stale_days".into(), json!(0));
        let rec = Record::open(&dir, Settings::from_values(&off).unwrap()).unwrap();
        let said = list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union()));
        let got: Vec<Value> = serde_json::from_str(&said.lines().join("\n")).unwrap();
        let state = |id: &str| got.iter().find(|r| r["id"] == id).map(|r| r["state"].as_str().unwrap_or("").to_owned()).unwrap_or_default();
        assert_eq!(state("task/1"), "open", "with the clock off an unspoken row keeps its own state: {got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
