//! Not built yet, each refused by name rather than ignored: reading the routed union (crate::union) from
//! `list --evidence` and `--force` (the override door). `--affects` admits through `fleetd_seats::restlive::admit`
//! over `HomeAuthority`, and a close or observation that cites a commit is proven by crate::commitproof before the write.

pub(crate) mod close;
pub(crate) mod selfclose;

use crate::argv::{self, task_usage, Opt, COMMENT_FORM, TASK_FLAGS};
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
use crate::resident::offer::Rules;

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
    pub(crate) gave: Option<(String, String)>,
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
    let mut say = t.with_record(|record| {
        record.refresh()?;
        Ok(match verb {
            "show" | "list" | "priorities" | "history" | "add" => {
                cmd_task(record, t.root(), domain.as_ref(), say, verb, args, caller, roster, union.as_ref(), cwd, helper)
            }
            "place" => crate::places::command(record, t.root(), say, args, caller)?,
            "burn" => crate::burn::command(record, say, args, union.as_ref()),
            _ => crate::report::command(t, record, say, args, caller, roster, union.as_ref()),
        })
    })
    .map_err(TaskError::Unavailable)?;
    if let Some(by) = caller.name {
        after_add(t, &mut say, by, union.as_ref());
    }
    Ok(say)
}

/// The lines a new row's answer gets once the record is free: what its new owner can do now, or, where the filer kept
/// it, how much the filer holds.
pub(crate) fn after_add(t: &Tasks, say: &mut Say, by: &str, union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>) {
    let Some((to, id)) = say.gave.take() else { return };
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
        "show" => &["json", "project", "ledger", "comments", "limit", "repo", "all"],
        "list" => &["json", "all", "owner", "mine", "project", "all_projects", "evidence", "comments", "limit", "moved", "since"],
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
        "show" => show(record, say, &fields, &words, union, &asker),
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

// ---- reads ----------------------------------------------------------------------------------------------------

fn show(
    record: &Record, mut say: Say, fields: &Map<String, Value>, words: &[String],
    union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>, asker: &Asker,
) -> Say {
    let rid = match resolve_single_id(record, "show", words, ". Nothing was read", asker) {
        Ok(rid) => rid,
        Err(msg) => return say.fail(2, &msg),
    };
    let want = flag(fields, "ledger");
    if let Some(other) = want.filter(|w| !matches!(*w, "native" | "union")) {
        return say.fail(2, &format!("fab task show: --ledger {} is not a ledger this verb reads; it answers from two — `native` (the clock record `fleet step` writes) or `union` (the routed task fold the ledger gate counts)\n{}", repr(other), task_usage()));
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
        let way_on = match want {
            Some("union") if native.is_some() => format!("It stands in the native record: fab task show {rid} --ledger native"),
            Some("native") if legacy.is_some() => format!("It stands in the routed task union: fab task show {rid} --ledger union"),
            _ => format!("A task enters the native record with `fleet step {rid} --act TEXT --due WHEN`; `fab task list` shows what is open"),
        };
        return say.fail(1, &format!("fab task show: no record {rid} in {looked}. {way_on}"));
    };
    // Rehydrate cold-slimmed closed rows on demand so `fab task show` (text and --json) prints note, closed_reason, and comments whole.
    let rehydrated = if is_legacy {
        match union {
            Some(Ok(rows)) => match rows.full(&rid) {
                Ok(full) => full,
                Err(why) => return say.fail(2, &format!("fab task show: routed task union UNKNOWN: {why}")),
            },
            _ => None,
        }
    } else {
        match record.full(&rid) {
            Ok(full) => full,
            Err(why) => return say.fail(2, &format!("fab task show: native task record UNKNOWN: {why}")),
        }
    };
    let rec = rehydrated.as_ref().unwrap_or(rec);
    if switch(fields, "json") {
        let mut shown = if is_legacy { rec.clone() } else { shown_row(record, rec, now()) };
        if shown.get("comment_archives").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
            shown.insert("comment_archives_read_with".into(), Value::from(format!("fab task history {rid} --json")));
        }
        emit_json(&mut say, fleetd_infra::json::encode(&shown));
    } else if is_legacy {
        say.out(&format!("{} [{}] {} (routed task union)", s(rec, "id"), s(rec, "status"), label(rec)));
        for key in ["owner", "priority", "project", "next", "note", "closed_reason"] {
            let value = s(rec, key);
            if !value.is_empty() { say.out(&format!("  {key:<13} {value}")); }
        }
    } else {
        let comment_limit = if switch(fields, "comments") || switch(fields, "all") {
            match flag(fields, "limit") {
                Some(v) => v.trim().parse::<usize>().ok().map(CommentView::Cut),
                None => Some(CommentView::All),
            }
        } else {
            None
        };
        for line in show_lines_cut(record, rec, comment_limit) { say.out(&line); }
    }
    if !switch(fields, "json") {
        let routed = union.and_then(|u| u.as_ref().ok()).map(std::sync::Arc::as_ref);
        let freed_at = f(rec, "after_freed");
        let waits: Vec<String> = after::items_of(rec).into_iter()
            .map(|item| {
                let state = after::state_of(item, s(rec, "after_repo"), &|id| after::row_in(record, routed, id));
                if freed_at.is_some() && item.starts_with("live:") && state == "not live yet" {
                    item.to_owned()
                } else {
                    format!("{item} ({state})")
                }
            })
            .collect();
        if !waits.is_empty() {
            match freed_at {
                Some(at) => say.out(&format!("  waited for {}; free since {}", waits.join(", "), iso(at))),
                None => say.out(&format!("  waits for {}", waits.join(", "))),
            }
        }
        if let Some(p) = obj(rec, "close_proposal") {
            say.out(&format!("  not closed: {} proposed {}; another expert of the project confirms with the same evidence", s(p, "by"), s(p, "reason")));
        }
    }
    say
}

fn history(record: &Record, mut say: Say, fields: &Map<String, Value>, words: &[String], asker: &Asker) -> Say {
    let rid = match resolve_single_id(record, "history", words, "", asker) {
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

fn rank(row: &Row, now: f64) -> (usize, f64, f64, &str) {
    let at = row.get("priority").and_then(Value::as_str).and_then(|p| PRIORITIES.iter().position(|r| *r == p));
    let clock = if crate::resident::offer::is_waiting(row, now).is_some() {
        crate::resident::offer::wait_end(row, now).unwrap_or(f64::INFINITY)
    } else {
        deadline(row).map_or(f64::INFINITY, |d| d.0)
    };
    (
        at.unwrap_or(PRIORITIES.len()),
        clock,
        // A routed row says when it was filed in its numeric `ts`.
        row.get("created").and_then(Value::as_f64).or_else(|| row.get("ts").and_then(Value::as_f64)).unwrap_or(0.0),
        s(row, "id"),
    )
}

pub fn tagged_project(row: &Row) -> Option<&str> {
    [s(row, "about"), s(row, "project")]
        .into_iter()
        .find(|p| !p.is_empty())
}

/// The rows a list shows, each with whether it is a native record: `keep`'s native rows (open ones, or all), then `keep`'s
/// routed ones. One line an id: a closed native record a routed row stands over is that row's.
/// native-only: the native half of the union, read with `legacy::routed` beside it
pub(crate) fn listed<'a>(record: &'a Record, fold: &'a crate::union::Rows, all: bool, keep: impl Fn(&'a Row) -> bool) -> Vec<(&'a Row, bool)> {
    let native = record.items(all).into_iter()
        .filter(|r| keep(r) && legacy::pick(Some(*r), fold.get(s(r, "id"))) == Home::Native)
        .map(|row| (row, true));
    let routed: Vec<(&str, &Row)> = if all { legacy::routed(fold, record).collect() } else { legacy::routed_open(fold, record).collect() };
    native.chain(routed.into_iter().map(|(_, row)| row).filter(|row| keep(row)).map(|row| (row, false))).collect()
}

fn list(
    record: &Record, mut say: Say, verb: &str, fields: &Map<String, Value>, words: &[String], caller: &Caller,
    union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>,
) -> Say {
    if let Some(word) = words.first() {
        return say.fail(2, &format!("fab task {verb}: unexpected {}\n{}", repr(word), task_usage()));
    }
    if fields.contains_key("since") {
        return say.fail(2, &format!("fab task {verb}: --since goes with fab task list --mine --moved"));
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
    // A row keeps the project's word of its day: it is asked for, and named to whoever reads the JSON, by the name of today.
    let today = Today::of(record.root());
    let of = |r| tagged_project(r).map(|p| today.name(p));
    let project = project.filter(|_| !switch(fields, "all_projects")).map(|p| today.name(p));
    let all = switch(fields, "all");
    // The fold's rows that speak for their id (`legacy::routed`, the one rule every reader of both records asks), narrowed by
    // the same owner and project. The owner filter applies only after that, so a handoff's old owner cannot rediscover the
    // row through its obsolete union copy.
    let fold = match union {
        Some(Ok(rows)) => &**rows,
        Some(Err(why)) => return say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}")),
        None => return say.fail(2, &format!("fab task {verb}: this record is not bound to a task fold, so the union tail is UNKNOWN, not absent")),
    };
    let front = record.root().join("fleetd-front");
    let seats = fleetd_seats::record::SameSeats::new(record.root(), &front);
    let matches_owner = |row: &Row, o: &str| seats.same(s(row, "owner"), o);
    let mut rows = listed(record, fold, all, |row| owner.is_none_or(|o| matches_owner(row, o)) && project.is_none_or(|p| of(row) == Some(p)));
    let now = now();
    if verb == "priorities" {
        rows.sort_by(|(a, _), (b, _)| rank(a, now).partial_cmp(&rank(b, now)).unwrap_or(std::cmp::Ordering::Equal));
    } else if switch(fields, "mine") {
        // Your late rows stand first, the longest late on top; the rest keep their order.
        rows.sort_by(|(a, _), (b, _)| crate::health::late_by(b, now).partial_cmp(&crate::health::late_by(a, now)).unwrap_or(std::cmp::Ordering::Equal));
    }
    if !all {
        let shown: std::collections::BTreeSet<&str> = rows.iter().map(|(r, _)| s(r, "id")).collect();
        let native_hidden = record.items_where(closed).into_iter()
            .filter(|r| owner.is_none_or(|o| matches_owner(r, o)) && project.is_none_or(|p| of(r) == Some(p)))
            .filter(|r| legacy::pick(Some(r), fold.get(s(r, "id"))) == Home::Native && !shown.contains(s(r, "id")))
            .count();
        let routed_hidden = legacy::routed(fold, record)
            .filter(|(id, row)| !shown.contains(id) && owner.is_none_or(|o| matches_owner(row, o)) && project.is_none_or(|p| of(row) == Some(p)))
            .count();
        let left = native_hidden + routed_hidden;
        if left > 0 {
            say.err(&format!("{left} finished rows left out; --all shows them"));
        }
    }
    if let Some(word) = flag(fields, "limit") {
        let Ok(limit) = word.trim().parse::<usize>() else { return say.fail(2, &format!("fab task {verb}: --limit takes a whole number, not {word}")) };
        if rows.len() > limit {
            say.err(&format!("{} more row(s) not printed (--limit {limit})", rows.len() - limit));
            rows.truncate(limit);
        }
    }
    if switch(fields, "json") {
        let mut shown = Vec::with_capacity(rows.len());
        if all {
            let native_cold: Vec<(usize, &str)> = rows
                .iter()
                .enumerate()
                .filter(|&(_, &(r, native))| native && record.is_cold(s(r, "id")))
                .map(|(i, &(r, _))| (i, s(r, "id")))
                .collect();
            let routed_all: Vec<(usize, &str)> = rows
                .iter()
                .enumerate()
                .filter(|&(_, &(_, native))| !native)
                .map(|(i, &(r, _))| (i, s(r, "id")))
                .collect();
            let native_ids: Vec<&str> = native_cold.iter().map(|&(_, id)| id).collect();
            let native_full = match record.full_batch(&native_ids) {
                Ok(v) => v,
                Err(why) => return say.fail(2, &format!("fab task {verb}: native task record UNKNOWN: {why}")),
            };
            let routed_ids: Vec<&str> = routed_all.iter().map(|&(_, id)| id).collect();
            let routed_full = match fold.full_batch(&routed_ids) {
                Ok(v) => v,
                Err(why) => return say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}")),
            };
            let mut ni = 0usize;
            let mut ri = 0usize;
            for (idx, &(r, native)) in rows.iter().enumerate() {
                if native {
                    if native_cold.get(ni).is_some_and(|&(k, _)| k == idx) {
                        match &native_full[ni] {
                            Some(full) => shown.push(shown_row(record, full, now)),
                            None => shown.push(shown_row(record, r, now)),
                        }
                        ni += 1;
                    } else {
                        shown.push(shown_row(record, r, now));
                    }
                } else {
                    match &routed_full[ri] {
                        Some(full) => shown.push(full.clone()),
                        None => shown.push(r.clone()),
                    }
                    ri += 1;
                }
            }
        } else {
            for &(r, native) in &rows {
                if native {
                    shown.push(shown_row(record, r, now));
                } else {
                    shown.push(r.clone());
                }
            }
        }
        shown.iter_mut().for_each(|row| today.row(row));
        if verb == "list" && !switch(fields, "comments") {
            let mut left = 0;
            for (row, &(r, native)) in shown.iter_mut().zip(&rows) {
                let ended = if native { closed(r) } else { !legacy::open(r) };
                let held = row.get("comments").and_then(Value::as_array).map_or(0, Vec::len);
                if ended && held > 0 {
                    row.remove("comments");
                    row.insert("comments_left_out".into(), Value::from(held));
                    left += 1;
                }
            }
            if left > 0 {
                say.err(&format!("the comments of {left} finished rows left out (comments_left_out counts them); --comments puts them in, `fab task show ID --comments` reads one row's"));
            }
        }
        emit_json(&mut say, fleetd_infra::json::encode(&shown));
        return say;
    }
    if rows.is_empty() {
        let open = if all { "" } else { "open " };
        let whose = owner.map(|o| format!(" owned by {o}")).unwrap_or_default();
        say.out(&format!("no {open}records{whose}. {FIRST_RECORD}"));
        return say;
    }
    let marks = landed_marks(record, rows.iter().filter(|&&(r, native)| if native { !closed(r) } else { legacy::open(r) }).map(|&(r, _)| r));
    for &(rec, native) in &rows {
        if !native {
            let field = |key: &str| rec.get(key).filter(|v| truthy(v)).map(plain).unwrap_or_default();
            let dash = |v: String| if v.is_empty() { "-".to_owned() } else { v };
            say.out(&format!("{:<3} {:<12} {:<9} {:<16} {:<18} {:<36} {}{}{}",
                dash(field("priority")), dash(field("id")), dash(field("status")), text::cut(&field("owner"), 16), "-", next_cell(rec),
                landed_prefix(&marks, rec), intent_prefix(rec, &record.settings.work_default), text::cut(&field("title"), 70)));
            continue;
        }
        let id = s(rec, "id");
        let is_cold = all && record.is_cold(id);
        let shown = shown_state(record, rec, now);
        let rest = crate::actuator::standdown_rests_until(rec, now, crate::resident::idleassigned::STANDDOWN_LIFT_S);
        let d = if shown == STALE {
            "-".to_owned()
        } else if let Some(until) = rest {
            let stamp = iso(until);
            format!("rests until {}", stamp.get(5..16).unwrap_or(&stamp))
        } else if let Some(late) = crate::health::late_by(rec, now) {
            let due = iso(now - late);
            format!("LATE {} due {}", crate::clock::span(late as u64), due.get(5..10).unwrap_or(&due))
        } else if crate::resident::offer::is_waiting(rec, now).is_some() {
            match crate::resident::offer::wait_end(rec, now) {
                Some(at) => {
                    let stamp = iso(at);
                    format!("waits {}", stamp.get(5..16).unwrap_or(&stamp))
                }
                // A wait whose every item is a date already past is no wait: its due shows as today (the deadline
                // answers it). A wait on anything else — a date still ahead, or something with no date at all (a row,
                // a live commit) — reads "waits", never its past due, even beside a past `at:` item.
                None if crate::resident::offer::wait_over(rec, now) => deadline(rec).map(|(at, what)| {
                    let stamp = iso(at);
                    format!("{what} {}", stamp.get(5..16).unwrap_or(&stamp))
                }).unwrap_or_else(|| "-".into()),
                None => "waits".to_owned(),
            }
        } else {
            deadline(rec).map(|(at, what)| {
                let stamp = iso(at);
                format!("{what} {}", stamp.get(5..16).unwrap_or(&stamp))
            }).unwrap_or_else(|| "-".into())
        };
        let next_col = if is_cold {
            record.cold_next(id).unwrap_or("-").to_owned()
        } else {
            next_cell(rec)
        };
        let landed = if closed(rec) { "" } else { landed_prefix(&marks, rec) };
        let title_cell = format!("{landed}{}{}", intent_prefix(rec, &record.settings.work_default), list_title(rec));
        say.out(&format!("{:<3} {:<12} {:<9} {:<16} {:<18} {:<36} {}",
            nonempty(rec, "priority", "-"), id, shown, text::cut(s(rec, "owner"), 16), d, next_col,
            title_cell));
    }
    if verb == "list" {
        // --all changes which rows are shown, not which of them count as open.
        let (mut open, mut excluding) = (0usize, 0usize);
        for (row, _) in rows.into_iter().filter(|&(r, native)| !closed(r) && (native || !legacy::continued(r))) {
            open += 1;
            if !row.get("labels").and_then(Value::as_array)
                .is_some_and(|labels| labels.iter().any(|l| l.as_str() == Some(crate::settings::ROADMAP_LABEL))) {
                excluding += 1;
            }
        }
        say.out(&format!("{open} open, {excluding} excluding roadmap"));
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

pub(crate) fn intent_prefix(rec: &Row, default: &str) -> String {
    fleetd_infra::intent::prefix_map(rec, default)
}

/// What each open row's trunk commit reads as before its title, by sha: `[live <sha>] ` when the live release holds the
/// commit, else `[on main <sha>] `, which is all the record itself proves. It says a commit naming the row is there, not
/// that the row is met. git is asked once per checkout, and only for commits not yet judged against this release; a
/// commit or release git cannot read is never called live.
fn landed_marks<'a>(record: &Record, rows: impl Iterator<Item = &'a Row>) -> std::collections::BTreeMap<&'a str, String> {
    let live = fleetd_seats::duty::live_release_commit(record.root());
    let mut by_repo: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (repo, sha) in rows.filter_map(crate::finished::trunk_commit) { by_repo.entry(repo).or_default().push(sha); }
    let git = crate::git::Git { timeout: record.settings.lanes.git_timeout };
    let mut marks = std::collections::BTreeMap::new();
    for (repo, shas) in by_repo {
        // The commits of this checkout the live release lacks.
        let lacked = std::cell::OnceCell::new();
        for &sha in &shas {
            let on_live = live.as_deref().is_some_and(|live| {
                let ancestor = fleetd_infra::revlist_cache::is_ancestor(Path::new(repo), sha, live, || {
                    lacked.get_or_init(|| {
                        let not_live = format!("^{live}");
                        let args: Vec<&str> = ["rev-list"].into_iter().chain(shas.iter().copied()).chain([not_live.as_str(), "--"]).collect();
                        let ran = git.run(Path::new(repo), &args);
                        ran.ok().then(|| ran.out.lines().map(str::to_owned).collect::<std::collections::HashSet<_>>()).ok_or(ran.err)
                    }).as_ref().map(|lacked| !lacked.contains(sha)).map_err(Clone::clone)
                }).unwrap_or(false);
                ancestor && crate::commitproof::taken_out_at(Path::new(repo), sha, live) != Some(true)
            });
            marks.insert(sha, format!("[{} {}] ", if on_live { "live" } else { "on main" }, &sha[..10]));
        }
    }
    marks
}

