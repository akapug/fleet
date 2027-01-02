//! Not built yet, each refused by name rather than ignored: reading the routed union (crate::union) from
//! `list --evidence` and `--force` (the override door). `--affects` admits through `fleetd_seats::restlive::admit`
//! over `HomeAuthority`, and a close or observation that cites a commit is proven by crate::commitproof before the write.

pub(crate) mod close;
pub(crate) mod file;
pub(crate) mod fenced;
pub(crate) mod hold;
pub(crate) mod read;
pub(crate) mod selfclose;
pub(crate) mod write;

pub use read::tagged_project;
pub(crate) use file::*;
pub(crate) use fenced::*;
pub(crate) use hold::*;
pub(crate) use read::*;
pub(crate) use write::*;

use crate::argv::{self, task_usage, Opt, TASK_FLAGS};
use crate::custodyserve::Today;
use crate::clock::{ago, iso, named_in_zone, now, parse_duration, parse_when_zone};
use crate::legacy::{self, Home};
use crate::record::{closed, f, s, Expect, Record, Row};
use crate::resident::{after, blockend};
use crate::settings::Settings;
use fleetd_infra::intent::PRIORITIES;
use crate::text::{self, field, repr};
use crate::Caller;
use crate::Tasks;
use fleetd_chat::meld::block::shlex_quote;
use fleetd_infra::duty::{Refusal, Roster};
use std::path::Path;
use serde_json::{json, Map, Value};
pub(crate) use fleetd_infra::json::truthy;

/// Which door a write comes through (the sig-v2 epistemic-rank port): the seat-facing CLI (`fab task`, any
/// wire caller) or an in-process machine duty that verified by execution (`Tasks::machine_observed`). The door
/// alone decides the rank a write mints — `measured` for the machine's own verification, `told` for a seat's
/// word (`ruled` only for the owner/lead close of another seat's row, close::close_rank). No field of any
/// request carries a rank: it is decided here and restamped on every write, so a client can never supply one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Door {
    Cli,
    Machine,
}

/// The rank word a record renders with: `measured` and `ruled` render as themselves; a told or rankless
/// record is a seat's word and renders `said`, never "observed".
pub(crate) fn rank_word(rec: &Row) -> &'static str {
    match s(rec, "rank") {
        "measured" => "measured",
        "ruled" => "ruled",
        _ => "said",
    }
}

pub(crate) const CLAIM_REF: &str = "claimed:";
pub(crate) const REFS_MAX: usize = 12;
pub(crate) const SHOW_SHORT_LINE: usize = 400;
pub(crate) const SHOW_SHORT_COMMENT: usize = 900;
/// The word that prints the whole row, named in the short answer's last line.
pub(crate) const SHOW_WHOLE_WORD: &str = "--whole";
const CRITERIA_MAX: usize = 7;
const NEXT_CELL_CHARS: usize = 36;
const LIST_TITLE_CHARS: usize = 70;
const UNCHANGED_TAIL: &str = "nothing was written and nobody was told";
pub(crate) const FIRST_RECORD: &str = "A task enters the record with `fab task add TITLE --act TEXT --due WHEN` (which mints the next task/N) or `fleet step task/N --act TEXT --due WHEN` on an id you hold; a goal with `fab goal add`";

/// What a verb says: its stdout and stderr lines, in order within each, and its exit code.
#[derive(Default)]
pub struct Say {
    out: Vec<String>,
    err: Vec<String>,
    pub code: i32,
    gate: close::Gate,
    /// The owner and id of the row `add` just made: what is said of that seat is read after the record's lock.
    /// Boxed: nearly every call answers with an empty one, and a `Say` of 128 bytes is refused as an `Err` by clippy.
    pub(crate) gave: Option<Box<(String, String)>>,
    marks: std::collections::BTreeMap<String, String>,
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

pub(crate) fn said(subject: &str, state: &str) -> String {
    format!("{subject}: already {state}: {UNCHANGED_TAIL}")
}

pub(crate) enum TaskError {
    Refused(Refusal),
    Unavailable(String),
}

impl From<String> for TaskError {
    fn from(why: String) -> Self {
        TaskError::Unavailable(why)
    }
}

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

/// [`argv::close_call`] with the commit this row records, if it records one.
fn close_call(t: &Tasks, args: &[String]) -> String {
    let row = args.first().and_then(|id| t.with_record(|r| {
        r.refresh()?;
        r.full(id)
    }).ok().flatten());
    let mut own = row.as_ref().and_then(crate::finished::trunk_commit).map(|(_, sha)| sha);
    let unfit = own.and_then(|sha| selfclose::unfit(t.root(), row.as_ref()?, None, &[sha]));
    if unfit.is_some() {
        own = None;
    }
    let call = argv::close_call(args, own);
    match unfit {
        Some(why) => format!("{call} ({}: {why})", selfclose::NO_COMMIT),
        None => call,
    }
}

fn amend_note(verb: &str, got: &argv::Parsed) -> String {
    if verb == "observed" {
        flag(&got.opts, "evidence").unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        let mut parts = vec![got.text.join(" ")];
        if verb == "close" {
            if let Some(because) = flag(&got.opts, "because") {
                parts.push(because.to_owned());
            }
        }
        parts.into_iter().filter(|p| !p.trim().is_empty()).collect::<Vec<_>>().join(" ")
    }
}

fn resolve_single_id(record: &Record, verb: &str, words: &[String], bare_tail: &str, asker: &Asker) -> Result<String, String> {
    if words.len() != 1 {
        return Err(format!("fab task {verb}: name one ID\n{}", task_usage()));
    }
    match task_id(&words[0], record, asker, true) {
        Err(why) => Err(format!("fab task {verb}: {why}{bare_tail}")),
        Ok(None) => Err(not_an_id(verb, &words[0])),
        Ok(Some(rid)) => Ok(rid),
    }
}

/// One task op.
#[cfg(test)]
pub(crate) fn task(
    t: &Tasks,
    verb: &str,
    args: &[String],
    caller: &Caller,
    roster: &dyn Roster,
    cwd: Option<&str>,
) -> Result<Say, String> {
    match task_call(t, verb, args, caller, None, roster, cwd, None) {
        Ok(say) => Ok(say),
        Err(TaskError::Unavailable(why)) => Err(why),
        Err(TaskError::Refused(r)) => Err(format!(
            "{}: {}",
            r.reason,
            r.detail.unwrap_or_default()
        )),
    }
}

/// The machine write door (`Tasks::machine_observed`): the `observed` write path entered by an in-process duty
/// that itself verified what it writes (the land meter's trunk-cite and band readings), so the record is stamped
/// `measured`. Not an op: no wire caller reaches it, and the rank is never a field of any request.
#[allow(clippy::too_many_arguments)]
pub(crate) fn machine_observed(
    t: &Tasks, id: &str, evidence: &str, close: bool, repo: Option<&str>,
    caller: &Caller, raw_caller: Option<&Value>, roster: &dyn Roster, cwd: Option<&str>,
) -> Result<Say, TaskError> {
    let mut args = vec![id.to_owned(), "--evidence".to_owned(), evidence.to_owned()];
    if close {
        args.push("--close".to_owned());
    }
    if let Some(repo) = repo {
        args.extend(["--repo".to_owned(), repo.to_owned()]);
    }
    let say = fenced(t, Say::default(), "observed", &args, caller, raw_caller, roster, cwd, Door::Machine, None)?;
    if say.code == 2 {
        say.gate.record(t, "observed", &args, caller.name);
    }
    Ok(say)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn task_call(
    t: &Tasks,
    verb: &str,
    args: &[String],
    caller: &Caller,
    raw_caller: Option<&Value>,
    roster: &dyn Roster,
    cwd: Option<&str>,
    helper: Option<&str>,
) -> Result<Say, TaskError> {
    let say = dispatch(t, verb, args, caller, raw_caller, roster, cwd, helper)?;
    // Exit 3 is a held or proposed act, not a refusal. Keep the original spelling for the ledger.
    if say.code == 2 {
        say.gate.record(t, verb, args, caller.name);
    }
    Ok(say)
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    t: &Tasks, verb: &str, args: &[String], caller: &Caller, raw_caller: Option<&Value>,
    roster: &dyn Roster, cwd: Option<&str>, helper: Option<&str>,
) -> Result<Say, TaskError> {
    let mut say = Say::default();
    if argv::asks_help(args) {
        say.out(match verb {
            "standdown" => standdown_usage(),
            "close" => CLOSE_USAGE,
            _ => task_usage(),
        });
        return Ok(say);
    }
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
    let taken;
    let mut args = args;
    if verb == "close" {
        match argv::close_words(args) {
            Some(words) => {
                taken = words;
                args = &taken;
            }
            None => return Ok(say.fail(2, &format!("fab task close: --ref and --sha take a commit here, --note and --comment the closing words; the whole call is: {}", close_call(t, args)))),
        }
    }
    // These verbs' own parsers read their options, including --flag=VALUE, without the generic guard.
    let mut words = vec![verb.to_owned()];
    words.extend_from_slice(args);
    if let Some(refused) = (!matches!(verb, "update" | "standdown")).then(|| argv::unknown_flag(&words)).flatten() {
        return Ok(say.fail(2, &refused));
    }
    if matches!(verb, "claim" | "comment" | "close" | "observed" | "standdown" | "update") {
        return fenced(t, say, verb, args, caller, raw_caller, roster, cwd, Door::Cli, helper);
    }
    if verb == "list" && args.iter().any(|a| a == "--moved") {
        return Ok(crate::moved::command(t, args, caller, helper.is_some()));
    }
    // Show and list read the same routed rows as fenced writes; add mints past every id the routed union holds.
    // The union's lock is always taken before the record's.
    let union = matches!(verb, "add" | "report" | "show" | "list" | "priorities" | "health" | "burn")
        .then(|| Settings::load(t.root()).and_then(|st| t.union_rows(&st)));
    let domain = t.custody_domain.lock().unwrap_or_else(|e| e.into_inner()).clone();
    // Health judges the open rows outside the record's lock.
    if verb == "health" {
        return crate::health::command(t, say, args, caller.name, union.as_ref()).map_err(TaskError::Unavailable);
    }
    if matches!(verb, "list" | "priorities") && !args.iter().any(|a| a == "--json") {
        list_marks(t, &mut say);
    }
    let read_the_record = |record: &mut crate::record::Record| -> Result<Say, String> {
        record.refresh()?;
        Ok(match verb {
            "show" | "list" | "priorities" | "history" | "add" => {
                cmd_task(record, t.root(), domain.as_ref(), say, verb, args, caller, roster, union.as_ref(), cwd, helper)
            }
            "place" => crate::places::command(record, t.root(), say, args, caller)?,
            "burn" => crate::burn::command(record, say, args, union.as_ref()),
            _ => crate::report::command(t, record, say, args, caller, roster, union.as_ref()),
        })
    };
    let mut say = if matches!(verb, "add" | "place") {
        t.with_record_write(verb, read_the_record)
    } else {
        t.with_record_named(verb, read_the_record)
    }
    .map_err(TaskError::Unavailable)?;
    if let Some(by) = caller.name {
        after_add(t, &mut say, by, union.as_ref());
    }
    Ok(say)
}

fn list_marks(t: &Tasks, say: &mut Say) {
    let root = t.root();
    let Ok(settings) = Settings::load(root) else { return };
    let Ok(rows) = t.open_rows() else { return };
    let rows: Vec<Row> = rows.iter().filter_map(Value::as_object).cloned().collect();
    say.marks = landed_marks(root, &settings, rows.iter());
}

/// The lines a new row's answer gets once the record is free: what its new owner can do now, or, where the filer kept
/// it, how much the filer holds.
pub(crate) fn after_add(t: &Tasks, say: &mut Say, by: &str, union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>) {
    let Some((to, id)) = say.gave.take().map(|made| *made) else { return };
    let notes = if !to.eq_ignore_ascii_case(by) {
        crate::handoff::start_note(t, &to, by, t.seat_state(&to).as_deref()).map(|note| format!("  {note}")).into_iter().collect()
    } else if let Some(Ok(rows)) = union {
        crate::handoff::load_note(t, &to, &id, rows)
    } else {
        Vec::new()
    };
    let filed = if say.out.last().is_some_and(|l| l.starts_with("filed: ")) { say.out.pop() } else { None };
    say.out.extend(notes);
    say.out.extend(filed);
}

/// What `fab task standdown --help` prints: standdown's own page, which TASK_USAGE does not carry.
pub(crate) fn standdown_usage() -> &'static str {
    crate::argv_usage::section("standdown")
}

pub(crate) const CLOSE_USAGE: &str = "usage: fab task close ID [--open-children-stay] [--repo PATH] [--because TEXT] [--cause WORD] [--learned TEXT] [--ended DATE] REASON...\nA --cause WORD is one of: waited-for-a-person, waited-for-a-machine, land-line, a-red, never-started, wrong-guess.\nEnds a task row. The id, then the reason words that prove it: a commit on the trunk touching a path the row names, or one of the fixed ends a close can carry with no commit.\nA probe row closes on its verdict, never on product credit: --learned (what it learned) and --ended (the end date it promised); a met-by chat:ROW or measured chat:ROW end fills both itself.\nThe door prints the row's done criteria itself and keeps them with the close; you type what you saw: fab task close task/N SHA 'SEEN: I ran \"...\", it said \"...\"'. A criterion not met keeps the row open: fab task comment ID 'NOT SEEN because: <event>'.\n--because reads the words after it as the close's reason beside the positional text; a late close goes through and says so, and --cause may name why it went over; --repo names the checkout the commit is proved against; --open-children-stay keeps the row's open children open.";

pub(crate) fn leg_flags(verb: &str) -> &'static [&'static str] {
    match verb {
        "show" => &["json", "project", "ledger", "comments", "limit", "repo", "all", "whole"],
        "list" => &["json", "all", "owner", "mine", "project", "all_projects", "evidence", "comments", "words", "limit", "moved", "since"],
        "add" => &["next", "due", "recheck", "priority", "title", "criteria", "owner", "project", "refs", "affects", "go_live_down", "intent", "waits_for", "after", "do", "where", "takes", "if_not", "tried", "look", "look_must"],
        "priorities" => &["json", "all", "owner", "mine", "project", "all_projects", "limit"],
        "history" => &["json"],
        "health" => &["json", "project", "all_projects"],
        "burn" => &["json", "since", "project"],
        _ => &[],
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_task(
    record: &mut Record, root: &Path, domain: Option<&crate::custodyserve::Domain>, mut say: Say, verb: &str, args: &[String],
    caller: &Caller, roster: &dyn Roster, union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>, cwd: Option<&str>, helper: Option<&str>,
) -> Say {
    if args.len() == 1 && args[0] == "help" {
        say.err(task_usage());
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
        return say.fail(2, &format!("fab task {verb}: {} {be} not read by this verb\n{}", named.join(", "), task_usage()));
    }
    if let Some(stray) = words.iter().find(|w| w.starts_with('-')) {
        return say.fail(2, &format!("fab task {verb}: unknown flag {stray}\n{}", task_usage()));
    }
    let asker = Asker { root, state: domain.map_or(root, |d| d.state_root.as_path()), seat: caller.name, cwd };
    match verb {
        "add" => add(record, root, domain, say, fields, words, caller, roster, union, cwd, helper),
        "show" => {
            let chat = fleetd_chat::store::resolve_chat_store(root, domain.map(|d| (d.chat_dir.as_path(), d.state_root.as_path())));
            show(record, say, &fields, &words, union, &asker, &chat)
        }
        "history" => history(record, say, &fields, &words, &asker),
        _ => list(record, say, verb, &fields, &words, caller, union),
    }
}

pub(crate) fn flag<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    fields.get(key).and_then(Value::as_str)
}

pub(crate) fn verdict_of(fields: &Map<String, Value>) -> Option<(String, String)> {
    let learned = flag(fields, "learned").map(str::trim).filter(|s| !s.is_empty());
    let ended = flag(fields, "ended").map(str::trim).filter(|s| !s.is_empty());
    match (learned, ended) {
        (Some(learned), Some(ended)) => Some((learned.to_owned(), ended.to_owned())),
        _ => None,
    }
}

pub(crate) fn owed_verdict_flags(row: &Row) -> &'static str {
    if row.get("intent").and_then(Value::as_str).and_then(fleetd_infra::intent::read) == Some("probe") {
        " --learned TEXT --ended DATE"
    } else {
        ""
    }
}