/// The mark `landed_marks` gives this row, or nothing.
fn landed_prefix<'m>(marks: &'m std::collections::BTreeMap<&str, String>, rec: &Row) -> &'m str {
    crate::finished::trunk_commit(rec).and_then(|(_, sha)| marks.get(sha)).map_or("", String::as_str)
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

pub(crate) const STALE: &str = "abandoned(stale)";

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

/// When the time a row's `--recheck` set comes: its last touch plus that. A checked goal's is its round's ([`round_at`]).
pub(crate) fn recheck_at(rec: &Row) -> Option<f64> {
    if matches!(s(rec, "state"), "met" | "orphaned") { return None; }
    let recheck = f(rec, "recheck_s").filter(|r| *r != 0.0)?;
    (!has_check(rec)).then(|| f(rec, "touched").unwrap_or(0.0) + recheck)
}

pub(crate) fn deadline(rec: &Row) -> Option<(f64, &'static str)> {
    let state = s(rec, "state");
    if closed(rec) || matches!(state, "met" | "orphaned") {
        return None;
    }
    let mut cands: Vec<(f64, &'static str)> = Vec::new();
    if state != "late" {
        if let Some(due) = f(rec, "due") { cands.push((due, "due")); }
        cands.extend(recheck_at(rec).map(|at| (at, "stale")));
    }
    if let Some(at) = round_at(rec) { cands.push((at, "round")); }
    cands.into_iter().min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)))
}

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
    show_lines_cut(record, rec, None)
}

pub(crate) enum CommentView {
    All,
    Cut(usize),
}

/// `comment_view` is the `--comments [--limit N]` view; `None` is the plain show's last `show_comment_count`.
fn show_lines_cut(record: &Record, rec: &Row, comment_view: Option<CommentView>) -> Vec<String> {
    let now = now();
    let shown = shown_state(record, rec, now);
    let state = shown.as_str();
    let priority = s(rec, "priority");
    let head = format!("{} [{}] {}{}", s(rec, "id"), state, intent_prefix(rec, &record.settings.work_default), label(rec));
    let mut out = vec![
        head,
        format!("  owner     {}{}", s(rec, "owner"), if priority.is_empty() { String::new() } else { format!("  priority {priority}") }),
    ];
    if let Some(asked) = crate::fromoutside::asked_line(record.root(), rec) {
        out.push(format!("  asked     {asked}"));
    }
    let rest = crate::actuator::standdown_rests_until(rec, now, crate::resident::idleassigned::STANDDOWN_LIFT_S);
    if let Some(until) = rest {
        let reason = rec.get("standdown").and_then(Value::as_object)
            .and_then(|sd| sd.get("reason")).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
        out.push(format!("  rests     until {}{}", iso(until), reason.map_or(String::new(), |r| format!(": {r}"))));
    }
    if !s(rec, "lander").is_empty() {
        out.push(format!("  lander    {}", s(rec, "lander")));
    }
    if let Some(line) = crate::resident::lookrun::look_words(rec) {
        out.push(format!("  look      {line}"));
    }
    if !closed(rec) && fleetd_seats::duty::live_release_commit(record.root()).is_some()
        && landed_marks(record, std::iter::once(rec)).values().any(|m| m.starts_with("[on main"))
    {
        out.push("  look      landed, look owed: not in the live version yet".into());
    }
    let waiting = crate::resident::offer::is_waiting(rec, now).is_some();
    let clock_cell = if state == STALE {
        format!("stopped ({state})")
    } else if waiting {
        match (deadline(rec), crate::resident::offer::wait_end(rec, now)) {
            (Some((at, _)), _) if at > now => format!("wakes somebody at {} if nothing else did", iso(at)),
            (_, Some(end)) => format!("its wait ends {}", iso(end)),
            (Some((at, _)), None) => format!("nobody is woken: its clock ran out {}", iso(at)),
            (None, _) => format!("stopped ({state})"),
        }
    } else {
        deadline(rec).map_or(format!("stopped ({state})"), |(at, what)| format!("{what} at {}", iso(at)))
    };
    out.extend([
        format!("  next      {}", nonempty(rec, "next", "not named")),
        format!("  due       {}", if state == STALE { "none".to_owned() } else if waiting { "none while it waits; its backstop is the clock below".to_owned() } else { f(rec, "due").map_or("none".into(), |d| format!("{} ({})", iso(d), ago(now - d))) }),
        format!("  recheck   {}", f(rec, "recheck_s").filter(|r| *r != 0.0).map_or("none".into(), |r| format!("every {}", ago(-r).replace(" from now", "")))),
        format!("  clock     {clock_cell}"),
    ]);
    if let Some(ids) = crate::brief::stored_same_shape(rec) {
        out.push(format!("  shape     same shape: {ids}"));
    }
    let dropped = s(rec, "dropped_because");
    if !dropped.trim().is_empty() {
        out.push(format!("  dropped   {dropped}"));
    }
    let waits = s(rec, "waits_for").trim();
    if !waits.is_empty() {
        out.push(format!("  waits-for {waits}"));
    }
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
        out.push(format!("  told      {} at {}", plain(t.get("why").unwrap_or(&Value::Null)), iso(f(t, "at").unwrap_or(0.0))));
    }
    if let Some(l) = obj(rec, "led") {
        out.push(format!("  lead      {} at {} ({})", nonempty(l, "lead", "UNREAD"), iso(f(l, "at").unwrap_or(0.0)), nonempty(l, "how", "?")));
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
        if obj(rec, "close_proposal").is_some() {
            out.push(format!("  QA        not closed: {}; the project lead's close with the proposed reason is the check", s(qa, "why")));
        } else {
            let (command, who) = qa_remedy(s(rec, "id"));
            out.push(format!("  QA        not closed: {}; {who}: `{command}`", s(qa, "why")));
        }
    }
    if let Some(o) = obj(rec, "observed") {
        let marks = landed_marks(record, std::iter::once(rec));
        out.push(format!("  {} by {}: {}{}", rank_word(o), s(o, "by"), landed_prefix(&marks, rec), s(o, "evidence")));
    }
    if let Some(c) = obj(rec, "closed") {
        out.push(format!("  closed    {state}, {} by {}: {}", rank_word(c), s(c, "by"), s(c, "why")));
        if closed(rec) {
            if let Some(look) = c.get("look").and_then(Value::as_object) {
                match s(look, "state") {
                    crate::close_proposal::ENDED_LOOK_OWED => {
                        if let Some(dropped) = crate::close_proposal::look_drop_line(rec, now) {
                            out.push(format!("  look      {dropped}"));
                        } else if let Some(ev) = crate::close_proposal::look_event(rec) {
                            let label = if crate::close_proposal::look_event_ready(rec) { "event came" } else { "waits for" };
                            out.push(format!(
                                "  look      {} (by {}, {label}: {}, due {})",
                                crate::close_proposal::ENDED_LOOK_OWED,
                                s(look, "by"),
                                ev,
                                iso(f(look, "due_by").unwrap_or(0.0))
                            ));
                        } else {
                            out.push(format!(
                                "  look      {} (by {}, due {})",
                                crate::close_proposal::ENDED_LOOK_OWED,
                                s(look, "by"),
                                iso(f(look, "due_by").unwrap_or(0.0))
                            ));
                        }
                    }
                    crate::close_proposal::ENDED_LOOK_DROPPED => {
                        let line = crate::close_proposal::look_drop_line(rec, now)
                            .unwrap_or_else(|| "dropped from owed looks after 30 days without event".into());
                        out.push(format!("  look      {line}"));
                    }
                    "looked" => out.push(format!(
                        "  look      looked by {} at {}",
                        s(look, "looked_by"),
                        iso(f(look, "looked_at").unwrap_or(0.0))
                    )),
                    _ => {}
                }
            }
        }
    }
    if !closed(rec) {
        if let Some(rw) = obj(rec, "reopened_wrong_end") {
            out.push(format!("  reopened  wrong end by {}, opened by {}: {}", s(rw, "closed_by"), s(rw, "by"), s(rw, "reason")));
        }
    }
    if let Some(u) = obj(rec, "closed_unverified") {
        out.push(format!("  unverified {} (by {})", nonempty(u, "why", "closed on prose"), nonempty(u, "by", "unknown")));
    }
    let archive = crate::archive::Archive::of(&record.settings);
    out.extend(crate::archive::summary_line(rec, archive.dir.as_deref()).map(|l| l[2..].to_owned()));
    out.extend(comment_lines(record, rec, comment_view));
    let rounds = rec.get("rounds").and_then(Value::as_u64).unwrap_or(0);
    let rev = rec.get("rev").and_then(Value::as_u64).filter(|r| *r != 0).unwrap_or(1);
    out.push(format!("  rev {rev}, {rounds} round{}", if rounds == 1 { "" } else { "s" }));
    out
}

/// The comments a row carries, in order, with text.
fn row_comments(rec: &Row) -> Vec<&Row> {
    rec.get("comments").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_object).filter(|c| c.get("text").is_some_and(truthy)).collect()
}

fn comment_lines(record: &Record, rec: &Row, view: Option<CommentView>) -> Vec<String> {
    let all = row_comments(rec);
    if all.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    match view {
        None => {
            let shown = record.settings.show_comment_count.min(all.len());
            let door = if rec.get("comment_archives").and_then(Value::as_array).is_none_or(Vec::is_empty) { "; all: --json" } else { "" };
            out.push(format!("  comments {} (last {shown} shown{door})", all.len()));
            for c in &all[all.len() - shown..] {
                out.push(format!("  comment   {} {}: {}", nonempty(c, "by", "unknown"), iso(f(c, "at").unwrap_or(0.0)), plain(&c["text"])));
            }
        }
        Some(CommentView::All) => {
            out.push(format!("  comments {} (all shown)", all.len()));
            for c in &all {
                out.push(format!("  comment   {} {}: {}", nonempty(c, "by", "unknown"), iso(f(c, "at").unwrap_or(0.0)), plain(&c["text"])));
            }
        }
        Some(CommentView::Cut(n)) => {
            let shown = n.min(all.len());
            let back = all.len() - shown;
            out.push(format!("  comments {} (--limit {shown})", all.len()));
            for c in &all[all.len() - shown..] {
                out.push(format!("  comment   {} {}: {}", nonempty(c, "by", "unknown"), iso(f(c, "at").unwrap_or(0.0)), plain(&c["text"])));
            }
            if back > 0 {
                out.push(format!("  {back} more comment(s) not printed (--limit {shown}); the count above counts every one."));
            }
        }
    }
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

fn filed_by_seat(state: &Path, seat: &str) -> Option<String> {
    fleetd_seats::record::record_read(state, seat).ok().flatten()
        .and_then(|rec| rec.get("project").and_then(Value::as_str).map(str::to_owned))
        .filter(|p| !p.trim().is_empty())
}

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

/// The project the registry gives `cwd`'s checkout when it is not the owner's `about`; fleet's own tags are one. None where
/// no checkout claims the folder: there is nothing to disagree with.
fn other_project(root: &Path, ours: &[String], cwd: Option<&str>, about: &str) -> Option<String> {
    let claimed = fleetd_store::ProjectLens::new(root).project_for_cwd(cwd?)?;
    let projects = crate::lanes::projects(root).ok()?;
    let folder = projects.get(&claimed)?.get("path")?.as_str()?;
    let group = |p: &str| if ours.iter().any(|o| o == p) { crate::update::OWN_PROJECT.to_owned() } else { p.to_owned() };
    (Path::new(folder).join(".git").exists() && group(&claimed) != group(about)).then_some(claimed)
}

#[allow(clippy::too_many_arguments)]
/// native-only: the due offer, from closes only the native record stamps
fn add(
    record: &mut Record, root: &Path, domain: Option<&crate::custodyserve::Domain>, mut say: Say, mut fields: Map<String, Value>, words: Vec<String>,
    caller: &Caller, roster: &dyn Roster, union: Option<&Result<std::sync::Arc<crate::union::Rows>, String>>, cwd: Option<&str>, helper: Option<&str>,
) -> Say {
    let Some(by) = caller.name else {
        return say.fail(2, "fab task add: author UNKNOWN — no seat key was proved on this call. Nothing was written");
    };
    let title = flag(&fields, "title").filter(|t| !t.is_empty()).map(str::to_owned).unwrap_or_else(|| words.join(" "));
    if title.is_empty() { return say.fail(2, &format!("fab task add: a task needs a title\n{}", task_usage())); }
    let asker = crate::fromoutside::asker(root, by, helper);
    let guest_who = asker.as_ref().filter(|a| !a.member).map(|a| a.who.as_str());
    fields.insert("title".into(), Value::from(crate::fromoutside::signed(&title, guest_who)));
    let mut folder_says = None;
    if let Some(project) = flag(&fields, "project").map(str::to_owned) {
        let project = match crate::update::moved_project(root, &project) {
            Ok(project) => project,
            Err(e) => return say.fail(2, &format!("fab task add: {e}. Nothing was written")),
        };
        fields.insert("about".into(), Value::from(project.as_str()));
        fields.insert("project".into(), Value::from(project));
    } else {
        let owner = flag(&fields, "owner").filter(|o| !o.is_empty() && !o.eq_ignore_ascii_case("unowned")).unwrap_or(by);
        let about = match filed_by_seat(domain.map_or(root, |d| d.state_root.as_path()), owner) {
            Some(about) => {
                folder_says = other_project(root, &record.settings.ledger_seat_projects, cwd, &about);
                Some(about)
            }
            None => match filed_from(root, &record.settings.ledger_seat_projects, cwd) {
                Ok(about) => about,
                Err(e) => return say.fail(2, &format!("fab task add: {e}. Nothing was written")),
            },
        };
        if let Some(about) = about {
            fields.insert("about".into(), Value::from(about.as_str()));
            fields.insert("project".into(), Value::from(about));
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
    let marked = fleetd_infra::owner_wait::on_the_page(&fields);
    let card = fleetd_infra::owner_wait::card_answers_on(&fields, &fields);
    let judged = if marked {
        fleetd_infra::owner_wait::judge_card(&serde_json::Value::from(card.clone()))
    } else {
        Default::default()
    };
    if marked && !judged.enters() {
        return say.fail(2, &fleetd_infra::owner_wait::card_refusal("fab task add", &serde_json::Value::from(card), &judged));
    }
    let told = marked.then(|| fleetd_infra::owner_wait::card_note("fab task add", &judged))
        .flatten().map(|n| format!("  {n}")).unwrap_or_default();
    let (rec, near) = match admit_with_authority(record, "task", &card, by, now, roster, Some(&authority)) {
        Ok(rec) => rec,
        Err(e) => return say.fail(1, &format!("fab task add: {e}")),
    };
    let mut rec = rec;
    let words: Vec<&str> = card.get("after").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if !words.is_empty() {
        let routed = union.and_then(|u| u.as_ref().ok()).map(std::sync::Arc::as_ref);
        let row_of = |id: &str| after::row_in(record, routed, id);
        match after::asked(None, &words, &row_of, &|sha| after::full_sha(cwd, sha), root, cwd) {
            Ok((items, repo)) => {
                rec.insert("after".into(), Value::from(items));
                if let Some(repo) = repo { rec.insert("after_repo".into(), Value::from(repo)); }
            }
            Err(e) => return say.fail(2, &format!("fab task add: {e}. Nothing was written")),
        }
    }
    let held: Vec<&String> = match union {
        Some(Err(why)) => return say.fail(1, &format!("fab task add: the canonical task fold is UNKNOWN: {why}; a new task id cannot be minted on a guess. Re-read with `fleet q tasks`, or name the row's id explicitly")),
        Some(Ok(rows)) => rows.rows.keys().collect(),
        None => Vec::new(),
    };
    let past = held.into_iter().filter_map(|id| task_number(id)).max().unwrap_or(0);
    let hits = {
        let mut open: Vec<Row> = record.items(false).into_iter().cloned().collect();
        if let Some(Ok(fold)) = union {
            open.retain(|r| legacy::pick(Some(r), fold.get(s(r, "id"))) == Home::Native);
            open.extend(legacy::routed_open(fold, record).map(|(_, r)| (*r).clone()));
        }
        let others: Vec<&Row> = open.iter().collect();
        crate::brief::same_shape_hits(&rec, others, 3)
    };
    if let Some(asker) = &asker { crate::fromoutside::bear(&mut rec, asker); }
    if let Some(ids) = crate::brief::same_shape_ids(&hits) {
        rec.insert("same_shape".into(), Value::from(ids));
    }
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
            if !told.is_empty() { say.out(&told); }
            if let Some(said) = &near { say.out(&format!("  {said}")); }
            let about = s(&row, "about");
            say.out(&format!("  about {}", if about.is_empty() { "UNKNOWN" } else { about }));
            if !about.is_empty() {
                say.out(&format!("  retag with fab task update {} --project NAME --because TEXT", s(&row, "id")));
            }
            if let Some(folder) = &folder_says {
                say.out(&format!("  this folder is project {folder}, the row's owner stands in {about}: the owner's is written"));
            }
            let git = crate::git::Git { timeout: record.settings.git_timeout };
            let checkouts: Vec<std::path::PathBuf> = crate::custodyserve::project_key(root, tagged_project(&row))
                .map(|project| crate::commitproof::project_checkouts(root, &project, &record.settings.union_fab_home))
                .unwrap_or_default();
            let brief_text = format!("{} {}", s(&row, "title"), s(&row, "next"));
            let places = crate::brief::cited_places(&brief_text);
            for line in crate::brief::verify_cited_places(&checkouts, &git, &places, &brief_text, "the row went in") {
                say.out(&format!("  {line}"));
            }
            for line in crate::brief::case_witness_notes(&brief_text) {
                say.out(&format!("  {line}"));
            }
            if let Some(note) = crate::handoff::whose_note(root, &authority.state_root, by, s(&row, "owner"), [&row]) {
                say.out(&format!("  {note}"));
            }
            let owner = s(&row, "owner");
            if !owner.is_empty() && !owner.eq_ignore_ascii_case("unowned") {
                say.gave = Some((owner.to_owned(), s(&row, "id").to_owned()));
                let mut cache = crate::brief::PassCache::default();
                let family = cache.family(root, &authority.state_root, owner);
                let values = crate::resident::values_arc(root);
                let words = crate::brief::tier_brief_words(&values);
                let pol = crate::brief::policy_for_family(family.as_deref(), &words);
                if !matches!(pol, crate::brief::Policy::Off | crate::brief::Policy::None) {
                    let maker_family = cache.family(root, &authority.state_root, by);
                    let project_lead = tagged_project(&row).and_then(|p| {
                        let pop = crate::lanes::projects(root).ok()?;
                        let lead = crate::lanes::lead_of(root, p, &pop, &record.settings.lanes).ok()?;
                        Some(fleetd_seats::team::instead(root, p, lead, crate::clock::now()))
                    });
                    let owed = crate::brief::owed_by(Some(by), project_lead.as_deref(), maker_family.as_deref(), &words, owner);
                    if let Some(note) = crate::brief::handoff_note_with(
                        s(&row, "id"),
                        &row,
                        owner,
                        family.as_deref(),
                        &words,
                        &owed,
                        &mut |who| cache.family(root, &authority.state_root, who),
                    ) {
                        say.out(&format!("  {note}"));
                    }
                }
            }
            if let Some(offer) = crate::duetruth::offer(record.records(), s(&row, "owner"), 10) {
                let (n, median) = offer;
                let word = crate::duetruth::dur_word(median);
                say.out(&format!(
                    "  due offer: {}'s last {n} closed row{} took a median of {word}; --due {word} lands near it",
                    s(&row, "owner"),
                    if n == 1 { "" } else { "s" }
                ));
            }
            if let Some(hint) = crate::brief::red_first_hint(&row) {
                say.out(&format!("  {hint}"));
            }
            let rules = Rules::of_root(root);
            let mut why = rules.not_ready_why(&row, now);
            if why.is_none() && row.get("refs").and_then(Value::as_array).is_none_or(Vec::is_empty) {
                why = Some("it cites no path".to_owned());
            }
            if let Some(why) = why {
                let id = s(&row, "id");
                let owner = s(&row, "owner");
                let criterion = if has_done_criterion(&row) { "" } else { " --criterion TEXT" };
                // `update --ref` REPLACES the row's path refs (update.rs `ref_fields`), so a command printed with one
                // would drop the ones the row already holds. It is printed only where the row holds none.
                let held = row.get("refs").and_then(Value::as_array).into_iter().flatten()
                    .filter(|r| r.as_str().is_some_and(|t| matches!(crate::commitproof::classify_ref(t), Some(crate::commitproof::TaskRef::Path(_))))).count();
                let path = (held == 0).then(|| cited_paths(&Value::Object(row.clone()), &cited_suffixes(), 1)).and_then(|p| p.into_iter().next());
                let want = if path.is_none() { "; no path in its own words, so name one with --ref".to_owned() } else { String::new() };
                let anchor = path.map(|p| format!(" --ref {p}")).unwrap_or_default();
                say.out(&format!("  {why}{want}; to make it whole: fab task update {id}{criterion}{anchor} --because TEXT ({owner} runs it)"));
            }
            if let Some(note) = crate::brief::same_shape_note_from_hits(&hits) {
                for line in note.lines() {
                    say.out(&format!("  {line}"));
                }
                if let Some(target) = hits.iter().find(|(id, _, _, _)| id.starts_with("task/")).map(|(id, _, _, _)| id.as_str()) {
                    say.out(&format!(
                        "  if this row is one of them: fab task close {} 'duplicate-of {target}' — the record then says the drop came out of this look",
                        s(&row, "id")
                    ));
                }
            }
            let _ = &row; // row is already a Map<String, Value>
            let unstarted = crate::handoff::unstarted_note(root, &authority.state_root, &row, owner);
            let unstarted = unstarted.map(|note| format!("; {note}")).unwrap_or_default();
            say.out(&format!("filed: {}{unstarted}", s(&row, "id")));
            say
        }
    }
}

use crate::commitproof::cited_paths;
use crate::resident::offer::has_done_criterion;

fn cited_suffixes() -> Vec<String> {
    crate::commitproof::STALE_TARGET_SUFFIXES.iter().map(|w| (*w).to_owned()).collect()
}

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

pub(crate) fn admit(record: &Record, kind: &str, fields: &Map<String, Value>, by: &str, now: f64, roster: &dyn Roster) -> Result<Row, String> {
    Ok(admit_with_authority(record, kind, fields, by, now, roster, None)?.0)
}

fn act_stored(act: &str) -> String {
    let lines: Vec<&str> = act.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let labelled = |line: &str| crate::brief::brief_field(line).is_some();
    if lines.len() < 2 || !labelled(lines[0]) || !lines[1..].iter().any(|l| labelled(l)) {
        return crate::text::collapse(act);
    }
    let mut out = String::new();
    for line in lines {
        if !out.is_empty() {
            out.push_str(" / ");
        }
        out.push_str(line);
    }
    crate::text::collapse(&out)
}

pub(crate) fn guard_text_over_bound(fields: &Map<String, Value>) -> Result<(), String> {
    let max = crate::settings::FIELD_MAX;
    for key in ["title", "next", "criteria", "refs", "go_live_down", "about", "project"] {
        let Some(raw) = fields.get(key) else { continue };
        let words: Vec<&str> = match raw.as_array() {
            Some(items) => items.iter().filter_map(Value::as_str).collect(),
            None => vec![raw.as_str().unwrap_or("")],
        };
        let flag = match key { "title" => "--title", "next" => "--act", "criteria" => "--criterion", "refs" => "--ref", "go_live_down" => "--go-live-down", _ => key };
        let most = match key { "criteria" => CRITERIA_MAX, "refs" => REFS_MAX, _ => usize::MAX };
        if words.len() > most {
            return Err(format!("{flag} names {} entries, the most a record holds is {most}", words.len()));
        }
        for word in words {
            let measured = if key == "next" && word.contains('\n') { act_stored(word) } else { crate::text::collapse(word) };
            let n = measured.chars().count();
            if n > max {
                return Err(format!(
                    "{flag} carries {n} characters, over the {max}-character bound — the record cuts silently no more; put the long part in a comment (fab task comment task/N --stdin) and keep this field under {max}"
                ));
            }
        }
    }
    Ok(())
}

fn admit_with_authority(
    record: &Record, kind: &str, fields: &Map<String, Value>, by: &str, now: f64, roster: &dyn Roster,
    authority: Option<&dyn fleetd_seats::restlive::Authority>,
) -> Result<(Row, Option<String>), String> {
    guard_text_over_bound(fields)?;
    let title = field(flag(fields, "title").unwrap_or(""));
    let owner = field(flag(fields, "owner").filter(|o| !o.is_empty()).unwrap_or(by));
    let next = match flag(fields, "next") {
        Some(raw) if raw.contains('\n') => act_stored(raw),
        _ => field(flag(fields, "next").unwrap_or("")),
    };
    if title.is_empty() { return Err(format!("a {kind} needs a title")); }
    if kind == "task" && next.is_empty() { return Err("refused: a task needs its next act (--act TEXT)".into()); }
    let Clocks { due, recheck, near } = clock_of(record, fields, now)?;
    let check = crate::goals::check_of(&record.settings, fields, None)?;
    if check.is_some() && recheck.is_null() { return Err("a check reruns on --recheck DUR; give one".into()); }
    if let Some(p) = flag(fields, "priority") {
        if !PRIORITIES.contains(&p) {
            return Err(format!("--priority is one of {}", PRIORITIES.join(", ")));
        }
    }
    let intent = match flag(fields, "intent") {
        Some(word) => {
            let w = crate::text::collapse(word).to_lowercase();
            match fleetd_infra::intent::refused_choice(&w) {
                // The word a row may state is written as the stage it reads as, so a new row never carries the
                // old spelling; a row already on disk keeps whatever it holds and reads through `intent::read`.
                None => Value::from(fleetd_infra::intent::read(&w).expect("refused_choice took a word this reader knows")),
                Some(why) => return Err(why),
            }
        }
        None => Value::Null,
    };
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
    let list = |key: &str| -> Value {
        Value::Array(fields.get(key).and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(|w| Value::from(field(w))).collect())
    };
    let mut row = json!({
        "kind": kind, "title": title, "owner": owner, "next": next, "due": due, "recheck_s": recheck, "check": check,
        "criteria": list("criteria"), "refs": list("refs"), "state": "open", "rev": 1, "created": now,
        "touched": now, "round": null, "rounds": 0, "slowed": null, "told": null, "paged": null, "closed": null,
        "priority": fields.get("priority").cloned().unwrap_or(Value::Null),
    });
    if intent != Value::Null {
        row["intent"] = intent;
    }
    let waits = waits_for(fields);
    if !waits.is_empty() {
        row["waits_for"] = Value::from(waits);
    }
    if let Some(seats) = affects {
        row["affects"] = Value::Array(seats.into_iter().map(Value::from).collect());
        row["go_live_down"] = Value::from(field(flag(fields, "go_live_down").unwrap_or("")));
        row["affects_by"] = Value::from(field(by));
    }
    for key in ["about", "project"] {
        if let Some(val) = flag(fields, key) { row[key] = Value::from(field(val)); }
    }
    if let Some(look) = flag(fields, "look") {
        let look = look.trim();
        let must = flag(fields, "look_must").unwrap_or("").trim();
        crate::resident::lookrun::check_at_write(look, must)?;
        row["look"] = Value::from(look);
        row["look_must"] = Value::from(must);
    } else if fields.contains_key("look_must") {
        return Err("--look-must needs --look 'KIND ARG'".into());
    }
    Ok((row.as_object().cloned().unwrap_or_default(), near))
}

pub(crate) fn waits_for(fields: &Map<String, Value>) -> String {
    let said = flag(fields, "waits_for").unwrap_or("").trim();
    if said == "none" { String::new() } else { said.to_owned() }
}

/// A `--due` measured from `now`: the instant it asked for and the word that asked it.
#[derive(Clone)]
pub(crate) struct Asked {
    pub at: f64,
    pub word: String,
}

/// `Some(line)` is the one line said; the date stands at the priority's limit. A row already past its own due is
/// left alone here — `task.due_move_max_h` bounds that move instead, and a limit shorter than the move it is
/// measured from would pull a late row nearer than it stands. A priority `tasks.due_max_h` does not name has no
/// furthest date, and an empty setting names none at all (the rollback).
pub(crate) fn due_far(settings: &Settings, priority: &str, asked: &Asked, now: f64, past_due: bool, reason: &str) -> Option<String> {
    let max_s = *settings.due_max_h.get(priority)?;
    // Both readings are spans out from `now`: an ISO-8601 stamp is an instant, a duration word is a span.
    if asked.at - now <= max_s || past_due || !reason.trim().is_empty() {
        return None;
    }
    let hours = |s: f64| format!("{:.1}", s / 3600.0).trim_end_matches(".0").to_owned();
    Some(format!(
        "due brought near: {} is {}h out, past this priority's tasks.due_max_h ({}h); filed {} instead. \
         Name what it waits for with --waits-for TEXT to keep the further date",
        repr(&asked.word),
        hours(asked.at - now),
        hours(max_s),
        iso(now + max_s)
    ))
}

pub(crate) struct Clocks {
    pub due: Value,
    pub recheck: Value,
    pub near: Option<String>,
}

pub(crate) fn clock_of(record: &Record, fields: &Map<String, Value>, now: f64) -> Result<Clocks, String> {
    let mut due = Value::Null;
    let mut near = None;
    if let Some(word) = flag(fields, "due") {
        let zone = fleetd_chat::askdue::zone(&fleetd_chat::settings::Settings::new(record.root()));
        let at = parse_when_zone(word, now, &zone).ok_or_else(|| format!("--due wants NNs/NNm/NNh/NNd or an ISO-8601 UTC time, got {}", repr(word)))?;
        if at <= now { return Err(format!("--due {word} is already past ({} on the owner's clock) — a late item is filed late, not paged on arrival", named_in_zone(at, &zone))); }
        let asked = Asked { at, word: word.to_owned() };
        let priority = flag(fields, "priority").map(str::to_ascii_uppercase).unwrap_or_default();
        near = due_far(&record.settings, &priority, &asked, now, false, &waits_for(fields));
        let at = near.as_ref().map_or(at, |_| now + record.settings.due_max_h.get(&priority).copied().unwrap_or(0.0));
        due = if parse_duration(word).is_some() { Value::from(at) } else { Value::from(at as i64) };
    }
    let mut recheck = Value::Null;
    if let Some(word) = flag(fields, "recheck") {
        let n = parse_duration(word).ok_or_else(|| format!("--recheck wants NNs/NNm/NNh/NNd, got {}", repr(word)))?;
        if n < record.settings.recheck_min_s {
            return Err(format!("--recheck {word} is under the {}s minimum", record.settings.recheck_min_s));
        }
        recheck = Value::from(n);
    }
    let waits = fields.get("after").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
    if due.is_null() && recheck.is_null() && !waits {
        return Err("refused: no due time and no recheck time. Open work with no clock goes stale silently — give it --due WHEN or --recheck DUR".into());
    }
    Ok(Clocks { due, recheck, near })
}

pub(crate) fn stamp(row: &mut Row, ev: &str, by: &str, note: Value, now: f64) {
    row.insert("ev".into(), Value::from(ev));
    row.insert("by".into(), Value::from(by));
    row.insert("note".into(), note);
    row.insert("at".into(), Value::from(now));
    row.insert("ts".into(), Value::from(iso(now)));
}

// ---- fenced writes --------------------------------------------------------------------------------------------

/// What a fenced write answers: a written message, an unchanged one (the said form), a third answer for an act that did not happen (exit 3), or a refusal (exit 2).
#[allow(clippy::enum_variant_names)]
pub(crate) enum Done {
    Wrote(String),
    Unchanged(String),
    /// The act did not happen, yet the row CARRIES what was written on it (a held close's labels and qa_close): exit 3,
    /// the state read back from the record named in the text. `wrote` is true, so the row's custody revision moves
    /// (crate::custody `task_write`): a reading taken before this write may not act on the row it changed.
    NotDone(String),
    /// The act did not happen and the record holds nothing new (a repeat of a close already held, whose `qa_close`
    /// already carries this exact reason): exit 3 with the state read back, and `wrote` is false, so no custody
    /// revision moves. Only this one is untouched: every other `NotDone` wrote its hold onto the row.
    NotDoneUnchanged(String),
}

pub(crate) fn fenced_opts(verb: &str) -> (&'static [Opt], bool) {
    match verb {
        "update" => (&crate::update::OPTS, false),
        "standdown" => (&[Opt("--until", "until", true, false), Opt("--end", "end", true, false), Opt("--ends", "ends", true, false)], true),
        "claim" => (&[Opt("--because", "because", true, false), Opt("--force", "force", false, false),
            Opt("--reason", "reason", true, false), Opt("--apply", "apply", false, false)], false),
        "comment" => (&[Opt("--stdin", "stdin", false, false), Opt("--project", "project", true, false)], true),
        "close" => (&[Opt("--open-children-stay", "open_children_stay", false, false), Opt("--repo", "repo", true, false),
            Opt("--because", "because", true, false),
            Opt("--cause", "cause", true, false),
            Opt("--learned", "learned", true, false), Opt("--ended", "ended", true, false)], true),
        "observed" => (&[Opt("--evidence", "evidence", true, true), Opt("--close", "close", false, false),
            Opt("--open-children-stay", "open_children_stay", false, false), Opt("--repo", "repo", true, false),
            Opt("--cause", "cause", true, false),
            Opt("--learned", "learned", true, false), Opt("--ended", "ended", true, false)], false),
        _ => (&[Opt("--evidence", "evidence", true, true), Opt("--close", "close", false, false),
            Opt("--open-children-stay", "open_children_stay", false, false), Opt("--repo", "repo", true, false),
            Opt("--cause", "cause", true, false)], false),
    }
}

/// `comment` takes `--repo PATH` and leaves it unused, since `close` takes it and a comment looks up no sha. Only ahead
/// of the first word of the text, so a `--repo` somebody writes about is never taken out of what they say.
fn without_comment_repo<'a>(verb: &str, args: &'a [String]) -> std::borrow::Cow<'a, [String]> {
    let mut i = 0;
    let mut ids = 0;
    while verb == "comment" && i < args.len() {
        match args[i].as_str() {
            "--repo" if i + 1 < args.len() => {
                let mut kept = args.to_vec();
                kept.drain(i..i + 2);
                return kept.into();
            }
            "--project" => i += 2,
            "--stdin" => i += 1,
            word if !word.starts_with('-') && ids == 0 => {
                ids += 1;
                i += 1;
            }
            _ => break,
        }
    }
    args.into()
}