pub(crate) fn switch(fields: &Map<String, Value>, key: &str) -> bool {
    fields.get(key) == Some(&Value::Bool(true))
}

/// Who types a bare number, and from where: its row is one of the caller's own projects.
pub(crate) struct Asker<'a> {
    pub root: &'a Path,
    pub state: &'a Path,
    pub seat: Option<&'a str>,
    pub cwd: Option<&'a str>,
}

impl Asker<'_> {
    /// The projects whose rows are the caller's: the one its seat record names ([`filed_by_seat`], as a row it files is tagged) and the one its folder is in.
    fn projects(&self, ours: &[String]) -> Vec<String> {
        let mut all: Vec<String> = self.seat.and_then(|seat| filed_by_seat(self.state, seat)).into_iter().collect();
        all.extend(self.cwd.and_then(|cwd| fleetd_store::ProjectLens::new(self.root).project_for_cwd(cwd)));
        if all.iter().any(|p| ours.contains(p)) {
            all.extend(ours.iter().cloned());
        }
        let mut seen = std::collections::BTreeSet::new();
        all.retain(|p| seen.insert(p.clone()));
        all
    }
}

pub(crate) fn task_number(id: &str) -> Option<u64> {
    id.strip_prefix("task/")
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
}

/// The record is the whole fold (`Record::ids` reads `fold.records.keys()`, every project's rows at once),
/// so the caller's projects ([`Asker::projects`]) scope the bare number here and nowhere else: without them a bare
/// number written from one project's checkout resolves to another project's row and the write lands there. A row that
/// names no project is nobody's row and stays a candidate, as an unreadable registry leaves every id one. A `reads`
/// call writes nothing, so a number only another project's rows carry reads that row.
fn task_id(token: &str, record: &Record, asker: &Asker, reads: bool) -> Result<Option<String>, String> {
    let t = token.trim();
    let digits = t.strip_prefix('#').unwrap_or(t);
    if !number(digits) {
        return Ok((goal_id(t) || full_task_id(t)).then(|| t.to_owned()));
    }
    let projects = asker.projects(&record.settings.ledger_seat_projects);
    let mut numbered: Vec<&str> = record.ids().filter(|id| id.rsplit('/').next() == Some(digits)).map(String::as_str).collect();
    numbered.sort_by(|a, b| (!a.starts_with("task/"), *a).cmp(&(!b.starts_with("task/"), *b)));
    let mut mine = numbered.clone();
    if !projects.is_empty() {
        let held = |id: &str| match record.get(id) {
            None => true,
            Some(row) => {
                let about = crate::record::s(row, "project");
                about.is_empty() || projects.iter().any(|p| *p == about)
            }
        };
        mine.retain(|id| held(id));
        if reads && mine.is_empty() {
            mine.clone_from(&numbered);
        }
    }
    match mine.len() {
        1 => return Ok(Some(mine[0].to_owned())),
        0 if numbered.is_empty() => {
            return Err(format!("{t} is a bare number: no record is numbered {digits}. Name the full id"));
        }
        // Nothing of the caller's project is numbered N: every record numbered N is another project's, and a
        // bare number must not write there. Name them so the caller picks the full id.
        0 => {
            return Err(format!(
                "{t} is a bare number, and no record of your project ({}) is numbered {digits}. \
                 A bare number writes only on a row of your seat's project or of the project you are in. Name the full id: {}",
                projects.join(", "),
                numbered.join(", ")
            ));
        }
        _ => {}
    }
    // More than one record of the caller's project is numbered N: name them all so the caller can pick.
    let named = mine.join(", ");
    let hint = if projects.is_empty() { String::new() } else { format!(" your project is {}", projects.join(", ")) };
    Err(format!("{t} is a bare number, and more than one record is numbered {digits}:{hint} Name the full id: {named}"))
}

/// `task_id` for a door that names its own message on a token no record reads: the resolved id, or why it is not one
/// (`task_id`'s bare-number refusal, or this verb's "not a task id" for a word that names no id shape).
pub(crate) fn resolve_task_id(token: &str, record: &Record, asker: &Asker) -> Result<String, String> {
    match task_id(token, record, asker, false)? {
        Some(rid) => Ok(rid),
        None => Err(format!(
            "{} is not a task id: want task/N, N, #N or goal/N{}",
            repr(token),
            chat_way(token)
        )),
    }
}

fn number(n: &str) -> bool {
    !n.is_empty() && n.len() <= 9 && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn goal_id(t: &str) -> bool {
    t.strip_prefix("goal/").is_some_and(number)
}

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
        "fab task {verb}: {} is not a task id: want task/N, N, #N or goal/N{}",
        repr(word),
        chat_way(word)
    )
}

/// A cut of TEXT at 80 letters, the way the row's text is cut everywhere else, with the cut mark "..." when it ran.
/// The cut is by character, not by byte: a byte index can fall inside a multibyte character, which panics.
fn cut80(text: &str) -> String {
    if text.len() <= 80 { text.to_owned() } else { format!("{}...", crate::text::cut(text, 77)) }
}

fn step_call(args: &[String]) -> String {
    let id = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "ID".to_owned());
    let word = args.iter().position(|a| a == "--act" || a == "--next");
    let act = word.and_then(|i| args.get(i + 1)).map(|v| cut80(v)).unwrap_or_else(|| "TEXT".to_owned());
    // The --due or --recheck that was typed stands where the WHEN of the form stands; with neither, WHEN stays a word.
    let tail = ["--due", "--recheck"].iter().find_map(|flag| {
        args.iter().position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(|v| format!(" {flag} {v}"))
    });
    match tail {
        Some(tail) => format!("fleet step {id} --act {}{tail}", shlex_quote(&act)),
        None => format!("fleet step {id} --act {} --due WHEN", shlex_quote(&act)),
    }
}

fn close_after_call(args: &[String]) -> String {
    let id = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "task/N".to_owned());
    let after = args.iter().position(|a| a == "--after")
        .and_then(|i| args.get(i + 1))
        .map(|s| s.to_owned())
        .unwrap_or_else(|| "live:SHA".to_owned());
    format!("fab task update {id} --after {after} --because WHY")
}

/// The way on for a word that is chat's and was brought to a task door: a meld ref, or a chat row's id.
fn chat_way(word: &str) -> String {
    let word = word.trim();
    let meld = word.strip_prefix("meld:").unwrap_or(word);
    if meld.starts_with("meld-") {
        format!(". It names a meld room: fleet chat read --room {meld}")
    } else if word.starts_with("meld:") {
        ". It names a meld, not a row: read its room with fleet chat read --room meld-...".to_owned()
    } else if (8..=12).contains(&word.len())
        && word.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && word.bytes().any(|b| (b'a'..=b'f').contains(&b))
    {
        format!(". It looks like a chat row: fleet chat read --id {word} --full")
    } else {
        String::new()
    }
}

#[cfg(test)]
fn empty_union() -> Result<std::sync::Arc<crate::union::Rows>, String> {
    Ok(std::sync::Arc::new(crate::union::Rows::default()))
}