#[allow(clippy::too_many_arguments)]
fn fenced(t: &Tasks, mut say: Say, verb: &str, args: &[String], caller: &Caller, raw_caller: Option<&Value>, roster: &dyn Roster, cwd: Option<&str>, door: Door, helper: Option<&str>) -> Result<Say, TaskError> {
    let (opts, text) = fenced_opts(verb);
    let ends_alone = verb == "standdown" && args.iter().any(|a| a == "--ends" || a.starts_with("--ends="));
    let end_only = verb == "standdown" && args.iter().any(|a| a == "--end" || a.starts_with("--end="));
    let text = text && !end_only;
    let optional_text = ends_alone;
    let settings = Settings::load(t.root())?;
    let appends: &[&str] = if verb == "update" { &crate::update::UPDATE_APPENDS } else { &[] };
    let args = &*without_comment_repo(verb, args);
    let mut got = match argv::parse_with_appends_opt(args, opts, text, optional_text, appends, &|dest, value| {
        (verb == "update").then(|| crate::update::refused_choice(dest, value)).flatten()
    }) {
        Ok(got) => got,
        Err(e) if verb == "comment" && (e == "the following arguments are required: text" || e.starts_with("unrecognized arguments:")) => {
            return Ok(say.fail(2, &format!("fab task comment: {e}: {COMMENT_FORM}, or pipe them in with --stdin")));
        }
        Err(e) if verb == "observed" && (e.contains("--evidence") || e.starts_with("unrecognized arguments:")) => {
            return Ok(say.fail(2, &format!("fab task observed: {e}: what you saw goes in one quoted word after --evidence: fab task observed task/N --evidence \"WHAT YOU SAW\"")));
        }
        Err(e) if verb == "close" && e == "the following arguments are required: text" => {
            let id = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "ID".to_owned());
            return Ok(say.fail(2, &format!(
                "fab task close: {e}: text is the SEEN sentence, without a flag: {}\nnote: nothing was changed in code: \
                 fab task close {id} 'measured chat:ROW job_id_or_file', where the chat row names that file and the \
                 file holds what was seen",
                close_call(t, args),
            )));
        }
        Err(e) if verb == "update" && e.starts_with("unrecognized arguments") && args.iter().any(|a| a == "--act" || a == "--next") => {
            return Ok(say.fail(2, &format!("fab task update: {e}; the call that takes it, filled from what you typed: `{}`", step_call(args))));
        }
        Err(e) if verb == "close" && e.starts_with("unrecognized arguments") && args.iter().any(|a| a == "--after") => {
            return Ok(say.fail(2, &format!("fab task close: {e}; the call that takes it, filled from what you typed: `{}`", close_after_call(args))));
        }
        Err(e) if verb == "update" && e.starts_with("unrecognized arguments") && args.iter().any(|a| a == "--abandon") => {
            let id = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "task/N".to_owned());
            return Ok(say.fail(
                2,
                &format!("fab task update: --abandon is not an update ask; to end the row as no longer needed run `fleet step {id} --abandon WHY`"),
            ));
        }
        Err(e) if verb == "update" && e.starts_with("unrecognized arguments") && args.iter().any(|a| a == "--owner" || a.starts_with("--owner=")) => {
            let id = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "task/N".to_owned());
            return Ok(say.fail(2, &format!("fab task update: --owner is not an update ask; to hand the row over run `fab task handoff {id} SEAT`")));
        }
        Err(e) if verb == "close" && e.starts_with("unrecognized arguments") => {
            return Ok(say.fail(2, &format!("fab task close: {e}; the whole call that works, filled from what you typed: {}", close_call(t, args))));
        }
        Err(e) if verb == "close" && e.contains("arguments are required") && e.contains("text") => {
            return Ok(say.fail(2, &format!("fab task close: {e}; text is the SEEN sentence, without a flag; the whole call that works, filled from what you typed: {}", close_call(t, args))));
        }
        Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}"))),
    };
    if verb == "update" {
        if let Err(e) = crate::update::checked(&mut got, &settings) {
            return Ok(say.fail(2, &format!("fab task {verb}: {e}")));
        }
    }
    say.gate = close::Gate::Validation;
    let id = got.id.clone().unwrap_or_default();
    if goal_id(&id) {
        return Ok(say.fail(
            2,
            &format!("fab task {verb}: use a full canonical task id, not a goal id: {id} is a goal, and {verb} writes a \
                      task/N row (fab task list shows them; fab task show {id} reads the goal)"),
        ));
    }
    let state = t.state_root();
    let asker = Asker { root: t.root(), state: &state, seat: caller.name, cwd };
    let id = match t.with_record(|r| {
        r.refresh()?;
        Ok(resolve_task_id(&id, r, &asker))
    }) {
        Ok(Ok(rid)) => rid,
        Ok(Err(why)) => return Ok(say.fail(2, &format!("fab task {verb}: {why}"))),
        Err(why) => return Err(TaskError::Unavailable(why)),
    };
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
    if verb == "update" && crate::update::after_asked(&got).iter().any(|w| *w != "none") {
        let union = match t.union_rows(&st) {
            Ok(rows) => rows,
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}"))),
        };
        let words = crate::update::after_asked(&got);
        let judged = t.with_record(|r| {
            r.refresh()?;
            let row_of = |rid: &str| after::row_in(r, Some(&union), rid);
            Ok(after::asked(Some(&id), &words, &row_of, &|sha| after::full_sha(cwd, sha), t.root(), cwd))
        })?;
        match judged {
            Ok((items, repo)) => {
                if let Some(at) = repo.as_deref().map(std::path::Path::new) {
                    let shas: Vec<&str> = items.iter().filter_map(|i| i.strip_prefix("live:")).collect();
                    let tip = crate::commitproof::trunk_tip(at);
                    if let Some(out) = shas.iter().find(|sha| tip.as_deref().is_some_and(|tip| crate::commitproof::taken_out(at, sha, tip))) {
                        return Ok(say.fail(2, &format!("fab task {verb}: --after live:{out}: that landing was taken out of main, so it is not to come live; land it again and name the new commit. Nothing was written")));
                    }
                    let landed = shas.len() == items.len() && shas.iter().all(|sha| crate::commitproof::landed_for_row(at, &id, sha, by));
                    got.opts.insert("after_landed".into(), Value::from(landed));
                }
                got.opts.insert("after".into(), Value::from(items));
                if let Some(repo) = repo { got.opts.insert("after_repo".into(), Value::from(repo)); }
            }
            Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}. Nothing was written"))),
        }
    }
    let native = t.with_record(|r| {
        r.refresh()?;
        r.full(&id)
    })?;
    let intent_update = verb == "update" && crate::update::correction(&got) == Some("intent");
    // A live native record wins with no legacy read. An intent correction on a row the native record holds, open or closed,
    // writes only that native row too: the intent stands on that row alone, and a newer routed
    // copy or an unread union must not hold back its correction. Else the routed union is read for every fenced verb, the
    // stand-down among them (task/6062: it once read the native record only, so it refused by name nearly every held row, the
    // ones that live in a project's own ledger), and `legacy::pick` decides where the write goes.
    let rows = if native.as_ref().is_some_and(|n| intent_update || !closed(n)) {
        None
    } else {
        match t.union_rows(&st) {
            Ok(rows) => Some(rows),
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}"))),
        }
    };
    let home = legacy::pick(native.as_ref(), rows.as_ref().and_then(|u| u.get(&id)));
    if home == Home::Absent {
        return Ok(say.fail(2, &format!("fab task {verb}: no task {id} in the native record or the routed task union")));
    }
    if matches!(verb, "comment" | "handoff") {
        if let Some(asked) = flag(&got.opts, "project") {
            let asked = match crate::update::moved_project(t.root(), asked) {
                Ok(project) => project,
                Err(e) => return Ok(say.fail(2, &format!("fab task {verb}: {e}"))),
            };
            let row_project = native.as_ref().and_then(|r| Some(tagged_project(r)?.to_owned())).or_else(|| {
                rows.as_ref().and_then(|u| u.get(&id)).and_then(|r| tagged_project(r).map(str::to_owned))
            });
            let row_project = row_project.map(|have| Today::of(t.root()).name(&have).to_owned());
            if let Some(have) = row_project.filter(|have| !have.is_empty() && !have.eq_ignore_ascii_case(&asked)) {
                return Ok(say.fail(2, &format!("fab task {verb}: {id} is a row of {have}, not {asked}")));
            }
        }
    }
    // A BLOCKED says whom or what it waits for, and is not said again once that has answered (`resident::blockend`). One that
    // waits for a row, a commit or a time alone is written there too, so the free tick ends it.
    if verb == "comment" {
        let note = amend_note(verb, &got);
        let row = native.as_ref().filter(|_| home == Home::Native).or_else(|| rows.as_ref().and_then(|u| u.get(&id)));
        if let (Some(row), Some(reason)) = (row, fleetd_bones::row_block::block_said(&note)) {
            let owners = crate::owner::owner_names(&st);
            if let Some(why) = blockend::refusal(row, by, &note, &owners, &|name| roster.known(name) == Some(true)) {
                return Ok(say.fail(2, &format!("fab task comment: {why}")));
            }
            let words = if blockend::is_owner_guarded(row, &note, by, &owners) {
                Vec::new()
            } else {
                blockend::items_in(&reason)
            };
            if !words.is_empty() && home == Home::Native && fleetd_bones::row_block::after_wait(row).is_none() && crate::update::may_correct(t.root(), &st, row, by) {
                let union = t.union_rows(&st).ok();
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                // Words that do not judge as `--after` items stay the comment they are.
                if let Ok((items, repo)) = t.with_record(|r| {
                    let row_of = |rid: &str| after::row_in(r, union.as_deref(), rid);
                    Ok(after::asked(Some(&id), &words, &row_of, &|sha| after::full_sha(cwd, sha), t.root(), cwd))
                })? {
                    got.opts.insert("after".into(), Value::from(items));
                    if let Some(repo) = repo { got.opts.insert("after_repo".into(), Value::from(repo)); }
                }
            }
        }
    }
    if home != Home::Native && (!crate::update::after_asked(&got).is_empty() || (verb == "update" && crate::update::unwait_asked(&got))) {
        return Ok(say.fail(2, &format!("fab task {verb}: {id} lives in a routed ledger; --after and --waits-for none write a native row only")));
    }
    if verb == "claim" && switch(&got.opts, "force") {
        if home != Home::Native {
            return Ok(say.fail(2, &format!("fab task claim: --force moves a native row; {id} lives in a legacy ledger, whose claim has no fence")));
        }
        return claim_forced(t, say, &id, by, &got);
    }
    if verb == "close" && st.seat_closes_own && amend_note(verb, &got).trim().is_empty() {
        let own = native.as_ref().filter(|r| {
            !closed(r)
                && s(r, "owner") == by
                && !r.get("observed").and_then(Value::as_object).is_some_and(|o| {
                    close::reverted(
                        o.get("rank").and_then(Value::as_str).unwrap_or(""),
                        o.get("evidence").and_then(Value::as_str).unwrap_or(""),
                    )
                })
        });
        if let Some((_, sha)) = own.and_then(|r| crate::finished::trunk_commit(r)) {
            got.text = vec![sha.to_owned()];
        }
    }
    let fold = (verb == "close").then(|| text::fold_named(&got.text.join(" "))).flatten().map(|target| fold_verdict(t, &st, &target, None));
    let note = amend_note(verb, &got);
    if verb == "comment" && door == Door::Cli {
        let owners = crate::owner::owner_names(&st);
        if !owners.iter().any(|n| n.eq_ignore_ascii_case(by)) {
            use fleetd_store::settings::products::{fleet_at, guard_modes};
            let modes = || guard_modes(&fleet_at(t.root()));
            match fleetd_infra::owner_wait::hand_back_at(&note, &owners, "fab task comment", modes, t.root(), by, true) {
                Err(refusal) => return Ok(say.fail(2, &refusal)),
                Ok(noted) => noted.iter().for_each(|n| say.err(n)),
            }
        }
    }
    let legacy_full = if home == Home::Legacy {
        match rows.as_ref().map(|u| u.full(&id)).transpose() {
            Ok(opt) => opt.flatten(),
            Err(why) => return Ok(say.fail(2, &format!("fab task {verb}: the canonical task fold is UNKNOWN: {why}"))),
        }
    } else {
        None
    };
    let Some(row) = (match home {
        Home::Legacy => legacy_full.as_ref(),
        _ => native.as_ref(),
    }) else {
        return Ok(say.fail(2, &format!("fab task {verb}: task {id} moved; read it again")));
    };
    if let Some(what) = crate::update::correction(&got).filter(|_| verb == "update") {
        if what == "intent" && home == Home::Legacy {
            return Ok(say.fail(2, &format!("fab task update: {id} lives in a routed ledger; only a native row states an intent, and it is the only one the land door reads")));
        }
        let mood_ok = what == "ref"
            && crate::update::may_add_mood_ref(t.root(), &st, row, by, &crate::update::ref_asked(&got));
        let filer_ok = home == Home::Native
            && t.with_record(|r| Ok(r.maker(&id).map(str::to_owned)))
                .ok()
                .flatten()
                .is_some_and(|maker| crate::update::filer_may_correct(Some(&maker), row, by, what));
        if !crate::update::may_correct(t.root(), &st, row, by) && !mood_ok && !filer_ok {
            return Ok(say.fail(2, &format!("fab task update: only the row's owner, its project's lead or the integrator may correct {id}'s {what}")));
        }
        if let Some(refused) = crate::commitproof::untracked_ref(t.root(), &st, row, &crate::update::ref_asked(&got)) {
            return Ok(say.fail(2, &format!("fab task update: {refused}")));
        }
        if what == "criteria" && home == Home::Legacy {
            return Ok(say.fail(2, &format!("fab task update: {id} lives in a routed ledger; --criterion and --replace-criterion write a native row only")));
        }
    }
    let closing = verb == "close" || (verb == "observed" && switch(&got.opts, "close"));
    let open = if home == Home::Legacy { legacy::open(row) } else { !closed(row) };
    let probe = row.get("intent").and_then(Value::as_str).and_then(fleetd_infra::intent::read) == Some("probe");
    let repo_flag = flag(&got.opts, "repo").map(std::path::PathBuf::from);
    let checkouts = |row: &crate::ledger::Row| {
        let project = crate::custodyserve::project_key(t.root(), tagged_project(row));
        let mut repos: Vec<std::path::PathBuf> = repo_flag.iter().cloned().collect();
        if let Some(project) = project.as_deref() {
            repos.extend(crate::commitproof::project_checkouts(t.root(), project, &st.union_fab_home));
        }
        repos
    };
    let typed = if verb == "comment" { amend_note(verb, &got) } else { note.clone() };
    let close_is_change = (verb == "comment" || closing)
        && typed.contains("fab task close task/")
        && selfclose::close_is_the_change(t.root(), &crate::git::Git { timeout: st.git_timeout }, &checkouts(row), row, &typed);
    let marked;
    let row = if close_is_change {
        let mut copy = row.clone();
        copy.insert(crate::resident::liveseen::CLOSE_IS_THE_CHANGE.into(), Value::Bool(true));
        marked = copy;
        &marked
    } else {
        row
    };
    // A probe ended by a chat row or a measurement has said what it learned, and its end date is its own due.
    if closing && open && probe && close::zero_cites_chat(&note) {
        got.opts.entry("learned").or_insert_with(|| Value::String(note.clone()));
        if let Some(due) = row.get("due").and_then(Value::as_f64) {
            got.opts.entry("ended").or_insert_with(|| Value::String(crate::clock::iso(due).chars().take(10).collect()));
        }
    }
    // Only the CLI rejects a bad optional cause. Report it before the command, never in
    // the ledger, even when the verdict or SEEN check stops us before the writer.
    let cause_fault = || close_cause_refusal(flag(&got.opts, "cause")).filter(|_| door == Door::Cli)
        .map_or(String::new(), |why| format!(" Also: {why}."));
    if closing && open && probe && verdict_of(&got.opts).is_none() {
        let why = if verb == "close" { close::owed_close(t, row, &got.opts, &note, &cause_fault()) } else { close::PROBE_VERDICT_OWED.to_owned() };
        say.gate = close::Gate::Probe;
        return Ok(say.fail(2, &format!("fab task close: {why}")));
    }
    if closing && open {
        if let Err(why) = close::second_time_runs(t, row, &note) {
            return Ok(say.fail(2, &format!("fab task {verb}: {why}")));
        }
    }
    let decision = if !st.strict_close || !closing {
        None
    } else if !open {
        // Even an idempotent retry must not close a row reopened before the writer lock. A retry of this seat's own saved
        // close, note for note, owes no fresh commit proof when that close was zero-commit: only the exact saved note and
        // closer count, so a retry can never swap in new evidence.
        let saved = row.get("closed").is_some_and(|c| {
            c.get("by").and_then(Value::as_str) == Some(by) && c.get("why").and_then(Value::as_str) == Some(note.as_str())
        });
        let zero_commit = saved && close::zero_reason(&note);
        Some(close::Decision { row, proposal: None, way_out: String::new(), lead_word: None, zero_commit, confirms: false, project: None, self_close: None, expert_confirm: None, look: None })
    } else {
        match close::decide(t, close::CloseDoor { st: &st, cwd, legacy: home == Home::Legacy }, row, caller, by, &note, &got.opts) {
            Ok(d) => Some(d),
            Err(why) => {
                let mut why = why;
                if verb == "close"
                    && !why.contains(selfclose::NOT_LIVE_WAY)
                    && !why.contains("a different close proposal is pending")
                    && !close::is_who_refusal(&why)
                    && !close::faults_the_note(&why)
                {
                    let tail = close::refusal_tail(&got.opts, probe);
                    if let Some((fault, command)) = why.rsplit_once(" Ready: fab task close ")
                        .filter(|_| why.ends_with(&shlex_quote(close::SEEN_BLANK)))
                    {
                        // The SEEN judge already chose the commit (possibly the row's own).
                        why = format!("{fault}{} Ready: fab task close {command}", cause_fault());
                        if let Some(flags) = tail { why.push(' '); why.push_str(&flags); }
                    } else if !why.contains("Ready: ") {
                        why.push_str(&cause_fault());
                        let sha = close::first_close_sha(&t.chat_dir(), &close::own_words(row, &note));
                        let repair = close::refusal_note(row, &note, &mut why);
                        let typed = got.text.iter().map(|w| shlex_quote(w)).collect::<Vec<_>>().join(" ");
                        let bare = close::ready_for_note(row, repair, sha.as_deref(), None);
                        if bare != format!("Ready: fab task close {id} {typed}") {
                            why = format!("{why} {bare}");
                            if let Some(flags) = tail { why.push(' '); why.push_str(&flags); }
                        }
                    }
                }
                return Ok(say.fail(2, &format!("fab task {verb}: {why}")));
            }
        }
    };
    // The row's own criteria, quoted in the note, are neither a citation nor evidence (`close::own_words`).
    let own = if verb == "close" || verb == "observed" { close::own_words(row, &note) } else { String::new() };
    let mut proof_note = if closing {
        close::first_close_sha(&t.chat_dir(), &own)
            .map(|sha| if sha.bytes().all(|b| b.is_ascii_digit()) { format!("commit {sha}") } else { sha })
            .unwrap_or_else(|| own.clone())
    } else {
        own.clone()
    };
    if let Some(sc) = decision.as_ref().and_then(|d| d.self_close.as_ref()) {
        let existing = text::cited(&proof_note);
        let mut extra: Vec<&str> = Vec::new();
        if let Some(shas) = sc.get("shas").and_then(Value::as_array) {
            extra.extend(shas.iter().filter_map(Value::as_str));
        } else if let Some(sha) = sc.get("sha").and_then(Value::as_str) {
            extra.push(sha);
        }
        for sha in extra {
            if !existing.iter().any(|c| sha.starts_with(c) || c == sha) {
                if !proof_note.is_empty() {
                    proof_note.push(' ');
                }
                proof_note.push_str(sha);
            }
        }
    }
    let proof = if !decision.as_ref().is_some_and(|d| d.zero_commit) && text::commit_cited(&proof_note) {
        use crate::commitproof::{commit_proof, Purpose};
        let git = crate::git::Git { timeout: st.git_timeout };
        let purpose = match &decision {
            None => Purpose::Observation,
            Some(d) if d.look.is_some() => Purpose::LeadReview,
            Some(d) if d.self_close.is_some() => Purpose::Close,
            Some(d) if !open || d.lead_word.is_some() || d.confirms || d.proposal.is_some() || row.contains_key("close_proposal") => Purpose::LeadReview,
            Some(_) => Purpose::Close,
        };
        match commit_proof(t, row, &proof_note, cwd, flag(&got.opts, "repo"), &st, &git, purpose, Some(by)) {
            Ok(Some(proof)) => Some(proof),
            // Every cited token was a posted chat row: a close the zero-commit door already passed owes no commit.
            Ok(None) if decision.as_ref().is_some_and(|d| d.zero_commit) => None,
            Ok(None) => {
                say.gate = close::Gate::NoCommit;
                let next = if verb == "close" {
                    let mut why = format!(" A chat row is not a commit; if it met the criterion, use met-by chat:ROW.{}", cause_fault());
                    let repair = close::refusal_note(row, &note, &mut why);
                    let ready = close::ready_for_note(row, repair, None, close::refusal_tail(&got.opts, probe).as_deref());
                    format!("{why} {} {ready}", close::abandon_hint(&id))
                } else { format!(" {}", close::other_ends(&id)) };
                return Ok(say.fail(2, &format!("fab task {verb}: no verified commit.{next}")));
            }
            Err(why) if verb == "close" => {
                say.gate = close::Gate::Proof;
                let mut extra = cause_fault();
                let repair = close::refusal_note(row, &note, &mut extra);
                let tail = close::refusal_tail(&got.opts, probe);
                let cited = text::cited(&proof_note);
                let sha = cited.first().map(String::as_str);
                let next = close::citation_way_on(t.root(), &st, row, by, repair, sha, &why, tail.as_deref())
                    .unwrap_or_else(|| format!("{} {}", close::abandon_hint(&id), close::ready_for_note(row, repair, None, tail.as_deref())));
                return Ok(say.fail(2, &format!("fab task {verb}: {why}{extra} {next}")));
            }
            Err(why) => {
                say.gate = close::Gate::Proof;
                return Ok(say.fail(2, &format!("fab task {verb}: {why}")));
            }
        }
    } else { None };
    // The stand-down of a routed row asks the caller's grant again under the ledger's lock, as the native write does under the record's.
    let recheck = (proof.is_some() || decision.is_some() || verb == "standdown").then_some(raw_caller).flatten();
    // THE RANK THE DOOR MINTS (the sig-v2 epistemic-rank port): decided here, from the door and the proved caller
    // alone — never from anything the request carries. The machine door measured; the CLI door told, or ruled for
    // the owner/lead close over another seat's row. Every write restamps it, so a rank a record carries never
    // survives a seat's own write.
    let machine = door == Door::Machine;
    let observed_rank = if machine { "measured" } else { "told" };
    let closed_rank = if machine { "measured" } else if closing { close::close_rank(t.root(), &st, row, by) } else { "told" };
    let mut auth_refusal: Option<Refusal> = None;
    let mut state_change: Option<(Row, String, String)> = None;
    let mut not_done = false;
    let mut tell_owner: Option<(String, String)> = None;
    // Read before the record is held: the owner's cards are behind their own lock.
    let answered = verb == "update" && crate::update::labels_asked(&got) && t.row(&id)?.is_some_and(|row| crate::owner::answered(t, &row).unwrap_or(false));
    let look_check = (verb == "comment" && crate::close_proposal::can_apply_look_comment(row))
        .then(|| close::look_check_for(t, &st, row, by));
    let file_look = (verb == "comment" && amend_note(verb, &got).contains("git ")).then(|| {
        selfclose::file_look(t.root(), &crate::git::Git { timeout: st.git_timeout }, &checkouts(row), row, &amend_note(verb, &got))
    });
    let self_close_offer = (verb == "comment" && crate::resident::liveseen::is_proved_seen_comment(row, &amend_note(verb, &got)) && !closed(row))
        .then(|| selfclose::close_offer(t, t.root(), &st, row, by, &amend_note(verb, &got)))
        .flatten();
    let done = match (home, rows.as_deref()) {
        (Home::Legacy, Some(rows)) => legacy_write(t, &st, rows, verb, &id, by, &got, fold, proof, recheck, roster, &mut auth_refusal, decision.as_ref(), observed_rank, helper, &mut state_change, &mut not_done),
        _ => crate::custody::Store::open(t.root(), &st).task_write(&id, by, verb, || {
            t.with_record_write(by, |record| {
                record.refresh()?;
                let done = match verb {
                    "claim" => claim(record, &id, by, &got.opts),
                    "standdown" => {
                        if let Err(refusal) = raw_caller.ok_or_else(|| Refusal::new("authentication_required"))
                            .and_then(|raw| roster.authorize(raw, "events.append"))
                        {
                            let reason = refusal.reason.to_owned();
                            auth_refusal = Some(refusal);
                            return Err(reason);
                        }
                        crate::update::standdown(record, &id, by, &got, caller.project_id)
                    }
                    "update" => {
                        let (done, tell) = crate::update::update(record, &id, by, &got, caller.project_id, roster, answered, helper)?;
                        tell_owner = tell;
                        Ok(done)
                    }
                    _ => amend(record, verb, &id, by, &got, caller, recheck, roster, &mut auth_refusal, fold, proof, decision.as_ref(), observed_rank, closed_rank, door, helper, look_check.as_ref(), file_look, close_is_change, self_close_offer, &mut state_change),
                }?;
                let wrote = matches!(done, Done::Wrote(_) | Done::NotDone(_));
                Ok((done, wrote))
            })
        }),
    };
    if let Some(refusal) = auth_refusal {
        return Err(TaskError::Refused(refusal));
    }
    if let Some(d) = decision.as_ref().filter(|d| done.is_ok() && d.proposal.is_some()) {
        say.code = 3;
        let wait_why = d.proposal
            .as_ref()
            .and_then(|p| p.get("wait_reason"))
            .and_then(Value::as_str)
            .map(|why| format!("{why}; "))
            .unwrap_or_default();
        let read_back = t.row(&id).ok().flatten().map_or_else(String::new, |back| match s(&back, "state") {
            "" => s(&back, "status").to_owned(),
            st => st.to_owned(),
        });
        let state = if read_back.is_empty() { String::new() } else { format!("the record reads back: {read_back}; ") };
        let said = format!("{id} is a proposal, not a close; {wait_why}another expert of the project must repeat the close with the same evidence; {state}{}", d.way_out);
        say.out(&said);
        // Both ledgers have released their writers. A repeated proposal did not publish anything.
        if matches!(done, Ok(Done::Wrote(_))) {
            if let Some(poster) = t.folds.poster.get() {
                if let Err(why) = poster.post(crate::close_proposal::PUBLISHED, &id, Value::Null) {
                    eprintln!("{id}: proposal wake failed; the scheduled look still stands: {why}");
                }
            }
        }
        if let Some(line) = crate::close_proposal::wake_lead(t, row, d.project.as_deref(), &id, &said) {
            say.out(&line);
        }
        return Ok(say);
    }
    match done {
        Ok(Done::Wrote(mut message)) => {
            // Native claims already moved custody in the same transaction as the append.
            if home == Home::Legacy && verb == "claim" {
                let _ = t.with_custody(|c| c.actuator().moved(&id, by));
            }
            if home == Home::Native {
                if verb == "update" && !crate::update::clock_asked(&got) {
                    if let Some(notice) = crate::automeld::after_native(t, &st, &id, verb, by) {
                        message.push_str("\n  ");
                        message.push_str(&notice);
                    }
                } else if verb == "claim" {
                    let _ = crate::automeld::after_native(t, &st, &id, verb, by);
                }
            }
            if let Some((owner, dm_text)) = tell_owner {
                message.push_str("\n  ");
                message.push_str(&crate::handoff::post_with(t, &owner, &dm_text));
            }
            if verb == "comment" && note.lines().any(|l| l.trim_start().starts_with("UNBLOCKED:")) {
                let refused = t.row(&id).ok().flatten().and_then(|row| crate::actuator::word_block(&row, t.root()).ok().flatten()).and_then(|b| b.refused_unblock_by);
                if refused.as_deref() == Some(by) {
                    message.push_str("\n  stored, but it lifts nothing: this row stays BLOCKED. Only the row's owner, its lead, its project's lead, the integrator, or the owner may lift it.");
                }
            }
            if verb == "comment" {
                for line in crate::comment_ask::notify_comment(t, roster, row, &id, by, &note, machine) {
                    message.push_str("\n  ");
                    message.push_str(&line);
                }
                let git = crate::git::Git { timeout: st.git_timeout };
                let places = crate::brief::cited_places(&note);
                for line in crate::brief::verify_cited_places(&checkouts(row), &git, &places, &note, "the comment went in") {
                    message.push_str("\n  ");
                    message.push_str(&line);
                }
                for line in crate::brief::case_witness_notes(&note) {
                    message.push_str("\n  ");
                    message.push_str(&line);
                }
            }
            if let Some((changed_row, old_state, new_state)) = state_change {
                crate::owner::asks::notify_owner_ask_task_state(
                    t.root(),
                    t.chat.as_ref(),
                    &changed_row,
                    &old_state,
                    &new_state,
                    by,
                    &note,
                );
            }
            for line in closing.then(|| close::open_cases(row)).into_iter().flatten() {
                message.push_str("\n  ");
                message.push_str(&line);
            }
            say.out(&message);
        }
        Ok(Done::Unchanged(line)) => {
            say.out(&line);
        }
        Ok(Done::NotDone(why)) | Ok(Done::NotDoneUnchanged(why)) => {
            say.code = 3;
            say.out(&why);
        }
        Err(e) => {
            say.gate = close::Gate::Writer;
            return Ok(say.fail(2, &format!("fab task {verb}: {e}")));
        }
    }
    Ok(say)
}

#[allow(clippy::too_many_arguments)]
fn legacy_write(
    t: &Tasks, st: &Settings, rows: &crate::union::Rows, verb: &str, id: &str, by: &str, got: &argv::Parsed,
    fold: Option<Result<(), String>>, proof: Option<Value>, recheck_caller: Option<&Value>, roster: &dyn Roster,
    auth_refusal: &mut Option<Refusal>, decision: Option<&close::Decision<'_>>, observed_rank: &'static str,
    helper: Option<&str>, state_change: &mut Option<(Row, String, String)>, not_done: &mut bool,
) -> Result<Done, String> {
    let paths = crate::union::Paths::of(st)?;
    let (ledger, held) = legacy::home(rows, &paths, id)?;
    let mut write = legacy::Write::new(verb, id, by, got, crate::settings::QA_LABEL, fold, proof)?;
    write.observed_rank = observed_rank;
    write.checked = decision.is_some_and(|d| d.checked(&amend_note(verb, got)));
    write.helper = helper.map(str::to_owned);
    let mut committed_row: Option<Row> = None;
    let mut prev_state = String::new();
    let wrote = t.legacy_amend(st, &ledger, &held, |prev| {
        prev_state = match s(prev, "state") { "" => s(prev, "status"), st => st }.to_owned();
        check_readmit(recheck_caller, roster, auth_refusal)?;
        // A stand-down asks the task edit grant of the signed caller as well, as the native write does (fenced): never of none.
        if verb == "standdown" {
            if let Err(refusal) = recheck_caller.ok_or_else(|| Refusal::new("authentication_required"))
                .and_then(|raw| roster.authorize(raw, "events.append"))
            {
                let reason = refusal.reason.to_owned();
                *auth_refusal = Some(refusal);
                return Err(reason);
            }
        }
        if verb == "update" && !crate::update::ref_asked(got).is_empty() {
            let refs = crate::update::ref_asked(got);
            if !crate::update::may_correct(t.root(), st, prev, by)
                && !crate::update::may_add_mood_ref(t.root(), st, prev, by, &refs)
            {
                return Err(format!("only the row's owner, its project's lead or the integrator may correct {id}'s ref"));
            }
            if !legacy::open(prev) {
                return Err(format!("{id} is {}; its ref is stopped", s(prev, "status")));
            }
        }
        if verb == "standdown" {
            let maker = t.with_record(|r| Ok(r.maker(&held).map(str::to_owned))).ok().flatten();
            crate::update::may_touch_hold_with(t.root(), st, prev, by, crate::update::end_asked(got).is_some(), maker.as_deref())?;
        }
        if let Some(d) = decision {
            d.check(prev, !rows.aliases.is_empty())?;
            if let Some(proposal) = &d.proposal {
                if prev.get("close_proposal") == Some(proposal) { return Ok(None); }
                let mut next = legacy::derived(prev, now());
                next.insert("close_proposal".into(), proposal.clone());
                return Ok(Some(next));
            }
        }
        let mut next = write.change(prev, &ledger, t.root(), st)?;
        if let Some(row) = next.as_mut() {
            if !legacy::open(row) {
                close::settle(row, decision, crate::settings::QA_LABEL);
            }
            if verb == "claim" || (verb == "update" && !crate::update::clock_asked(got)) {
                crate::automeld::prepare(row, verb, by, st);
            }
            committed_row = Some(row.clone());
        }
        Ok(next)
    })?;
    let mut message = write.answer(wrote);
    if wrote {
        if let Some(committed) = committed_row.as_ref() {
            let next_state = match s(committed, "state") { "" => s(committed, "status"), st => st };
            if !prev_state.is_empty() && !next_state.is_empty() && prev_state != next_state {
                *state_change = Some((committed.clone(), prev_state, next_state.to_owned()));
            }
        }
    }
    if wrote && (verb == "claim" || (verb == "update" && !crate::update::clock_asked(got))) {
        if let Some(committed) = committed_row.as_ref() {
            let target = crate::automeld::LegacyTarget { ledger: &ledger, held: &held, rid: id };
            if let Some(notice) = crate::automeld::after_legacy(t, st, &target, committed, verb, by) {
                message.push_str("\n  ");
                message.push_str(&notice);
            }
        }
    }
    *not_done = write.not_closed;
    if write.not_closed {
        let read_back = t
            .union_rows(st)
            .ok()
            .and_then(|rows| rows.get(id).cloned())
            .map_or_else(String::new, |back| match s(&back, "state") {
                "" => s(&back, "status").to_owned(),
                st => st.to_owned(),
            });
        let state = if read_back.is_empty() { String::new() } else { format!("; the record reads back: {read_back}") };
        message.push_str(&state);
        return Ok(Done::NotDone(message));
    }
    Ok(if wrote { Done::Wrote(message) } else { Done::Unchanged(said(&format!("fab task {verb}"), &message)) })
}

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
        let rec = r.full(id)?.ok_or_else(|| format!("no follow-through record {id}"))?;
        if closed(&rec) {
            return Err(format!("{id} is {}; nothing to claim", s(&rec, "state")));
        }
        let refs: Vec<Value> = rec.get("refs").and_then(Value::as_array).cloned().unwrap_or_default();
        if let Some(held) = refs.iter().filter_map(Value::as_str).find(|r| r.starts_with(CLAIM_REF)) {
            let holder = &held[CLAIM_REF.len()..];
            if holder.to_lowercase() == by.to_lowercase() {
                crate::fromoutside::hand_to(r.root(), &rec, by);
                return Ok(Done::Unchanged(said("fab task claim", &format!("claimed by you ({held})"))));
            }
            return Err(format!("{id} is claimed by {holder} ({held}); a second taker is refused (--force --reason TEXT takes it)"));
        }
        if refs.len() >= REFS_MAX {
            return Err(format!("{id} carries {} refs, the most a record holds", refs.len()));
        }
        let mut row = rec.clone();
        let mut refs = refs;
        refs.push(Value::from(format!("{CLAIM_REF}{}", field(by))));
        row.insert("refs".into(), Value::Array(refs));
        if crate::record::owner_of(&rec).is_empty() {
            row.insert("owner".into(), Value::from(field(by)));
        }
        row.insert("rev".into(), Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1));
        let note = if because.is_empty() { format!("claimed by {by}") } else { because.clone() };
        crate::resident::after::begin(&mut row, now());
        crate::fromoutside::taken_up(&mut row, r.root(), by, None);
        stamp(&mut row, "claim", by, Value::from(note), now());
        crate::automeld::prepare(&mut row, "claim", by, &r.settings);
        let published = r.publish(row, Expect::Row(&rec))?;
        crate::fromoutside::hand_to(r.root(), &published, by);
        Ok(Done::Wrote(format!("{id} is yours (claimed:{})", field(by))))
    })
}