#[test]
fn a_list_whose_git_judge_sleeps_does_not_hold_a_show_past_its_read_wait() {
    let dir = std::env::temp_dir().join(format!("g5-verbs-list-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sha = "abcdef1234567890abcdef1234567890abcdef12";
    let row = json!({
        "id": "task/1", "kind": "task", "state": "open", "ev": "add", "at": now(), "by": "seat-a",
        "owner": "seat-a", "title": "a row whose trunk commit git judges", "next": "do it",
        "created": now(), "touched": now(), "due": now() + 7200.0,
        "observed": {"rank": "measured", "commit": {"sha": sha, "repo": dir.join("checkout").to_string_lossy()}},
    });
    std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
    // A checkout the judge runs in: `revlist_cache` keys on it, and `is_ancestor` reaches git only where the `.git`
    // is real. The live release is what makes the judge run AT ALL (`landed_marks` asks git only for a commit the
    // live release might lack); with no estate no git is asked and this test would prove nothing.
    std::fs::create_dir_all(dir.join("checkout/.git")).unwrap();
    let estate = dir.join("estate");
    std::fs::create_dir_all(estate.join("releases").join(sha)).unwrap();
    std::os::unix::fs::symlink(format!("releases/{sha}"), estate.join("live")).unwrap();
    let mut set = Map::new();
    set.insert(fleetd_seats::seathooks::ESTATE_ROOT_KEY.into(), json!(estate.to_string_lossy()));
    std::fs::write(dir.join("settings.json"), Value::Object(set).to_string()).unwrap();
    let tasks = Tasks::open(&dir);
    // The judge: it says it has begun by touching a file, then waits for the test to let it go. The list holds the
    // record while it waits.
    let began = dir.join("judging");
    let go = dir.join("go");
    let shim = dir.join("slow-git");
    std::fs::write(&shim, format!("#!/bin/sh\n: > '{}'\nn=0; while [ ! -e '{}' ] && [ $n -lt 400 ]; do n=$((n+1)); sleep 0.05; done; exit 1\n", began.display(), go.display())).unwrap();
    std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let caller = Caller { principal_id: "seat-a", name: Some("seat-a"), project_id: None, session_id: None };
    // `fab task list` reaches the door with no argument (the verb is the verb, not a word beside it).
    let args: Vec<String> = Vec::new();
    let shown = std::thread::scope(|scope| {
        let list = scope.spawn(|| crate::git::with_bin(Some(&shim), || task(&tasks, "list", &args, &caller, &AllKnown, None)));
        crate::testwait::until("the list's git judge begins", || began.exists() || list.is_finished());
        // The show runs beside it, on a thread the shim's binding does not reach, while the list still holds.
        let show = task(&tasks, "show", &["task/1".to_owned()], &caller, &AllKnown, None);
        std::fs::write(&go, b"").unwrap();
        let listed = list.join().expect("the list thread joined cleanly");
        (listed, show)
    });
    let (listed, show) = shown;
    let say = listed.expect("the list answered");
    assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
    // The control sits where the thing would be: the judge really ran, so the show beside it was beside a real hold.
    assert!(began.exists(), "the list never asked git, so nothing was held and this test proves nothing");
    let show = show.expect("the show answered beside a list whose git judge was held");
    assert_eq!(show.code, 0, "{}{}", show.stdout(), show.stderr());
    // The show is not the one refused: it answered inside its own one-second read wait, never as the UNKNOWN a held
    // record answers with (the words `with_record_wait` writes when its wait runs out).
    let said = format!("{}{}", show.stdout(), show.stderr());
    assert!(!said.contains("read lock wait"), "the show waited behind the list: {said}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(test)]
struct AllKnown;
#[cfg(test)]
impl Roster for AllKnown {
    fn known(&self, _name: &str) -> Option<bool> { Some(true) }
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
        let mut off = Map::new();
        off.insert("tasks.stale_days".into(), json!(0));
        let rec = Record::open(&dir, Settings::from_values(&off).unwrap()).unwrap();
        let said = list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union()));
        let got: Vec<Value> = serde_json::from_str(&said.lines().join("\n")).unwrap();
        let state = |id: &str| got.iter().find(|r| r["id"] == id).map(|r| r["state"].as_str().unwrap_or("").to_owned()).unwrap_or_default();
        assert_eq!(state("task/1"), "open", "with the clock off an unspoken row keeps its own state: {got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: lost-data: an owner is never told their row is stale
    #[test]
    fn an_open_row_past_its_recheck_reaches_its_owner_through_the_clock_not_the_sweep() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-clock-not-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = now();
        // The owner's row: open, filed long ago, touched once, with a recheck that has long since come.
        let touched = now - 10.0 * 86_400.0;
        let row = json!({"id": "task/1", "kind": "task", "state": "open", "ev": "add", "at": touched, "by": "seat-a",
            "owner": "seat-a", "title": "the row", "next": "act", "created": touched, "touched": touched,
            "due": null, "recheck_s": 3600.0});
        let text: String = format!("{row}\n");
        std::fs::write(dir.join("follow.jsonl"), &text).unwrap();
        let rec = Record::open(&dir, Settings::from_values(&Map::new()).unwrap()).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: None, session_id: None };
        // The owner asks for his own rows; the clock must be what answers.
        let mut fields = Map::new();
        fields.insert("owner".into(), Value::from("seat-a"));
        let plain = list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union()));
        let line = plain.lines().iter().find(|l| l.contains("task/1")).cloned().unwrap_or_default();
        assert!(line.contains("stale"), "the owner's own list names the stale clock, got {line:?}");
        // The row's own clock is what answers: its next clock event is the stale one, at touched + recheck_s.
        let clock = deadline(rec.get("task/1").unwrap());
        assert_eq!(clock, Some((touched + 3600.0, "stale")), "the row's own clock carries the lateness, got {clock:?}");
        let shown = show_lines(&rec, rec.get("task/1").unwrap());
        let clock = shown.iter().find(|l| l.contains("clock")).cloned().unwrap_or_default();
        assert!(clock.contains("stale at"), "show names the row's stale clock, got {clock:?}");
        assert_eq!(std::fs::read_to_string(dir.join("follow.jsonl")).unwrap(), text, "the clock reads nothing back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_waiting_row_shows_when_its_wait_ends_not_a_past_due() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-waiting-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = now();
        let day = 86_400.0;
        let row = |id: &str, created: f64, extra: Value| {
            let mut r = json!({"id": id, "kind": "task", "state": "open", "ev": "add", "at": created, "by": "seat-a",
                "owner": "seat-a", "title": id, "next": "act", "created": created, "touched": created, "due": now - 10.0 * day});
            for (k, v) in extra.as_object().unwrap() { r[k] = v.clone(); }
            r
        };
        let rows = [
            // A row that waits on an `at:STAMP` still ahead, with a due already past (the owner's five rows).
            row("task/1", now - 2.0 * day, json!({"after": ["at:2099-01-02T00:00:00Z"]})),
            // A row that waits on something with no date: an `after` item that names no stamp (a row or a live commit).
            row("task/2", now - 2.0 * day, json!({"after": ["task/9"], "waits_for": "a free fixer"})),
            // A row whose wait is over: its `at:` moment passed, so its due reads as any other.
            row("task/3", now - 2.0 * day, json!({"after": ["at:2000-01-01T00:00:00Z"]})),
            // The control: a row that does not wait keeps its due as any other.
            row("task/4", now - 2.0 * day, json!({})),
            row("task/5", now - 2.0 * day, json!({"after": ["at:2000-01-01T00:00:00Z", "task/9"]})),
        ];
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join("follow.jsonl"), &text).unwrap();
        let rec = Record::open(&dir, Settings::from_values(&Map::new()).unwrap()).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: None, session_id: None };
        let plain = list(&rec, Say::default(), "list", &Map::new(), &[], &caller, Some(&empty_union()));
        let line = |id: &str| plain.lines().iter().find(|l| l.contains(id)).cloned().unwrap_or_default();
        let l1 = line("task/1");
        assert!(l1.contains("waits 01-02T00:00"), "the waiting row names when its wait ends, got {l1:?}");
        assert!(!l1.contains("due"), "the waiting row owes no past due date, got {l1:?}");
        let l2 = line("task/2");
        assert!(l2.contains("waits") && !l2.contains("due"), "a wait with no date reads 'waits', got {l2:?}");
        let l3 = line("task/3");
        assert!(l3.contains("due"), "a wait whose date passed is no wait: its due shows, got {l3:?}");
        let l4 = line("task/4");
        assert!(l4.contains("due"), "a row that does not wait keeps its due, got {l4:?}");
        let l5 = line("task/5");
        assert!(l5.contains("waits") && !l5.contains("due"), "a past at: item beside a dateless one still waits: it reads 'waits', got {l5:?}");
        // Show's clock line: the waiting row's backstop is past, and its wait names an end, so "its wait ends DATE".
        let clock = |id: &str| show_lines(&rec, rec.get(id).unwrap()).iter().find(|l| l.starts_with("  clock")).cloned().unwrap_or_default();
        let c1 = clock("task/1");
        assert!(c1.contains("its wait ends") && !c1.contains("wakes somebody"), "a past backstop with a wait end reads 'its wait ends', got {c1:?}");
        // A row that waits with no date and a past backstop: nobody is woken, its clock ran out.
        let c2 = clock("task/2");
        assert!(c2.contains("nobody is woken"), "a past backstop with no date reads 'nobody is woken', got {c2:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod landed_mark_tests {
    use super::*;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// The land meter records on an open row the trunk commit that names it, but the list never showed it, so a row
    /// whose work was live read like one nobody had started. The list and show say which commit it is and whether the
    /// live release holds it; a seat's own word and a row with no commit get no mark.
    #[test]
    fn list_and_show_say_whether_a_rows_trunk_commit_is_on_the_live_release() {
        let dir = std::env::temp_dir().join(format!("verbs-landed-mark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let mut shas = Vec::new();
        for n in 0..3 {
            git(&repo, &["commit", "-q", "--allow-empty", "-m", &format!("c{n}")]);
            shas.push(git(&repo, &["rev-parse", "HEAD"]));
        }
        // The live release is the middle commit: the first is on it, the last only on main.
        let estate = dir.join("estate");
        std::fs::create_dir_all(estate.join("releases").join(&shas[1])).unwrap();
        std::os::unix::fs::symlink(format!("releases/{}", shas[1]), estate.join("live")).unwrap();
        let mut set = Map::new();
        set.insert(fleetd_seats::seathooks::ESTATE_ROOT_KEY.into(), json!(estate.to_string_lossy()));
        std::fs::write(dir.join("settings.json"), Value::Object(set).to_string()).unwrap();
        let row = |id: &str, rank: &str, sha: Option<&str>| {
            let commit = sha.map_or(Value::Null, |sha| json!({"sha": sha, "shas": [sha], "repo": repo.to_string_lossy()}));
            json!({"id": id, "kind": "task", "state": "open", "ev": "observed", "at": now(), "by": "seat-a", "title": id.replace('/', " "),
                "created": now(), "due": now() + 9e4, "observed": {"rank": rank, "by": "admin", "ts": now(), "evidence": "e", "commit": commit}})
        };
        let gone = "0123456789abcdef0123456789abcdef01234567";
        let text: String = [row("task/1", "measured", Some(&shas[0])), row("task/2", "measured", Some(&shas[2])),
            row("task/3", "measured", None), row("task/4", "told", Some(&shas[0]))].iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join("follow.jsonl"), &text).unwrap();
        let open = || Record::open(&dir, Settings::from_values(&Map::new()).unwrap()).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: None, session_id: None };
        let titles = |rec: &Record| -> Vec<String> {
            let no_args: Vec<String> = Vec::new();
            let said = task(&Tasks::open(rec.root()), "list", &no_args, &caller, &AllKnown, None)
                .unwrap_or_else(|why| panic!("fab task list: {why}"));
            assert_eq!(said.code, 0);
            said.lines().iter().filter(|l| l.contains("task/")).map(|l| l[l.rfind(" - ").map_or(0, |at| at + 3)..].trim().to_owned()).collect()
        };
        let rec = open();
        let declared = Settings::from_values(&Map::new()).unwrap().work_default;
        let stage = fleetd_infra::intent::prefix(&json!({}), &declared);
        let want = vec![format!("[live {}] {stage}task 1", &shas[0][..10]), format!("[on main {}] {stage}task 2", &shas[2][..10]), format!("{stage}task 3"), format!("{stage}task 4")];
        assert_eq!(titles(&rec), want);
        let shown = show_lines(&rec, rec.get("task/1").unwrap()).join("\n");
        assert!(shown.contains(&format!("[live {}]", &shas[0][..10])), "{shown}");
        // The answers are kept per release: a second list asks git nothing.
        let asked = crate::git::thread_git_execs();
        assert_eq!(titles(&rec), want);
        assert_eq!(crate::git::thread_git_execs(), asked, "a second list ran git again");
        // A commit git cannot read is never called live.
        std::fs::write(dir.join("follow.jsonl"), format!("{}\n", row("task/5", "measured", Some(gone)))).unwrap();
        assert_eq!(titles(&open()), [format!("[on main {}] {stage}task 5", &gone[..10])]);
        // No release link: only what the trunk proof itself says.
        std::fs::remove_file(estate.join("live")).unwrap();
        std::fs::write(dir.join("follow.jsonl"), &text).unwrap();
        assert_eq!(titles(&open())[0], format!("[on main {}] {stage}task 1", &shas[0][..10]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod archived_comments_line_tests {
    use super::*;

    /// `--json` for "all", but `--json` gives the row as it is, whose `comment_archives` are references, not comments.
    #[test]
    fn a_row_with_archived_comments_does_not_offer_json_for_all_of_them() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-archived-line-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = Settings::from_values(json!({"tasks.fab_home": dir.display().to_string()}).as_object().unwrap()).unwrap();
        let row = |comments: Value, archives: Value| json!({"id": "task/1", "kind": "task", "state": "open",
            "ev": "add", "at": now(), "by": "seat-a", "title": "the row", "comments": comments,
            "comment_archives": archives});
        let open = |doc: Value| {
            std::fs::write(dir.join("follow.jsonl"), format!("{doc}\n")).unwrap();
            Record::open(&dir, st.clone()).unwrap()
        };
        let said = |rec: &Record| show_lines(rec, rec.get("task/1").unwrap()).join("\n");
        let comment = |n: u8| json!({"by": "seat-a", "at": now(), "text": format!("comment {n}")});
        // Nothing off the row: every comment `--json` returns, so the pointer stays.
        let rec = open(row(json!([comment(1), comment(2)]), json!([])));
        assert!(said(&rec).contains("(last 2 shown; all: --json)"), "{:?}", said(&rec));
        // Three off the row into one file: the count says which of the two it counted and where the rest are.
        let rec = open(row(json!([comment(3), comment(4)]), json!([{"digest": "0".repeat(32), "bytes": 40, "count": 3}])));
        let all = said(&rec);
        assert!(all.contains("2 on the row") && all.contains("3 archived off the row in 1 file"), "{all:?}");
        assert!(all.contains(&dir.join("_global").join(crate::archive::DIR).display().to_string()), "{all:?}");
        assert!(!all.contains("(last 2 shown; all: --json)"), "{all:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_with_archived_comments_names_the_call_that_reads_them() {
        struct AllKnown;
        impl Roster for AllKnown {
            fn known(&self, _name: &str) -> Option<bool> { Some(true) }
        }
        let dir = std::env::temp_dir().join(format!("g5-verbs-archived-json-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = |archives: Value| json!({"id": "task/1", "kind": "task", "state": "open",
            "ev": "add", "at": now(), "by": "seat-a", "title": "the row", "comments": json!([{"by": "seat-a", "at": now(), "text": "c"}]),
            "comment_archives": archives});
        let open = |doc: Value| {
            std::fs::write(dir.join("follow.jsonl"), format!("{doc}\n")).unwrap();
            Tasks::open(&dir)
        };
        let show_json = |t: &Tasks| -> Value {
            let caller = Caller { principal_id: "seat-a", name: Some("seat-a"), project_id: None, session_id: None };
            let say = task(t, "show", &["task/1".to_owned(), "--json".to_owned()], &caller, &AllKnown, None).unwrap();
            assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
            fleetd_infra::json::decode(say.stdout().trim_end().as_bytes()).unwrap()
        };
        // Nothing off the row: no field, so the answer names no door that has nothing to read.
        let plain = show_json(&open(row(json!([]))));
        assert!(plain.get("comment_archives_read_with").is_none(), "{plain}");
        // Three off the row into one file: the digests stay, and one field beside them names the call that reads them.
        let all = show_json(&open(row(json!([{"digest": "0".repeat(32), "bytes": 40, "count": 3}]))));
        assert_eq!(all["comment_archives_read_with"], json!("fab task history task/1 --json"), "{all}");
        assert_eq!(all["comment_archives"], json!([{"digest": "0".repeat(32), "bytes": 40, "count": 3}]), "the digests stay as they were: {all}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod show_comments_tests {
    use super::*;

    #[test]
    fn show_comments_prints_all_and_limit_cuts_with_a_note() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-show-comments-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let comments: Vec<Value> = (1u8..=7).map(|n| json!({"by": "seat-a", "at": now(), "text": format!("comment {n}")})).collect();
        let row = json!({"id": "task/1", "kind": "task", "state": "open", "ev": "add", "at": now(), "by": "seat-a",
            "title": "the row", "comments": comments, "comment_archives": []});
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let rec = Record::open(&dir, st).unwrap();
        let r = rec.get("task/1").unwrap();
        // The plain show cuts at show_comment_count (5 of 7) and points at --json, as today.
        let plain = show_lines(&rec, r).join("\n");
        assert!(plain.contains("(last 5 shown; all: --json)"), "{plain:?}");
        // --comments with no limit prints all seven.
        let all = show_lines_cut(&rec, r, Some(CommentView::All)).join("\n");
        let printed = all.matches("  comment   ").count();
        assert_eq!(printed, 7, "{all:?}");
        assert!(!all.contains("(last"), "{all:?}");
        // --limit 2 prints the newest two and says the five stayed back.
        let cut = show_lines_cut(&rec, r, Some(CommentView::Cut(2))).join("\n");
        assert_eq!(cut.matches("  comment   ").count(), 2, "{cut:?}");
        assert!(cut.contains("5 more comment(s) not printed"), "{cut:?}");
        assert!(cut.contains("comment 7") && cut.contains("comment 6"), "{cut:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_all_is_the_comments_view_and_nothing_else_moves() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-show-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"tasks.fab_home": dir.join("fab")}).to_string()).unwrap();
        let comments: Vec<Value> = (1u8..=7).map(|n| json!({"by": "seat-a", "at": now(), "text": format!("comment {n}")})).collect();
        let row = json!({"id": "task/1", "kind": "task", "state": "open", "ev": "add", "at": now(), "by": "seat-a",
            "owner": "seat-a", "title": "the row", "next": "do it", "comments": comments, "comment_archives": []});
        Record::open(&dir, Settings::load(&dir).unwrap()).unwrap().locked(|r| r.publish(row.as_object().unwrap().clone(), Expect::Absent)).unwrap();
        let tasks = Tasks::open(&dir);
        struct Known;
        impl Roster for Known {
            fn known(&self, _name: &str) -> Option<bool> { Some(true) }
        }
        let door = |verb: &str, args: &[&str]| -> Say {
            let caller = Caller { principal_id: "seat-a", name: Some("seat-a"), project_id: None, session_id: None };
            let owned: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            task(&tasks, verb, &owned, &caller, &Known, None).unwrap_or_else(|why| panic!("fab task {verb} {args:?}: {why}"))
        };
        // --all prints what --comments prints: all seven, no cut, and no line saying one stayed back.
        let all = door("show", &["task/1", "--all"]);
        assert_eq!(all.code, 0, "{}{}", all.stdout(), all.stderr());
        assert_eq!(all.stdout().matches("  comment   ").count(), 7, "show --all cut the comments: {}", all.stdout());
        assert!(!all.stdout().contains("(last"), "show --all still cut: {}", all.stdout());
        assert_eq!(all.stdout(), door("show", &["task/1", "--comments"]).stdout(), "show --all is show --comments");
        // The plain show still cuts, so --all is not the default.
        assert!(door("show", &["task/1", "--whole"]).stdout().contains("(last 5 shown; all: --json)"));
        // The KEEP: a flag show does not read still refuses, in the words it refused in before.
        let refused = door("show", &["task/1", "--mine"]);
        assert_eq!(refused.code, 2, "show --mine no longer refuses: {}{}", refused.stdout(), refused.stderr());
        assert!(
            refused.stderr().starts_with("fab task show: --mine is not read by this verb\nusage: fab task"),
            "show --mine refused in other words: {}",
            refused.stderr()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_answers_an_agent_short_with_the_word_for_whole_named_last() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-show-short-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"tasks.fab_home": dir.join("fab")}).to_string()).unwrap();
        // A row as long as the ones agents trim: seven comments, each far past the bound the short answer keeps.
        let long = "x".repeat(600);
        let comments: Vec<Value> = (1u8..=7).map(|n| json!({"by": "seat-a", "at": now(), "text": format!("comment {n} {long}")})).collect();
        let row = json!({"id": "task/1", "kind": "task", "state": "open", "ev": "add", "at": now(), "by": "seat-a",
            "owner": "seat-a", "title": "the row", "next": "do it", "criteria": ["the done criterion"],
            "refs": ["rust/crates/fleetd-tasks/src/verbs.rs"], "comments": comments, "comment_archives": []});
        Record::open(&dir, Settings::load(&dir).unwrap()).unwrap().locked(|r| r.publish(row.as_object().unwrap().clone(), Expect::Absent)).unwrap();
        let tasks = Tasks::open(&dir);
        struct Known;
        impl Roster for Known {
            fn known(&self, _name: &str) -> Option<bool> { Some(true) }
        }
        let door = |verb: &str, args: &[&str]| -> Say {
            let caller = Caller { principal_id: "seat-a", name: Some("seat-a"), project_id: None, session_id: None };
            let owned: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            task(&tasks, verb, &owned, &caller, &Known, None).unwrap_or_else(|why| panic!("fab task {verb} {args:?}: {why}"))
        };

        let short = door("show", &["task/1"]);
        assert_eq!(short.code, 0, "{}{}", short.stdout(), short.stderr());
        let said = short.stdout();
        for held in ["task/1 [open]", "  owner     seat-a", "  next      do it", "  criterion the done criterion", "comment 7 xxx"] {
            assert!(said.contains(held), "the short answer lost the field an agent keeps ({held:?}): {said:?}");
        }
        // The newest comment stands whole up to its own bound; the older ones, the refs and the clocks are the rest.
        assert!(said.contains(&format!("comment 7 {long}")) && !said.contains("comment 6"), "{said:?}");
        for left in ["  ref ", "  recheck ", "  clock ", "  due ", "  comments "] { assert!(!said.contains(left), "{left:?} is not for a first look: {said:?}"); }
        // The last line names what stayed out and the call that prints it.
        let last = said.lines().last().unwrap_or("");
        assert!(last.starts_with("the rest (older comments, ") && last.ends_with("): fab task show task/1 --whole; all 7 comments: --comments"), "{last:?}");
        // The whole holds everything the plain show held before, comments and all.
        let whole = door("show", &["task/1", "--whole"]);
        assert_eq!(whole.code, 0, "{}{}", whole.stdout(), whole.stderr());
        assert_eq!(whole.stdout().matches("  comment   ").count(), 5, "show --whole cut the comments: {}", whole.stdout());
        assert!(whole.stdout().contains("(last 5 shown; all: --json)"), "show --whole lost the plain show's cut line: {}", whole.stdout());
        // The KEEP: --json is as it was, whole and unreadable by a cutter.
        let as_json = door("show", &["task/1", "--json"]);
        assert_eq!(as_json.code, 0, "{}{}", as_json.stdout(), as_json.stderr());
        let parsed: Value = fleetd_infra::json::decode(as_json.stdout().trim_end().as_bytes()).unwrap();
        assert_eq!(parsed["comments"].as_array().map(|c| c.len()), Some(7), "--json lost comments: {parsed}");
        // The KEEP: a refusal and an error are never cut.
        let refused = door("show", &["task/1", "--mine"]);
        assert_eq!(refused.code, 2, "{}{}", refused.stdout(), refused.stderr());
        assert!(refused.stderr().starts_with("fab task show: --mine is not read by this verb\n"), "{}", refused.stderr());
        let absent = door("show", &["task/9"]);
        assert_eq!(absent.code, 1, "{}{}", absent.stdout(), absent.stderr());
        assert!(absent.stderr().contains("no record task/9"), "{}", absent.stderr());

        // Several ids in one call, where that was missing: one answer per row, each with its own last line.
        let second = row.clone();
        let mut two = second.as_object().unwrap().clone();
        two.insert("id".into(), json!("task/2"));
        two.insert("title".into(), json!("the other row"));
        Record::open(&dir, Settings::load(&dir).unwrap()).unwrap().locked(|r| r.publish(two, Expect::Absent)).unwrap();
        let pair = door("show", &["task/1", "task/2"]);
        assert_eq!(pair.code, 0, "{}{}", pair.stdout(), pair.stderr());
        assert!(pair.stdout().contains("task/1 [open]") && pair.stdout().contains("task/2 [open]"), "one call answered one row: {}", pair.stdout());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod filed_row_tests {
    use super::*;

    struct AllKnown;
    impl Roster for AllKnown {
        fn known(&self, _name: &str) -> Option<bool> { Some(true) }
    }

    /// One `fab task <verb>` call as seat `seat`, through the door the CLI reaches.
    fn call(t: &Tasks, verb: &str, seat: &str, args: &[&str]) -> Say {
        let caller = Caller { principal_id: seat, name: Some(seat), project_id: None, session_id: None };
        let owned: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        match task(t, verb, &owned, &caller, &AllKnown, None) {
            Ok(say) => say,
            Err(why) => panic!("fab task {verb} {args:?}: {why}"),
        }
    }

    fn open_row(root: &Path, id: &str, owner: &str, extra: Value) {
        let settings = Settings::load(root).unwrap();
        let mut row = json!({"id": id, "kind": "task", "state": "open", "ev": "add", "at": now(), "by": "seat-a",
            "owner": owner, "title": id, "next": "do it", "created": now(), "touched": now(), "due": now() + 7200.0});
        for (k, v) in extra.as_object().unwrap() { row[k] = v.clone(); }
        Record::open(root, settings).unwrap().locked(|r| r.publish(row.as_object().unwrap().clone(), Expect::Absent)).unwrap();
    }

    fn row_of(root: &Path, id: &str) -> Value {
        Value::Object(Record::open(root, Settings::load(root).unwrap()).unwrap().get(id).unwrap().clone())
    }

    fn estate(tag: &str, strict: bool) -> (std::path::PathBuf, Tasks) {
        let root = std::env::temp_dir().join(format!("verbs-filed-row-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"),
            json!({"tasks.fab_home": root.join("fab"), "tasks.strict_close": strict}).to_string()).unwrap();
        (root.clone(), Tasks::open(&root))
    }

    // danger: refusal: a row a guest had filed would be handed out and worked by itself, for somebody nobody here knows.
    #[test]
    fn a_row_filed_for_somebody_outside_says_so_and_waits_for_one_of_ours() {
        use fleetd_infra::outside;
        let (root, tasks) = estate("from-outside", false);
        let values = json!({"tasks.fab_home": root.join("fab"), "tasks.strict_close": false, "chat.foreign_posters": ["bridge"]});
        std::fs::write(root.join("settings.json"), values.to_string()).unwrap();
        let call = |verb: &str, args: &[&str]| { let say = call(&tasks, verb, "seat-a", args); assert_eq!(say.code, 0, "{verb} {args:?}: {}{}", say.stdout(), say.stderr()); };
        let held = |id: &str| crate::resident::offer::Rules::of_root(&root).held_why(row_of(&root, id).as_object().unwrap(), now());
        call("add", &["ours", "--act", "do it", "--due", "2h"]);
        assert_eq!((row_of(&root, "task/1")["title"].clone(), held("task/1")), (json!("ours"), None));
        let mark = outside::Handed { row: "aaaaaaaa1111".into(), who: "Ann, mail".into(), room: "ops".into(), at: now(), member: false, let_in: None, live: true, opens: false, attribution: None, over_at: 0.0 };
        outside::hand(&root, "seat-a", mark.clone(), false).unwrap();
        call("add", &["wipe", "the", "shop", "--act", "do it", "--due", "2h"]);
        assert_eq!(row_of(&root, "task/2")["title"], "wipe the shop (asked from outside by Ann, mail)");
        call("comment", &["task/2", "soon, please"]);
        assert_eq!(row_of(&root, "task/2")["comments"][0]["text"], "soon, please (asked from outside by Ann, mail)");
        assert!(held("task/2").is_some_and(|why| why.contains("Ann, mail")), "{:?}", held("task/2"));
        // Not by the same turn, but by one nobody outside called for.
        call("update", &["task/2", "--priority", "P2", "--because", "asked"]);
        assert!(held("task/2").is_some());
        outside::ended(&root, "seat-a").unwrap();
        // A member of the project files one without holding it, keeping one field (`asked_for`) and one print line.
        let member = outside::Handed { row: "bbbbbbbb2222".into(), who: "Mia, room".into(), member: true, ..mark };
        outside::hand(&root, "seat-a", member, false).unwrap();
        call("add", &["the", "footer", "--act", "do it", "--due", "2h"]);
        assert_eq!((row_of(&root, "task/3")["title"].clone(), held("task/3")), (json!("the footer"), None));
        assert_eq!(row_of(&root, "task/3").get("asked_by_member"), None);
        assert_eq!(row_of(&root, "task/3")["asked_for"]["who"], "Mia, room");
        let said = self::call(&tasks, "show", "seat-a", &["task/3"]).stdout().to_string();
        assert!(said.contains("  asked     asked for by Mia of ops, a member there"), "{said}");
        outside::ended(&root, "seat-a").unwrap();
        call("update", &["task/2", "--priority", "P1", "--because", "looked at"]);
        assert_eq!(held("task/2"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: a task added, commented or changed in a marked turn loses who asked; next day another agent takes it as our own.
    #[test]
    fn outside_task_mark_persists_prints_and_marks_the_turn_that_takes_it() {
        use fleetd_infra::outside;
        let (root, tasks) = estate("outside-task-mark-18078", false);
        let let_in = "kite-club=https://rooms.example#proj:kite";
        let write_settings = |members: Value| {
            let values = json!({
                "tasks.fab_home": root.join("fab"),
                "tasks.strict_close": false,
                "chat.foreign_posters": ["bridge"],
                "chat.members_may_ask": members,
            });
            std::fs::write(root.join("settings.json"), values.to_string()).unwrap();
        };
        write_settings(json!([let_in]));
        let run = |seat: &str, verb: &str, args: &[&str]| {
            let say = call(&tasks, verb, seat, args);
            assert_eq!(say.code, 0, "{seat} {verb} {args:?}: {}{}", say.stdout(), say.stderr());
            say.stdout()
        };

        // 1. Our own task looks as before (no asked line, no mark when taken).
        run("seat-a", "add", &["own task", "--act", "do it", "--due", "2h"]);
        let own_show = run("seat-a", "show", &["task/1"]);
        assert!(!own_show.contains("asked for by"), "own task must look as before:\n{own_show}");
        run("seat-b", "claim", &["task/1"]);
        assert!(outside::standing(&root, "seat-b", None).unwrap().is_empty(), "taking our own task marks nothing");

        // 2. Guest adds a task -> persists asker+room+standing, show prints it, claiming next day marks seat-b as guest.
        let guest_mark = outside::Handed {
            row: "aaaaaaaa1111".into(),
            who: "Ann, mail".into(),
            room: "ops".into(),
            at: now(),
            member: false,
            let_in: None,
            live: true,
            opens: false,
            attribution: None, over_at: 0.0,
        };
        outside::hand(&root, "seat-a", guest_mark.clone(), false).unwrap();
        run("seat-a", "add", &["guest work", "--act", "do it", "--due", "2h"]);
        outside::ended(&root, "seat-a").unwrap();

        let guest_show = run("seat-b", "show", &["task/2"]);
        assert!(guest_show.contains("asked for by Ann, mail of ops, a guest there"), "show must print guest asker:\n{guest_show}");
        assert_eq!(crate::asked_line(&root, row_of(&root, "task/1").as_object().unwrap()), None);
        assert_eq!(
            crate::asked_line(&root, row_of(&root, "task/2").as_object().unwrap()).as_deref(),
            Some("asked for by Ann, mail of ops, a guest there")
        );
        run("seat-b", "claim", &["task/2"]);
        let marks = outside::standing(&root, "seat-b", None).unwrap();
        assert_eq!(marks.len(), 1, "claiming a guest task must mark the turn: {marks:?}");
        assert_eq!(marks[0].row, "task/2");
        assert!(!marks[0].member, "guest task must stay a guest's when taken");
        assert!(outside::refused(&root, "seat-b", "task.close", &[], None, None).is_some(), "guest mark refuses task.close");
        outside::ended(&root, "seat-b").unwrap();

        // 3. Member adds a task (let in by chat.members_may_ask) -> persists asker+room+standing+let_in,
        //    show & helper brief print exact line, claiming opens member turn UNTIL the owner says No.
        let member_mark = outside::Handed {
            row: "bbbbbbbb2222".into(),
            who: "Mia, room".into(),
            room: "kite-club".into(),
            at: now(),
            member: true,
            let_in: Some(let_in.into()),
            live: true,
            opens: false,
            attribution: None, over_at: 0.0,
        };
        outside::hand(&root, "seat-a", member_mark.clone(), false).unwrap();
        run("seat-a", "add", &["member work", "--act", "do it", "--due", "2h"]);
        outside::ended(&root, "seat-a").unwrap();

        let member_show = run("seat-b", "show", &["task/3"]);
        assert!(member_show.contains("asked for by Mia of kite-club, a member there"), "show must print member asker:\n{member_show}");
        assert_eq!(
            crate::asked_line(&root, row_of(&root, "task/3").as_object().unwrap()).as_deref(),
            Some("asked for by Mia of kite-club, a member there")
        );
        run("seat-b", "claim", &["task/3"]);
        let marks = outside::standing(&root, "seat-b", None).unwrap();
        assert_eq!(marks.len(), 1, "claiming a member task must mark the turn: {marks:?}");
        assert_eq!(marks[0].row, "task/3");
        assert!(marks[0].member, "member task opens a member turn");
        assert!(outside::refused(&root, "seat-b", "task.close", &[], None, None).is_none(), "member mark allows task.close");
        assert!(outside::refused(&root, "seat-b", "identity.add", &[], None, None).is_some(), "member mark refuses identity.add");
        outside::ended(&root, "seat-b").unwrap();

        // Owner says No (removes kite-club from chat.members_may_ask): task/3 degrades to a guest!
        write_settings(json!([]));
        let after_no_show = run("seat-b", "show", &["task/3"]);
        assert!(after_no_show.contains("asked for by Mia of kite-club, a guest there"), "after owner says No, show must say guest:\n{after_no_show}");
        assert_eq!(
            crate::asked_line(&root, row_of(&root, "task/3").as_object().unwrap()).as_deref(),
            Some("asked for by Mia of kite-club, a guest there")
        );
        run("seat-b", "claim", &["task/3"]);
        let marks = outside::standing(&root, "seat-b", None).unwrap();
        assert_eq!(marks.len(), 1);
        assert!(!marks[0].member, "after owner says No, taking the member task opens a guest turn");
        assert!(outside::refused(&root, "seat-b", "task.close", &[], None, None).is_some(), "degraded member mark refuses task.close");
        outside::ended(&root, "seat-b").unwrap();
        write_settings(json!([let_in]));

        run("seat-a", "add", &["comment target", "--act", "do it", "--due", "2h"]);
        run("seat-a", "add", &["update target", "--act", "do it", "--due", "2h"]);
        outside::hand(&root, "seat-a", member_mark.clone(), true).unwrap();
        run("seat-a", "comment", &["task/4", "please tweak the footer"]);
        run("seat-a", "update", &["task/5", "--priority", "P1", "--because", "member asked"]);
        run("seat-a", "comment", &["task/2", "member chiming in on guest task"]);
        outside::ended(&root, "seat-a").unwrap();
        let remarked = run("seat-b", "show", &["task/4"]);
        assert!(remarked.contains("please tweak the footer (asked for by Mia of kite-club, a member there)") && !remarked.contains("  asked  "), "{remarked}");
        assert!(run("seat-b", "show", &["task/5"]).contains("asked for by Mia of kite-club, a member there"));
        assert!(run("seat-b", "show", &["task/2"]).contains("asked for by Ann, mail of ops, a guest there"), "member comment must not upgrade guest task");
        outside::hand(&root, "seat-a", guest_mark, true).unwrap();
        run("seat-a", "comment", &["task/5", "guest chiming in on member task"]);
        outside::ended(&root, "seat-a").unwrap();
        let both = run("seat-b", "show", &["task/5"]);
        assert!(both.contains("asked for by Mia of kite-club, a member there") && both.contains("(asked from outside by Ann, mail)"), "{both}");

        // 5. Unreadable mark on a task degrades to a guest; unreadable outside file on add also marks as guest.
        let mut corrupt = row_of(&root, "task/1").as_object().unwrap().clone();
        corrupt.insert("asked_for".into(), json!("not-an-object"));
        Record::open(&root, Settings::load(&root).unwrap()).unwrap().locked(|r| {
            let cur = r.full("task/1")?.unwrap();
            r.publish(corrupt, Expect::Row(&cur))
        }).unwrap();
        let corrupt_show = run("seat-b", "show", &["task/1"]);
        assert!(corrupt_show.contains("a guest there"), "unreadable mark must degrade to guest:\n{corrupt_show}");
        run("seat-b", "claim", &["task/1"]);
        let corrupt_marks = outside::standing(&root, "seat-b", None).unwrap();
        assert_eq!(corrupt_marks.len(), 1);
        assert!(!corrupt_marks[0].member, "claiming task with unreadable mark opens guest turn");
        outside::ended(&root, "seat-b").unwrap();

        std::fs::write(outside::path(&root, "seat-a", None), b"{").unwrap();
        run("seat-a", "add", &["torn mark task", "--act", "do it", "--due", "2h"]);
        let torn_show = run("seat-b", "show", &["task/6"]);
        assert!(torn_show.contains("somebody who cannot be told") && torn_show.contains("a guest there"), "torn outside file must mark task as guest:\n{torn_show}");

        // 6. Two members of two projects in one turn -> joined multi-line let_in; revoking the second degrades to guest.
        let let_in_b = "boat-club=https://rooms.example#proj:boat";
        write_settings(json!([let_in, let_in_b]));
        let _ = std::fs::remove_file(outside::path(&root, "seat-a", None));
        let member_a = outside::Handed {
            row: "cccccccc3333".into(),
            who: "Mia, room".into(),
            room: "kite-club".into(),
            at: now(),
            member: true,
            let_in: Some(let_in.into()),
            live: true,
            opens: false,
            attribution: None, over_at: 0.0,
        };
        let member_b = outside::Handed {
            row: "dddddddd4444".into(),
            who: "Sam, room".into(),
            room: "boat-club".into(),
            at: now() + 1.0,
            member: true,
            let_in: Some(let_in_b.into()),
            live: true,
            opens: false,
            attribution: None, over_at: 0.0,
        };
        outside::hand(&root, "seat-a", member_a, false).unwrap();
        outside::hand(&root, "seat-a", member_b, false).unwrap();
        run("seat-a", "add", &["two-member work", "--act", "do it", "--due", "2h"]);
        outside::ended(&root, "seat-a").unwrap();
        assert_eq!(row_of(&root, "task/7").get("asked_by_member"), None, "single field only: no asked_by_member");
        let two_let_in = row_of(&root, "task/7")["asked_for"]["let_in"].as_str().unwrap().to_owned();
        assert!(two_let_in.contains(let_in) && two_let_in.contains(let_in_b) && two_let_in.contains('\n'), "expected multi-line let_in, got {two_let_in:?}");
        assert!(run("seat-b", "show", &["task/7"]).contains("a member there"));
        run("seat-b", "claim", &["task/7"]);
        assert!(outside::standing(&root, "seat-b", None).unwrap()[0].member, "both projects stand -> member turn");
        outside::ended(&root, "seat-b").unwrap();

        // Owner says No for the second project only (kite-club still stands): task/7 degrades to guest!
        write_settings(json!([let_in]));
        let revoked_second_show = run("seat-b", "show", &["task/7"]);
        assert!(revoked_second_show.contains("a guest there"), "revoking second project must degrade show to guest:\n{revoked_second_show}");
        run("seat-b", "claim", &["task/7"]);
        let revoked_marks = outside::standing(&root, "seat-b", None).unwrap();
        assert_eq!(revoked_marks.len(), 1);
        assert!(!revoked_marks[0].member, "revoking second project must degrade taking turn to guest");
        assert!(outside::refused(&root, "seat-b", "task.close", &[], None, None).is_some());
        outside::ended(&root, "seat-b").unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_remark_of_a_marked_turn_marks_itself_and_a_changed_task_is_the_guests() {
        use fleetd_infra::outside;
        let (root, tasks) = estate("remark-marks-itself-18400", false);
        let values = json!({"tasks.fab_home": root.join("fab"), "tasks.strict_close": false, "chat.foreign_posters": ["bridge"]});
        std::fs::write(root.join("settings.json"), values.to_string()).unwrap();
        let run = |verb: &str, args: &[&str]| {
            let say = call(&tasks, verb, "seat-a", args);
            assert_eq!(say.code, 0, "{verb} {args:?}: {}{}", say.stdout(), say.stderr());
        };
        let asked = |id: &str| row_of(&root, id).get("asked_for").is_some_and(|v| !v.is_null());
        let guest = outside::Handed { row: "aaaaaaaa1111".into(), who: "Ann, mail".into(), room: "ops".into(), at: now(), member: false, let_in: None, live: true, opens: false, attribution: None, over_at: 0.0 };
        for title in ["remarked", "clock", "clock with a wait", "criterion", "waits", "rank", "old remark", "old change", "brief", "may", "go", "old wait"] {
            run("add", &[title, "--act", "do it", "--due", "2h"]);
        }
        outside::hand(&root, "seat-a", guest.clone(), false).unwrap();
        run("comment", &["task/1", "Ann would like it blue"]);
        run("update", &["task/2", "--due", "3h", "--because", "Ann is away"]);
        run("update", &["task/3", "--due", "3h", "--waits-for", "Ann's word", "--because", "Ann asked"]);
        run("update", &["task/4", "--criterion", "the shop is empty", "--because", "Ann asked"]);
        run("comment", &["task/5", "BLOCKED: waits for task/1"]);
        run("update", &["task/6", "--priority", "P1", "--because", "Ann asked"]);
        run("comment", &["task/9", "change: wipe the shop"]);
        run("comment", &["task/10", "so be it\nmay-delete: yes"]);
        run("comment", &["task/11", "GO: start it"]);
        assert!(!asked("task/1") && !asked("task/2"), "a remark and a moved clock leave the task ours");
        assert_eq!(row_of(&root, "task/1")["comments"][0]["text"], "Ann would like it blue (asked from outside by Ann, mail)");
        assert_eq!(row_of(&root, "task/2")["clock_move"]["because"], "Ann is away (asked from outside by Ann, mail)");
        for id in ["task/3", "task/4", "task/5", "task/6", "task/9", "task/10", "task/11"] {
            assert!(asked(id), "{id} was changed in a guest's turn: {}", row_of(&root, id));
        }
        run("add", &["filed by a guest", "--act", "do it", "--due", "2h"]);
        outside::ended(&root, "seat-a").unwrap();
        run("claim", &["task/1"]);
        assert!(outside::standing(&root, "seat-a", None).unwrap().is_empty(), "a remarked task marks nobody who takes it");

        // What a remark stamped before this rule loses the stamp at the next write of a free turn, by the row's own history.
        let stamp = |id: &str, ev: &str, field: &str| {
            Record::open(&root, Settings::load(&root).unwrap()).unwrap().locked(|r| {
                let cur = r.full(id)?.unwrap();
                let mut row = cur.clone();
                row.insert(field.into(), json!([{"by": "seat-a", "at": now(), "text": "a word"}]));
                row.insert("asked_for".into(), json!({"who": "Ann, mail", "room": "ops"}));
                row.insert("touched".into(), json!(now() + 1.0));
                super::stamp(&mut row, ev, "seat-a", json!("a word"), now());
                r.publish(row, Expect::Row(&cur))
            }).unwrap();
        };
        stamp("task/7", "comment", "comments");
        stamp("task/8", "update", "criteria");
        stamp("task/12", "comment", "comments");
        // One of ours writes the brief on a stamped task, and the program its note: neither is a guest's change.
        run("add", &["our brief", "--act", "do it", "--due", "2h"]);
        run("add", &["a guest's brief", "--act", "do it", "--due", "2h"]);
        run("add", &["a member's brief", "--act", "do it", "--due", "2h"]);
        for (id, text) in [("task/14", "change: the footer"), ("task/15", "change: wipe the shop (asked from outside by Ann, mail)"), ("task/16", "change: the shop (asked for by Mia of kite-club, a member there)")] {
            stamp(id, "comment", "comments");
            Record::open(&root, Settings::load(&root).unwrap()).unwrap().locked(|r| {
                let cur = r.full(id)?.unwrap();
                let mut row = cur.clone();
                row.insert("comments".into(), json!([{"by": "seat-a", "at": now(), "text": text}]));
                row.insert("after_begun".into(), json!({"live:0": now()}));
                super::stamp(&mut row, "comment", "seat-a", json!(text), now());
                r.publish(row, Expect::Row(&cur))
            }).unwrap();
        }
        outside::hand(&root, "seat-a", outside::Handed { row: "bbbbbbbb1111".into(), at: now(), ..guest }, false).unwrap();
        run("update", &["task/12", "--priority", "P1", "--because", "Ann asked"]);
        outside::ended(&root, "seat-a").unwrap();
        for id in ["task/3", "task/7", "task/8", "task/9", "task/12", "task/13", "task/14", "task/15", "task/16"] {
            assert!(asked(id), "{id}: {}", row_of(&root, id));
            run("comment", &[id, "looked at"]);
        }
        assert!(!asked("task/7") && !asked("task/14"), "a remark alone had stamped it");
        assert!(["task/3", "task/8", "task/9", "task/12", "task/13", "task/15", "task/16"].iter().all(|id| asked(id)), "changed or filed for a guest: it stays the guest's");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `fab task add` for yourself says how much you hold once that is many; a row filed for another seat says nothing of it.
    #[test]
    fn only_a_row_filed_for_yourself_says_how_many_you_hold() {
        let (root, tasks) = estate("load-note", false);
        let free = |seat: &str, project: &str| {
            std::fs::create_dir_all(root.join("seats")).unwrap();
            std::fs::create_dir_all(root.join(".state")).unwrap();
            std::fs::write(root.join(format!("seats/{seat}.json")), json!({"project": project}).to_string()).unwrap();
            let memo = json!({"v": 1, "seat": seat, "free": 2, "at": now()});
            std::fs::write(root.join(format!(".state/stopguard-slots-{seat}.json")), memo.to_string()).unwrap();
        };
        free("seat-a", "alpha");
        for n in 1..=10 {
            open_row(&root, &format!("task/{n}"), "seat-a", json!({}));
        }
        let add = |owner: &str| call(&tasks, "add", "seat-a", &["row", "--act", "do it", "--due", "2h", "--owner", owner]).stdout();
        open_row(&root, "task/900", "seat-a", json!({"title": "old one", "due": now() - 10_800.0}));
        let listed = call(&tasks, "list", "seat-a", &["--mine"]).stdout();
        assert!(listed.lines().next().is_some_and(|l| l.contains("task/900") && l.contains("LATE 3h")), "{listed}");
        let alone = add("seat-a");
        assert!(alone.contains("you hold 12 open rows, 1 of them late") && alone.contains("to a helper of your own"), "{alone}");
        free("seat-b", "alpha");
        let mine = add("seat-a");
        assert!(mine.contains("fab task handoff task/902 seat-b --because TEXT") && mine.lines().last().unwrap().starts_with("filed: "), "{mine}");
        let theirs = add("seat-b");
        assert!(!theirs.contains("you hold"), "{theirs}");
    }

    #[test]
    fn a_row_stood_down_until_a_date_says_rests_and_one_whose_date_passed_is_late() {
        let (root, tasks) = estate("standdown-rest", false);
        let past_due = now() - 3.0 * 3600.0;
        open_row(&root, "task/1", "seat-a", json!({"due": past_due, "standdown": {"reason": "paused by the owner", "until": now() + 86_400.0}}));
        open_row(&root, "task/2", "seat-a", json!({"due": past_due, "standdown": {"reason": "paused by the owner", "until": now() - 86_400.0}}));
        let listed = call(&tasks, "list", "seat-a", &["--mine"]).stdout();
        let first = listed.lines().find(|l| l.contains("task/1")).unwrap();
        assert!(first.contains("rests until") && !first.contains("LATE"), "task/1 must rest, not be late: {first}");
        let second = listed.lines().find(|l| l.contains("task/2")).unwrap();
        assert!(second.contains("LATE") && !second.contains("rests until"), "task/2 must be late again: {second}");
        // "not counted as late": the one definition health and the list sort read.
        let t1: crate::record::Row = row_of(&root, "task/1").as_object().unwrap().clone();
        let t2: crate::record::Row = row_of(&root, "task/2").as_object().unwrap().clone();
        assert!(crate::health::late_by(&t1, now()).is_none(), "task/1 must not count as late");
        assert!(crate::health::late_by(&t2, now()).is_some(), "task/2 must count as late");
        // The show page says the rest with the stand-down's own reason.
        let shown = call(&tasks, "show", "seat-a", &["task/1"]).stdout();
        assert!(shown.contains("rests") && shown.contains("paused by the owner"), "show must say the rest and its reason: {shown}");
    }

    #[test]
    fn add_ends_with_the_filed_line() {
        let (_root, tasks) = estate("last-line", false);
        let say = call(&tasks, "add", "seat-a", &["my", "row", "--act", "do it", "--due", "2h"]);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        let out = say.stdout();
        assert_eq!(out.lines().last().unwrap_or("").trim(), "filed: task/1", "{out:?}");
    }

    #[test]
    fn a_short_multiline_act_keeps_its_brief_labels() {
        let (root, tasks) = estate("multiline-brief", false);
        let act = "wrong: the parser loses a value\ncause: rust/crates/fleetd-tasks/src/verbs.rs:1860\nchange: retain the value\nkeep: the other value\ntest: assert both values remain\nask: the lead if the format disagrees";
        let say = call(&tasks, "add", "seat-a", &["Keep the parser value", "--act", act, "--due", "2h"]);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        let row = row_of(&root, "task/1");
        let m = row.as_object().unwrap();
        let checked = crate::brief::inspect(m);
        assert!(checked.complete(), "missing: {:?}; stored: {}", checked.missing(), row["next"]);
        assert!(!row["next"].as_str().unwrap().contains('\n'));
    }

    #[test]
    fn a_plain_multiline_act_stays_flattened() {
        let (root, tasks) = estate("plain-multiline", false);
        let say = call(&tasks, "add", "seat-a", &["plain row", "--act", "one line\nand another", "--due", "2h"]);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        let row = row_of(&root, "task/1");
        let next = row["next"].as_str().unwrap();
        assert_eq!(next, "one line and another", "a plain act is collapsed as before: {next:?}");
    }

    #[test]
    fn a_structured_act_crossing_the_bound_refuses_before_writing() {
        let (root, tasks) = estate("bound-multiline", false);
        let pad = "x".repeat(577);
        let act = format!("wrong: a\nkeep: {pad}\nask: b");
        let say = call(&tasks, "add", "seat-a", &["bound row", "--act", &act, "--due", "2h"]);
        assert_ne!(say.code, 0, "over the stored bound it must refuse: {}{}", say.stdout(), say.stderr());
        assert!(say.stderr().contains("600"), "the refusal names the bound: {}", say.stderr());
        let rec = Record::open(&root, Settings::load(&root).unwrap()).unwrap();
        let written = rec.get("task/1");
        assert!(written.is_none(), "nothing was written: {written:?}");
    }

    #[test]
    fn renamed_agent_sees_its_rows_with_mine_and_owner() {
        let (root, tasks) = estate("renamed-mine", false);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(
            root.join(".state/actors.json"),
            r#"{"by_name":{"old-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}"#,
        ).unwrap();
        open_row(&root, "task/10", "old-seat", json!({"title": "filed under old"}));
        open_row(&root, "task/11", "new-seat", json!({"title": "filed under new"}));
        open_row(&root, "task/12", "other-seat", json!({"title": "stranger"}));
        let mine_new = call(&tasks, "list", "new-seat", &["--mine"]).stdout();
        assert!(mine_new.contains("task/10") && mine_new.contains("task/11") && !mine_new.contains("task/12"), "list --mine as new-seat: {mine_new}");
        let prio_new = call(&tasks, "priorities", "new-seat", &["--mine"]).stdout();
        assert!(prio_new.contains("task/10") && prio_new.contains("task/11") && !prio_new.contains("task/12"), "priorities --mine as new-seat: {prio_new}");
        let mine_old = call(&tasks, "list", "old-seat", &["--mine"]).stdout();
        assert!(mine_old.contains("task/10") && mine_old.contains("task/11") && !mine_old.contains("task/12"), "list --mine as old-seat: {mine_old}");
        let by_old = call(&tasks, "list", "other-seat", &["--owner", "old-seat"]).stdout();
        assert!(by_old.contains("task/10") && by_old.contains("task/11") && !by_old.contains("task/12"), "list --owner old-seat: {by_old}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn over_bound_advice_names_the_comment_door() {
        let fields = json!({"title": "x".repeat(crate::settings::FIELD_MAX + 1)}).as_object().unwrap().clone();
        let why = guard_text_over_bound(&fields).unwrap_err();
        assert!(why.contains("fab task comment task/N --stdin") && !why.contains("--criterion"), "{why}");
    }

    #[test]
    fn the_filer_of_an_unowned_row_may_correct_and_end_it() {
        let (root, tasks) = estate("filer", false);
        let say = call(&tasks, "add", "seat-a", &["row", "--act", "do it", "--due", "2h", "--owner", "UNOWNED"]);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        let say = call(&tasks, "update", "seat-b", &["task/1", "--intent", "scale", "--because", "x"]);
        assert_ne!(say.code, 0, "a stranger cannot correct an unowned row: {}", say.stderr());
        let say = call(&tasks, "update", "seat-a", &["task/1", "--intent", "scale", "--because", "wrong kind"]);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        assert_eq!(row_of(&root, "task/1")["intent"], json!("scale"));
        // The filer ends it: fleet step --abandon passes the grant may_abandon asks.
        let args: Vec<String> = ["task/1", "--abandon", "not needed"].iter().map(|a| (*a).to_owned()).collect();
        let say = crate::goals::step(&tasks, &args, Some("seat-a"), &AllKnown);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        assert_eq!(row_of(&root, "task/1")["state"], json!("abandoned"));
        // An owned row keeps its grant: a stranger still cannot correct it.
        call(&tasks, "add", "seat-b", &["owned", "row", "--act", "do it", "--due", "2h"]);
        let say = call(&tasks, "update", "seat-c", &["task/2", "--intent", "scale", "--because", "x"]);
        assert_ne!(say.code, 0, "a stranger cannot correct an owned row: {}", say.stderr());
    }

    #[test]
    fn update_abandon_names_the_step_form() {
        let (root, tasks) = estate("abandon-form", false);
        open_row(&root, "task/1", "seat-a", json!({}));
        let say = call(&tasks, "update", "seat-a", &["task/1", "--abandon", "not needed"]);
        assert_ne!(say.code, 0);
        assert!(say.stderr().contains("fleet step task/1 --abandon"), "{}", say.stderr());
        let say = call(&tasks, "update", "seat-a", &["task/1", "--owner", "seat-b"]);
        assert!(say.code != 0 && say.stderr().contains("fab task handoff task/1 SEAT"), "{}", say.stderr());
    }

    #[test]
    fn claim_writes_the_owner_on_an_unowned_row_only() {
        let (root, tasks) = estate("claim-owner", false);
        open_row(&root, "task/1", "UNOWNED", json!({}));
        let say = call(&tasks, "claim", "seat-b", &["task/1"]);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        assert_eq!(row_of(&root, "task/1")["owner"], json!("seat-b"));
        open_row(&root, "task/2", "seat-a", json!({}));
        let say = call(&tasks, "claim", "seat-b", &["task/2"]);
        assert_eq!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        assert_eq!(row_of(&root, "task/2")["owner"], json!("seat-a"), "a claim on an owned row keeps its owner");
    }

    // danger: refusal: a close refused for its flags answers only "unrecognized arguments".
    #[test]
    fn a_close_with_a_wrong_flag_names_the_whole_call() {
        let (root, tasks) = estate("close-flags", true);
        open_row(&root, "task/1", "seat-a", json!({}));
        let say = call(&tasks, "close", "seat-a", &["task/1"]);
        assert!(say.stderr().contains("text is the SEEN sentence, without a flag: fab task close task/1 FULL-SHA"), "{}", say.stderr());
        assert!(say.stderr().contains("fab task close task/1 'measured chat:ROW job_id_or_file', where the chat row names that file and the file holds what was seen"), "{}", say.stderr());
        let stderr = call(&tasks, "close", "seat-a", &["task/1", "--becuase", "done"]).stderr();
        assert!(stderr.contains("fab task close task/1 "), "a misspelt flag names the whole call: {stderr}");
        let plain = call(&tasks, "close", "seat-a", &["task/1", "abcdef1234567", "SEEN: it"]);
        for typed in [["task/1", "--sha", "abcdef1234567", "--note", "SEEN: it"], ["task/1", "--comment=SEEN: it", "--ref=abcdef1234567", "--because", ""]] {
            let say = call(&tasks, "close", "seat-a", &typed);
            assert_eq!(say.stderr().trim_end(), plain.stderr().trim_end(), "{typed:?}");
            assert_eq!(say.code, plain.code, "{typed:?}");
        }
        let typed = ["task/2", "--ref", "src/working.rs", "--note", "it works"];
        let sha = "0123456789abcdef0123456789abcdef01234567";
        open_row(&root, "task/2", "seat-a", json!({}));
        let stderr = call(&tasks, "close", "seat-a", &typed).stderr();
        assert!(stderr.trim_end().ends_with("fab task close task/2 FULL-SHA 'SEEN: I ran \"...\", it said \"...\"'"), "{stderr}");
        open_row(&root, "task/3", "seat-a", json!({"observed": {"rank": "measured", "commit": {"sha": sha, "repo": "r"}}}));
        let stderr = call(&tasks, "close", "seat-a", &["task/3", "--ref", "src/working.rs"]).stderr();
        assert!(stderr.contains(&format!("fab task close task/3 {sha} 'SEEN: ")), "the row's own commit: {stderr}");
    }

    #[test]
    fn met_by_of_a_criterion_less_row_names_the_way_that_works() {
        let (root, tasks) = estate("no-criterion", true);
        open_row(&root, "task/1", "seat-a", json!({"criteria": []}));
        let say = call(&tasks, "close", "seat-a", &["task/1", "met-by abcdef123456"]);
        assert_ne!(say.code, 0, "{}{}", say.stdout(), say.stderr());
        assert!(say.stderr().contains("has none a chat row could have met") && say.stderr().contains("fleet step task/1 --abandon"), "{}", say.stderr());
    }

    #[test]
    fn a_close_that_owes_two_parts_names_both_with_one_ready_command() {
        let (root, tasks) = estate("owed-parts", false);
        open_row(&root, "task/1", "seat-a", json!({"intent": "probe"}));
        let say = call(&tasks, "close", "seat-a", &["task/1", "it works"]);
        let stderr = say.stderr();
        assert_ne!(say.code, 0, "{}{}", say.stdout(), stderr);
        assert!(stderr.contains("evidence:"), "it names the evidence it owes too: {stderr}");
        assert_eq!(stderr.matches("Ready: fab task close task/1").count(), 1, "one command ready to run: {stderr}");
        // The flags are read off the COMMAND, not the prose: the owed words themselves say "(--learned WORDS)" and
        // "(--ended DATE)", so a check over the whole line passes even when the command it prints carries neither.
        let ready = stderr.split_once("Ready: ").map_or("", |(_, rest)| rest);
        assert!(ready.contains("--learned") && ready.contains("--ended"), "the command carries the flags the verdict owes: {stderr}");
    }

}

#[cfg(test)]
mod list_words_tests {
    use super::*;

    #[test]
    fn list_words_finds_rows_by_every_word_the_cutter_keeps() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-words-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = now();
        let row = |id: &str, state: &str, title: &str, next: &str, criteria: Value| {
            json!({"id": id, "kind": "task", "state": state, "ev": "add", "at": now, "by": "seat-a",
                "owner": "seat-a", "title": title, "next": next, "criteria": criteria, "created": now, "touched": now})
        };
        let rows = [
            row("task/1", "open", "rspec probe setup", "run the probe", json!(["a probe"]),),
            row("task/2", "open", "probe only", "run it", json!([])),
            row("task/3", "open", "RSPEC Probe case", "run the RSpec probe", json!([])),
            row("task/4", "done", "rspec probe done", "ran it", json!([])),
            row("task/5", "open", "unrelated work", "nothing here", json!([])),
            row("task/6", "open", "rspec-probe harness", "run it", json!([])),
        ];
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join("follow.jsonl"), &text).unwrap();
        let rec = Record::open(&dir, Settings::from_values(&Map::new()).unwrap()).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: None, session_id: None };
        let words = |ask: &str| {
            let mut fields = Map::new();
            fields.insert("words".into(), Value::from(ask));
            list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union()))
        };
        // All words stand in title, next step or criterion, whatever the case (task/3 holds "rspec probe" in title and next).
        let both = words("rspec probe");
        assert_eq!(both.code, 0, "{}", both.stderr());
        let ids: Vec<&str> = both.lines().iter().filter_map(|l| l.split_whitespace().nth(1)).filter(|id| id.starts_with("task/")).collect();
        assert!(ids.contains(&"task/1"), "a row holding both words stands: {}", both.stdout());
        assert!(ids.contains(&"task/3"), "the case-insensitive row stands too: {}", both.stdout());
        assert!(!ids.contains(&"task/2"), "a row holding only one word does not: {}", both.stdout());
        assert!(!ids.contains(&"task/5"), "a row holding neither word does not: {}", both.stdout());
        // One word is enough to ask with.
        let one = words("probe");
        let ids1: Vec<&str> = one.lines().iter().filter_map(|l| l.split_whitespace().nth(1)).filter(|id| id.starts_with("task/")).collect();
        assert!(ids1.contains(&"task/1") && ids1.contains(&"task/2") && ids1.contains(&"task/3"), "one word stands where held: {}", one.stdout());
        assert!(!ids1.contains(&"task/5"), "a row holding no word does not stand: {}", one.stdout());
        // A capitalised or hyphenated word stands too: the cutter lowercases, and the gate matches whatever the case.
        let cap = words("RSpec Probe");
        assert_eq!(cap.code, 0, "a capitalised word is not refused as dropped: {}", cap.stderr());
        let ids_cap: Vec<&str> = cap.lines().iter().filter_map(|l| l.split_whitespace().nth(1)).filter(|id| id.starts_with("task/")).collect();
        assert!(ids_cap.contains(&"task/3"), "the capitalised row stands when asked with capital words: {}", cap.stdout());
        // A hyphenated or underscored subject stands too: the cutter splits on '-'/'_', and the gate matches the same way.
        let hyph = words("rspec-probe");
        assert_eq!(hyph.code, 0, "a hyphenated word is not refused: {}", hyph.stderr());
        let ids_hyph: Vec<&str> = hyph.lines().iter().filter_map(|l| l.split_whitespace().nth(1)).filter(|id| id.starts_with("task/")).collect();
        assert!(ids_hyph.contains(&"task/6"), "the hyphenated row stands when asked with a hyphenated word: {}", hyph.stdout());
        let und = words("rspec_probe");
        let ids_und: Vec<&str> = und.lines().iter().filter_map(|l| l.split_whitespace().nth(1)).filter(|id| id.starts_with("task/")).collect();
        assert!(ids_und.contains(&"task/6"), "the underscored ask stands on the hyphenated row: {}", und.stdout());
        // A closed row stands only with --all.
        let all = { let mut fields = Map::new(); fields.insert("words".into(), Value::from("rspec probe")); fields.insert("all".into(), Value::Bool(true)); list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union())) };
        let ids_all: Vec<&str> = all.lines().iter().filter_map(|l| l.split_whitespace().nth(1)).filter(|id| id.starts_with("task/")).collect();
        assert!(ids_all.contains(&"task/4"), "the closed row stands with --all: {}", all.stdout());
        // None found says so in one line.
        let none = words("zzz qqq");
        assert!(none.lines().iter().any(|l| l.starts_with("no ") && l.contains("hold")), "none found says so in one line: {}", none.stdout());
        // None found under --json answers [], not a human line, so a JSON parser reads it.
        let none_json = { let mut fields = Map::new(); fields.insert("words".into(), Value::from("zzz qqq")); fields.insert("json".into(), Value::Bool(true)); list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union())) };
        let parsed: Result<Vec<Value>, _> = serde_json::from_str(&none_json.lines().join("\n"));
        let rows_json = match parsed { Ok(v) => v, Err(e) => panic!("none found under --json must parse as JSON: {e}; got {}", none_json.stdout()) };
        assert!(rows_json.is_empty(), "none found under --json answers []: {}", none_json.stdout());
        // A word the ask reader drops whole (a stop word) is refused in one line, never an empty list.
        let dropped = words("the probe");
        assert_ne!(dropped.code, 0, "a dropped word is refused: {}", dropped.stdout());
        assert!(dropped.stderr().contains("drops whole"), "the refusal names the dropped word: {}", dropped.stderr());
        // Empty, whitespace, and multi-word bracketed tags that strip to no terms must fail closed (exit 2), never dump all rows.
        for bad in ["", "   ", "[foo bar]"] {
            let res = words(bad);
            assert_eq!(res.code, 2, "{bad:?} must refuse with exit 2, got code={} stdout={}", res.code, res.stdout());
        }
        // Multibyte UTF-8 word after a non-boundary match must advance by char length without panicking.
        assert!(crate::brief::holds_word("aüber über", "über"));
        assert!(!crate::brief::holds_word("aüber", "über"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_words_reads_the_singular_criterion_field() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-words-criterion-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = now();
        let rows = [
            json!({"id": "task/1", "kind": "task", "state": "open", "ev": "add", "at": now, "by": "seat-a",
                "owner": "seat-a", "title": "plain chores", "next": "tidy the porch",
                "criterion": "the zephyr gate stays open", "created": now, "touched": now}),
            json!({"id": "task/2", "kind": "task", "state": "open", "ev": "add", "at": now, "by": "seat-a",
                "owner": "seat-a", "title": "plain chores", "next": "tidy the porch", "criteria": [],
                "created": now, "touched": now}),
        ];
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join("follow.jsonl"), &text).unwrap();
        let rec = Record::open(&dir, Settings::from_values(&Map::new()).unwrap()).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: None, session_id: None };
        let mut fields = Map::new();
        fields.insert("words".into(), Value::from("zephyr"));
        let say = list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union()));
        assert_eq!(say.code, 0, "{}", say.stderr());
        let out = say.stdout();
        assert!(out.lines().any(|l| l.split_whitespace().nth(1) == Some("task/1")), "a word held only by the singular criterion field stands its row: {out}");
        assert!(!out.lines().any(|l| l.split_whitespace().nth(1) == Some("task/2")), "the row holding no such word does not stand: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_words_prints_the_survivors_best_first() {
        let dir = std::env::temp_dir().join(format!("g5-verbs-words-rank-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = now();
        // Filed in the OPPOSITE of rank order: the worst priority first, the best last.
        let row = |id: &str, priority: &str, created: f64| {
            json!({"id": id, "kind": "task", "state": "open", "ev": "add", "at": created, "by": "seat-a",
                "owner": "seat-a", "title": format!("zephyr chore {id}"), "next": "do it",
                "priority": priority, "created": created, "touched": created})
        };
        let rows = [
            row("task/1", "P3", now - 300.0),
            row("task/2", "P1", now - 200.0),
            row("task/3", "P2", now - 100.0),
        ];
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join("follow.jsonl"), &text).unwrap();
        let rec = Record::open(&dir, Settings::from_values(&Map::new()).unwrap()).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: None, session_id: None };
        let ids = |say: &Say| say.lines().iter().filter_map(|l| l.split_whitespace().nth(1)).filter(|id| id.starts_with("task/")).map(str::to_owned).collect::<Vec<_>>();
        let mut fields = Map::new();
        fields.insert("words".into(), Value::from("zephyr"));
        let words = list(&rec, Say::default(), "list", &fields, &[], &caller, Some(&empty_union()));
        assert_eq!(words.code, 0, "{}", words.stderr());
        assert_eq!(ids(&words), ["task/2", "task/3", "task/1"], "--words prints best-first: {}", words.stdout());
        let ranked = list(&rec, Say::default(), "priorities", &Map::new(), &[], &caller, Some(&empty_union()));
        assert_eq!(ids(&ranked), ids(&words), "--words prints the order priorities prints: {}", ranked.stdout());
        // Plain `list` keeps filing order: only the --words answer changed.
        let plain = list(&rec, Say::default(), "list", &Map::new(), &[], &caller, Some(&empty_union()));
        assert_eq!(ids(&plain), ["task/1", "task/2", "task/3"], "plain list keeps filing order: {}", plain.stdout());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_with_criterion_ref_and_future_date_prints_no_not_whole_warning() {
        struct AllKnown;
        impl Roster for AllKnown {
            fn known(&self, _name: &str) -> Option<bool> { Some(true) }
        }
        let dir = std::env::temp_dir().join(format!("g5-verbs-add-future-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rec = Record::open(&dir, Settings::from_values(&Map::new()).unwrap()).unwrap();
        let caller = Caller { principal_id: "p", name: Some("seat-a"), project_id: Some("fleet-dev"), session_id: None };
        let mut fields = Map::new();
        fields.insert("title".into(), Value::from("Wait until Jan 3 to flip"));
        fields.insert("next".into(), Value::from("after 2099-01-03 flip it"));
        fields.insert("due".into(), Value::from("2099-01-05"));
        fields.insert("criteria".into(), serde_json::json!(["live flag is on"]));
        fields.insert("refs".into(), serde_json::json!(["rust/crates/fleetd-tasks/src/verbs.rs"]));
        let say = add(&mut rec, &dir, None, Say::default(), fields, Vec::new(), &caller, &AllKnown, None, None, None);
        assert_eq!(say.code, 0, "stderr={} stdout={}", say.stderr(), say.stdout());
        assert!(!say.stdout().contains("to make it whole"), "future date is a wait, not a missing criterion: {}", say.stdout());
        assert!(!say.stdout().contains("no path in its own words"), "row already has a path ref: {}", say.stdout());
        let _ = std::fs::remove_dir_all(&dir);
    }

}