/// Called under the custody lock. The record lock refreshes the witness after waiting for any writer.
fn force_witness(t: &Tasks, id: &str) -> Result<Value, String> {
    t.with_record(|record| record.locked(|r| Ok(r.full(id)?.map(Value::Object).unwrap_or(Value::Null))))
}

pub(crate) fn may_force(t: &Tasks, st: &Settings, rec: &Row, force: &crate::override_door::Force) -> Result<Option<String>, String> {
    let project = tagged_project(rec);
    let lead = project.and_then(|p| t.project_lead(p).ok());
    crate::override_door::authorize(force, project, &st.override_force_by, lead.as_deref(), &crate::owner::owner_names(st), false)?;
    Ok(lead)
}

/// An earlier force intent on this row, settled one way or the other before another may start.
pub(crate) fn recover_prepared(t: &Tasks, id: &str, rid: &str) -> Result<Result<(), String>, String> {
    let recovered = t.with_custody(|c| c.actuator().recover_force(rid, || force_witness(t, id)))?;
    if matches!(recovered["state"].as_str(), Some("committed" | "undone")) {
        return Ok(Ok(()));
    }
    Ok(Err(format!("UNKNOWN: earlier force intent unresolved: {}", recovered["why"].as_str().unwrap_or(""))))
}

/// One forced move of a row past `old`: `kind` is `claim` (the exclusive mark) or `owner` (`fleet step --owner`).
pub(crate) struct Forced<'a> {
    pub(crate) id: &'a str,
    pub(crate) by: &'a str,
    pub(crate) to: &'a str,
    pub(crate) old: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) force: &'a crate::override_door::Force,
    pub(crate) lead: Option<&'a str>,
    pub(crate) lease: Option<&'a str>,
    pub(crate) approve: bool,
}

/// A proposal and the command that commits it, or a move made and the command that puts the row back.
pub(crate) enum Moved {
    Proposed(String),
    Done { undo: String },
}

pub(crate) fn force_move(t: &Tasks, ask: &Forced<'_>, rec: &Row, source: &std::path::Path, planned: Row) -> Result<Result<Moved, String>, String> {
    let (id, to, old) = (ask.id, ask.to, ask.old);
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
            to,
            ask.force,
            Some(old),
            ask.lead,
            ask.kind,
            undo,
            Some(native),
            || t.with_record(|r| {
                held = Some(r.writer_guard()?);
                r.refresh()?;
                Ok(r.full(id)?.map(Value::Object).unwrap_or(Value::Null))
            }),
            ask.lease,
            ask.approve,
            None,
            Some(ask.by),
        )
    })?;
    match forced["state"].as_str() {
        Some("proposed") => return Ok(Ok(Moved::Proposed(forced["apply"].as_str().unwrap_or("").to_owned()))),
        Some("acted") => {}
        state => {
            return Ok(Err(format!(
                "the forced move was not recorded ({}: {}); nothing was written",
                state.unwrap_or("?"),
                forced["why"].as_str().unwrap_or("")
            )));
        }
    }
    let rid = forced["receipt_id"].as_str().unwrap_or("");
    let settled = t.with_custody(|c| {
        c.actuator().publish_and_settle_force(rid, id, to, |planned| {
            t.with_record(|record| record.locked(|r| r.publish(planned, Expect::Row(rec)).map(Value::Object)))
        })
    })?;
    if settled["state"] == "committed" {
        let _ = t.with_custody(|c| c.actuator().deliver(rid));
    } else {
        // A failed append can have landed. Recovery reads under custody and delivers only on proof of commit.
        let recovered = t.with_custody(|c| c.actuator().recover_force(rid, || force_witness(t, id)))?;
        if recovered["state"] != "committed" {
            let mut err = settled["why"].as_str().unwrap_or("forced move not committed").to_owned();
            if recovered["state"] != "undone" {
                err = format!("{err}; force recovery UNKNOWN: {}", recovered["why"].as_str().unwrap_or(""));
            }
            return Ok(Err(err));
        }
    }
    Ok(Ok(Moved::Done { undo: forced["override"]["undo"].as_str().unwrap_or("").to_owned() }))
}

fn claim_forced(t: &Tasks, mut say: Say, id: &str, by: &str, got: &argv::Parsed) -> Result<Say, TaskError> {
    let st = Settings::load(t.root())?;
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
        Ok((r.full(id)?, r.path().to_path_buf()))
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
    let lead = match may_force(t, &st, &rec, &force) {
        Ok(lead) => lead,
        Err(why) => return Ok(say.fail(2, &format!("fab task claim: {why}"))),
    };
    if let Some(rid) = prepared {
        if let Err(why) = recover_prepared(t, id, &rid)? {
            return Ok(say.fail(2, &format!("fab task claim: {why}")));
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
    crate::fromoutside::taken_up(&mut planned, t.root(), by, None);
    stamp(&mut planned, "claim", by, Value::from(note), now());
    crate::automeld::prepare(&mut planned, "claim", by, &st);
    let ask = Forced { id, by, to: &to, old, kind: "claim", force: &force, lead: lead.as_deref(), lease: lease.as_deref(), approve: switch(&got.opts, "apply") };
    let handed = planned.clone();
    match force_move(t, &ask, &rec, &source, planned)? {
        Ok(Moved::Proposed(apply)) => say.out(&format!("forced move of {id}: proposed, nothing was written; apply it with: {apply}")),
        Ok(Moved::Done { undo }) => {
            crate::fromoutside::hand_to(t.root(), &handed, by);
            let _ = crate::automeld::after_native(t, &st, id, "claim", by);
            say.out(&format!("{id} is yours (claimed:{to}), forced from {old}; {old} is fenced off it and told. Undo: {undo}"));
        }
        Err(why) => return Ok(say.fail(2, &format!("fab task claim: {why}"))),
    }
    Ok(say)
}

#[allow(clippy::too_many_arguments)]
fn amend(
    record: &mut Record, verb: &str, id: &str, by: &str, got: &argv::Parsed, caller: &Caller,
    recheck_caller: Option<&Value>, roster: &dyn Roster, auth_refusal: &mut Option<Refusal>,
    fold: Option<Result<(), String>>, proof: Option<Value>, decision: Option<&close::Decision<'_>>,
    observed_rank: &'static str, closed_rank: &'static str, door: Door, helper: Option<&str>,
    look_check: Option<&crate::close_proposal::LookCheck>,
    file_look: Option<Option<Vec<String>>>,
    close_is_change: bool,
    self_close_offer: Option<String>,
    state_change: &mut Option<(Row, String, String)>,
) -> Result<Done, String> {
    let note = amend_note(verb, got);
    let closing = verb == "close" || switch(&got.opts, "close");
    let stay_asked = switch(&got.opts, "open_children_stay");
    record.locked(|r| {
        check_readmit(recheck_caller, roster, auth_refusal)?;
        let current = r.full(id)?.ok_or_else(|| format!("no task {id} in the native record or the routed task union"))?;
        if s(&current, "kind") != "task" {
            return Err(format!("{id} moved while it was read; run it again"));
        }
        if let Some(scope) = current.get("scope").filter(|v| !v.is_null()) {
            if scope.as_str() != caller.project_id {
                return Err("task belongs to a different native identity scope".into());
            }
        }
        if note.trim().is_empty() {
            let what = if verb == "observed" { "evidence" } else { "text" };
            if verb == "close" {
                let extra = close_cause_refusal(flag(&got.opts, "cause")).filter(|_| door == Door::Cli)
                    .map_or(String::new(), |why| format!(" Also: {why}."));
                let ready = close::ready_for_note(&current, "", None, close::refusal_tail(&got.opts, false).as_deref());
                return Err(format!("a {verb} needs nonempty {what}.{extra} {ready}"));
            }
            return Err(format!("a {verb} needs nonempty {what}"));
        }
        if let Some(d) = decision { d.check(&current, false)?; }
        let now = now();
        let mut row = current.clone();
        let asker = crate::fromoutside::asker(r.root(), by, helper);
        let cause = flag(&got.opts, "cause");
        if cause.is_some() && !closing {
            return Err("--cause is read only on a close (close, or observed --close)".to_owned());
        }
        if let Some(c_why) = close_cause_refusal(cause).filter(|_| closing && door == Door::Cli) {
            let cited = text::cited(&close::own_words(&row, &note));
            let mut why = format!("{c_why}.");
            let repair = if verb == "close" { close::refusal_note(&row, &note, &mut why) } else { note.as_str() };
            let tail = (verb == "close").then(|| close::refusal_tail(&got.opts, false)).flatten();
            let ready = close::ready_for_note(&row, repair, cited.first().map(String::as_str), tail.as_deref());
            return Err(format!("{why} {ready}"));
        }
        let message;
        let (mut due_said, mut criteria_answer) = ("", String::new());
        let mut reopened_by_look = false;
        let mut held_close = false;
        if let Some(proposal) = decision.and_then(|d| d.proposal.as_ref()) {
            if row.get("criteria_goal").is_some_and(truthy) {
                return Err("criteria goals do not take task close proposals".into());
            }
            if row.get("close_proposal") == Some(proposal) {
                return Ok(Done::Unchanged(format!("unchanged proposal on {id}")));
            }
            row.insert("close_proposal".into(), proposal.clone());
            if let Some((repo, sha)) = close::live_wait(r.root(), &row, proposal, &fleetd_chat::store::resolve_chat_store(r.root(), None).chat_dir, r.settings.git_timeout) {
                let item = format!("live:{sha}");
                let mut after = crate::resident::after::items_of(&row);
                if !after.contains(&item.as_str()) {
                    after.push(item.as_str());
                    row.insert("after".into(), Value::from(after));
                    row.insert("after_repo".into(), Value::from(repo));
                    for key in ["after_freed", "after_begun"] {
                        row.remove(key);
                    }
                }
            }
            message = format!("proposed close on {id}{}", close::criteria_said(&row, by, &note).1);
        } else if verb == "comment" {
            let mut comments: Vec<Value> = row.get("comments").and_then(Value::as_array).cloned().unwrap_or_default();
            let guest_who = asker.as_ref().filter(|a| !a.member).map(|a| a.who.as_str());
            let text = crate::fromoutside::signed(&note, guest_who);
            if let Some(at) = comments.iter().rposition(|c| c.get("by").and_then(Value::as_str) == Some(by) && c.get("text").and_then(Value::as_str) == Some(text.as_str())) {
                return Ok(Done::Unchanged(said("fab task comment", &format!("unchanged {id} (comment {} carries this text)", at + 1))));
            }
            let mut entry = json!({"by": by, "text": text, "at": now});
            if let Some(h) = helper {
                entry.as_object_mut().unwrap().insert("helper".into(), Value::String(h.to_owned()));
            }
            comments.push(entry);
            row.insert("comments".into(), Value::Array(comments));
            if close_is_change {
                row.insert(crate::resident::liveseen::CLOSE_IS_THE_CHANGE.into(), Value::Bool(true));
            }
            match file_look {
                Some(Some(names)) => {
                    row.insert(crate::resident::liveseen::FILE_LOOK.into(), Value::from(names));
                }
                Some(None) => {
                    row.remove(crate::resident::liveseen::FILE_LOOK);
                }
                None => {}
            }
            // What a `BLOCKED: waits for ...` waits for, judged before the lock.
            let waits = crate::update::after_asked(got);
            if !waits.is_empty() {
                row.insert("after".into(), Value::from(waits));
                for key in ["after_freed", "after_begun", "after_repo"] { row.remove(key); }
                if let Some(repo) = flag(&got.opts, "after_repo") { row.insert("after_repo".into(), Value::from(repo)); }
            }
            if let Some(check) = look_check {
                match crate::close_proposal::apply_look_comment(&mut row, by, &note, now, check) {
                    crate::close_proposal::LookOutcome::Reopened { closer, reason } => {
                        reopened_by_look = true;
                        message = format!("reopened {id} (wrong end by {closer}): {reason} (set as next)");
                    }
                    crate::close_proposal::LookOutcome::Looked => {
                        message = format!("commented on {id} (look ended; look recorded by {by}; ended, look owed cleared)");
                    }
                    crate::close_proposal::LookOutcome::Waits { event } => {
                        message = format!("commented on {id} (look still owed; no wrong end counted; the look waits for: {event})");
                    }
                    crate::close_proposal::LookOutcome::EventCame => {
                        message = format!("commented on {id} (look still owed; event recorded by {by}; ready for look)");
                    }
                    crate::close_proposal::LookOutcome::Note => {
                        message = format!("commented on {id} (look still owed; kept as a note; to open the row again: NOT SEEN: WHAT YOU SAW)");
                    }
                    crate::close_proposal::LookOutcome::StillOwed { why } => {
                        message = format!("commented on {id} (look still owed: {why})");
                    }
                    crate::close_proposal::LookOutcome::None => {
                        if let Some(why) = crate::resident::liveseen::seen_lack(&row, &note) {
                            if crate::close_proposal::provisional_look_owed(&row) {
                                message = format!("stored, look still owed (does not count yet: {why})\n  fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'");
                            } else {
                                message = format!("stored, but it does not count yet: {why}\n  fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'");
                            }
                        } else {
                            message = format!("commented on {id}");
                        }
                    }
                }
            } else if let Some(why) = crate::resident::liveseen::seen_lack(&row, &note) {
                message = format!("stored, but it does not count yet: {why}\n  fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'");
            } else {
                message = match self_close_offer {
                    Some(offer) => format!("commented on {id}\n{offer}"),
                    None => format!("commented on {id}"),
                };
            }
        } else {
            let observed = obj(&row, "observed");
            if closed(&row) {
                let same_observation = observed.is_some_and(|o| s(o, "by") == by && s(o, "evidence") == note);
                if s(&row, "state") == "done" && (verb == "close" || same_observation) {
                    return Ok(Done::Unchanged(said(&format!("fab task {verb}"), &format!("unchanged {id}"))));
                }
                let way = if crate::close_proposal::can_apply_look_comment(&row) {
                    format!(". Your look is a comment: fab task comment {id} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'")
                } else {
                    String::new()
                };
                return Err(format!("task is already {}; nothing was recorded{way}", s(&row, "state")));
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
            let qa = crate::settings::QA_LABEL.to_owned();
            let asked = obj(&row, "qa_close").cloned().unwrap_or_default();
            let stay = if closing { stay_asked } else { asked.get("open_children_stay") == Some(&Value::Bool(true)) };
            let children = if closing { open_children(r, id) } else { Vec::new() };
            if !children.is_empty() && !stay {
                return Err(format!("open sub-tasks: {}; close them first or explicitly use --open-children-stay", children.join(", ")));
            }
            let held = if verb == "close" && !qa.is_empty() { hold_why(&row, &note, fold.as_ref(), proof.is_some() || decision.is_some_and(|d| d.checked(&note))) } else { None };
            let mut labels: Vec<Value> = row.get("labels").and_then(Value::as_array).cloned().unwrap_or_default();
            let has_qa = labels.iter().any(|l| l.as_str() == Some(qa.as_str()));
            if let Some(why) = held {
                held_close = true;
                if has_qa && s(&asked, "reason") == note && (asked.get("open_children_stay") == Some(&Value::Bool(true))) == stay {
                    let read_back = s(&row, "state");
                    return Ok(Done::NotDoneUnchanged(said("fab task close", &format!("unchanged {id}; {qa}; the record reads back: {read_back}"))));
                }
                if !has_qa {
                    labels.push(Value::from(qa.as_str()));
                }
                row.insert("labels".into(), Value::Array(labels));
                row.insert("qa_close".into(), json!({"reason": note, "why": why, "ts": now, "by": by, "open_children_stay": stay}));
                message = format!("{id} is {qa}, not closed: {why}; record a check with fab task observed {id} --evidence {} --close{}", shlex_quote(&note), owed_verdict_flags(&row));
            } else {
                if verb == "observed" {
                    let mut observed = json!({"evidence": note, "by": by, "ts": now, "owner": land.get("owner"),
                        "land": land.get("land"), "sha": land.get("sha"), "rank": observed_rank});
                    if let Some(proof) = &proof {
                        observed["commit"] = proof.clone();
                    }
                    if door == Door::Machine {
                        if let Some(act) = crate::record::answer_stamp(&current) {
                            observed["prior_act"] = json!({"by": act.get("by"), "at": act.get("at")});
                        }
                    }
                    row.insert("observed".into(), observed);
                    if close::reverted(observed_rank, &note) {
                        row.remove("close_proposal");
                    }
                    if row.contains_key("labels") {
                        labels.retain(|l| qa.is_empty() || l.as_str() != Some(qa.as_str()));
                        row.insert("labels".into(), Value::Array(labels));
                    }
                    row.remove("qa_close");
                }
                if closing {
                    row.insert("state".into(), Value::from("done"));
                    let mut shut = json!({"why": note, "by": by, "at": now, "rank": closed_rank});
                    if let Some(proof) = decision.and_then(|d| d.self_close.as_ref()) {
                        shut["self_close"] = proof.clone();
                    }
                    if let Some(confirm) = decision.and_then(|d| d.expert_confirm.as_ref()) {
                        shut["expert_confirm"] = confirm.clone();
                    }
                    if let Some(look) = decision.and_then(|d| d.look.as_ref()) {
                        shut["look"] = look.clone();
                    }
                    let (criteria, criteria_said) = close::criteria_said(&row, by, &note);
                    if !criteria.is_empty() {
                        shut["criteria"] = json!(criteria);
                    }
                    row.insert("closed".into(), shut);
                    if let Some((learned, ended)) = verdict_of(&got.opts) {
                        row.insert("verdict".into(), json!({"learned": learned, "ended": ended, "by": by, "at": now}));
                    }
                    if row.get("scale_task").is_none() && crate::verdict_due::closes_scale(&row) {
                        if let Some(child) = crate::verdict_due::open_scale_task(r, id, &row, by, now)? {
                            row.insert("scale_task".into(), Value::from(child));
                        }
                    }
                    if let Some(truth) = crate::duetruth::of(&row, now, cause) {
                        row.insert("due_truth".into(), truth);
                    }
                    let late = crate::duetruth::is_late(&row, now);
                    if late && cause.is_none() {
                        due_said = " (late, no cause named)";
                    } else if !late && cause.is_some() {
                        due_said = " (--cause is kept only on a late close; this close is not late)";
                    }
                    criteria_answer = criteria_said;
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
                    close::settle(&mut row, decision, &qa);
                    match close::dropped_by_shape(&row, &note) {
                        Some(why) => { row.insert("dropped_because".into(), Value::from(why)); }
                        None => { row.remove("dropped_because"); }
                    }
                    if !children.is_empty() {
                        row.insert("open_children_at_close".into(), json!(children));
                    }
                }
                // A close on the project lead's word over a row that names no path of its own: a machine proof of an unpathed row
                // does not exist, so the answer says what that is worth and the row keeps the one line beside the close it just
                // made. No new refusal, and a scoped row proves and says nothing.
                let on_word = closing
                    && proof.is_some()
                    && decision.is_some_and(|d| d.lead_word.is_some())
                    && !crate::commitproof::has_close_scope(r.root(), &r.settings, &current, None, flag(&got.opts, "repo"));
                if on_word {
                    row.insert("closed_on_word".into(), json!(crate::commitproof::ON_YOUR_WORD));
                }
                let mut said = if on_word { format!(" ({})", crate::commitproof::ON_YOUR_WORD) } else { String::new() };
                if closing {
                    if let Some(look) = decision.and_then(|d| d.look.as_ref()) {
                        if look.get("state").and_then(Value::as_str) == Some(crate::close_proposal::ENDED_LOOK_OWED) {
                            if let Some(ev) = look.get("look_event").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                said.push_str(&format!(" ({}; waits for: {ev})", crate::close_proposal::ENDED_LOOK_OWED));
                            } else {
                                said.push_str(&format!(" ({})", crate::close_proposal::ENDED_LOOK_OWED));
                            }
                        }
                    }
                }
                message = format!("{}{id}{said}{due_said}{criteria_answer}", match (closing, verb) {
                    (true, "observed") => "observed and closed ",
                    (true, _) => "closed ",
                    _ => "observed ",
                });
            }
        }
        let event = if decision.is_some_and(|d| d.proposal.is_some()) {
            "close_proposal"
        } else if reopened_by_look {
            "reopen"
        } else {
            verb
        };
        if let Some(asker) = &asker {
            crate::fromoutside::mark(&mut row, asker);
        }
        stamp(&mut row, event, by, Value::from(note.as_str()), now);
        row.insert("rev".into(), Value::from(current.get("rev").and_then(Value::as_u64).unwrap_or(0) + 1));
        row.insert("touched".into(), Value::from(now));
        let old_state = s(&current, "state").to_owned();
        let new_state = s(&row, "state").to_owned();
        let changed = (old_state != new_state).then(|| row.clone());
        let published = r.publish(row, Expect::Row(&current))?;
        if let Some(changed_row) = changed {
            *state_change = Some((changed_row, old_state, new_state));
        }
        if !closing && is_use_event(event) {
            crate::verdict_due::stamp_verdict_due(r, id, by, now)?;
        }
        if held_close {
            let read_back = match s(&published, "state") {
                "" => s(&published, "status").to_owned(),
                st => st.to_owned(),
            };
            return Ok(Done::NotDone(format!("{message}; the record reads back: {read_back}")));
        }
        Ok(Done::Wrote(message))
    })
}

/// Whether a ledger event kind reads as one distinct successful use of a work artifact (the same set
/// `verdict_due::USE_KINDS` counts): observed, claim, handoff, update, place. Lifecycle writes (add,
/// comment) and the close itself are not uses, so they never make a verdict due.
fn is_use_event(ev: &str) -> bool {
    crate::verdict_due::is_use(ev)
}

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

pub(crate) fn bare_verdict(note: &str, row: &Row) -> bool {
    text::bare_verdict(note)
        && !row
            .get("comments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|c| text::specific(c.get("text").and_then(Value::as_str).unwrap_or("")))
}

pub(crate) fn row_evidence(row: &Row) -> bool {
    ["observed", "landed", "qa_close"]
        .iter()
        .any(|k| row.get(*k).is_some_and(Value::is_object))
}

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

fn close_cause_refusal(cause: Option<&str>) -> Option<String> {
    cause.filter(|c| !crate::duetruth::cause_ok(c)).map(|bad| {
        format!("--cause {bad} is not one of {}", crate::duetruth::CAUSES.join(", "))
    })
}

/// commit crate::commitproof found on the trunk, the seen-working record the hold would ask an `observed --close`
/// for, so it closes in one step. So is a lead's close that ends a pending proposal or is a `met-by` the door
/// passed (`close::Decision::checked`).
pub(crate) fn hold_why(row: &Row, reason: &str, fold: Option<&Result<(), String>>, proved: bool) -> Option<String> {
    if proved || close::is_owner_withdrawn(reason) {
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

fn fold_target_of(row: &Row) -> Option<String> {
    let shut = row.get("closed")?;
    if let Some(target) = shut.get("expert_confirm").and_then(|c| c.get("duplicate_of")).and_then(Value::as_str) {
        if full_task_id(target) {
            return Some(target.to_owned());
        }
    }
    let why = s(shut.as_object()?, "why");
    let rest = why.strip_prefix("duplicate-of ")?.trim_start();
    let id: String = rest.chars().take_while(|c| c.is_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')).collect();
    full_task_id(&id).then_some(id)
}

fn ended_as_duplicate(target: &str, distinct_from: Option<&str>, native: &Option<Row>, legacy: &Option<Row>, t: &Tasks, st: &Settings) -> Option<String> {
    let read_row = |id: &str| -> Option<Row> {
        let row = t.with_record(|r| { r.refresh()?; r.full(id) }).ok().flatten();
        let routed = if row.as_ref().is_some_and(|n| !closed(n)) {
            None
        } else {
            t.union_rows(st).ok().and_then(|rows| rows.get(id).cloned())
        };
        match legacy::pick(row.as_ref(), routed.as_ref()) {
            Home::Absent => None,
            Home::Native => row,
            Home::Legacy => routed,
        }
    };
    let mut seen: Vec<String> = Vec::new();
    let mut cur_row = match legacy::pick(native.as_ref(), legacy.as_ref()) {
        Home::Absent => return None,
        Home::Native => native.clone(),
        Home::Legacy => legacy.clone(),
    };
    for _ in 0..64 {
        let next = cur_row.as_ref().and_then(fold_target_of)?;
        if seen.contains(&next) || Some(next.as_str()) == distinct_from {
            let row = distinct_from.unwrap_or(target);
            return Some(format!(
                "{target} ended as a duplicate of {next}, which is the row this close names; two rows cannot end as \
                 duplicates of each other, or both end with the work undone. Close {row} on its own change, or fold it \
                 into a row that ended with a commit or a measurement."
            ));
        }
        seen.push(next.clone());
        cur_row = read_row(&next);
        cur_row.as_ref()?;
    }
    None
}

fn fold_verdict(t: &Tasks, st: &Settings, target: &str, distinct_from: Option<&str>) -> Result<(), String> {
    let unknown = |why: String| format!("the fold names {target}, whose record is UNKNOWN: {why}");
    let native = t.with_record(|r| {
        r.refresh()?;
        r.full(target)
    }).map_err(unknown)?;
    let legacy = if native.as_ref().is_some_and(|n| !closed(n)) {
        None
    } else {
        let rows = t.union_rows(st).map_err(|why| unknown(format!("the canonical task fold is UNKNOWN: {why}")))?;
        rows.get(target).cloned()
    };
    if let Some(why) = ended_as_duplicate(target, distinct_from, &native, &legacy, t, st) {
        return Err(why);
    }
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
            let said = list(rec, Say::default(), "list", &Map::new(), &[], &caller, Some(&empty_union()));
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

    /// danger: false-green: a row whose oldest comments were archived off it counts the ones still on it and points at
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
        assert!(door("show", &["task/1"]).stdout().contains("(last 5 shown; all: --json)"));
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
        assert!(outside::refused(&root, "seat-b", "task.close", &[], None).is_some(), "guest mark refuses task.close");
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
        assert!(outside::refused(&root, "seat-b", "task.close", &[], None).is_none(), "member mark allows task.close");
        assert!(outside::refused(&root, "seat-b", "identity.add", &[], None).is_some(), "member mark refuses identity.add");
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
        assert!(outside::refused(&root, "seat-b", "task.close", &[], None).is_some(), "degraded member mark refuses task.close");
        outside::ended(&root, "seat-b").unwrap();
        write_settings(json!([let_in]));

        // 4. Commenting and updating an own task in a marked turn also persists the mark;
        //    a member commenting on a guest task never upgrades it; a guest commenting on a member task downgrades it.
        run("seat-a", "add", &["comment target", "--act", "do it", "--due", "2h"]);
        run("seat-a", "add", &["update target", "--act", "do it", "--due", "2h"]);
        outside::hand(&root, "seat-a", member_mark.clone(), true).unwrap();
        run("seat-a", "comment", &["task/4", "please tweak the footer"]);
        run("seat-a", "update", &["task/5", "--priority", "P1", "--because", "member asked"]);
        run("seat-a", "comment", &["task/2", "member chiming in on guest task"]);
        outside::ended(&root, "seat-a").unwrap();
        assert!(run("seat-b", "show", &["task/4"]).contains("asked for by Mia of kite-club, a member there"));
        assert!(run("seat-b", "show", &["task/5"]).contains("asked for by Mia of kite-club, a member there"));
        assert!(run("seat-b", "show", &["task/2"]).contains("asked for by Ann, mail of ops, a guest there"), "member comment must not upgrade guest task");
        outside::hand(&root, "seat-a", guest_mark, true).unwrap();
        run("seat-a", "comment", &["task/4", "guest chiming in on member task"]);
        outside::ended(&root, "seat-a").unwrap();
        assert!(run("seat-b", "show", &["task/4"]).contains("asked for by Ann, mail of ops, a guest there"), "guest comment must downgrade member task");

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
        assert!(outside::refused(&root, "seat-b", "task.close", &[], None).is_some());
        outside::ended(&root, "seat-b").unwrap();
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
