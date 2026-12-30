//! The timer's pass also withdraws the chat asks whose every named task ended after they were written ([`end_asks`]).

use crate::git::{Git, How};
use crate::settings::{measured_checkout, Settings};
use crate::text::repr;
use crate::{argv, clock, record, Tasks, TaskUnion};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

const SCHEMA: &str = "fleet-stale-sweep/1";
const OPEN: [&str; 2] = ["open", "in_progress"];
const SENDER: &str = "stale-bot";
const FLAGS: [&str; 5] = ["--dry-run", "--apply", "--quiet", "--json", "--ensure-timer"];

const TRUNK_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const TRUNK_LOG_MAX: usize = 20_000;

const USAGE: &str = "usage: fleet stale sweep [--dry-run] [--apply] [--quiet] [--json] [--ensure-timer]
       fleet stale doctor
  One housekeeping pass over the open task rows: every row untouched past 3 days (259200s) is named in ONE
  digest per owner, posted to the alerts room, each line proposing a disposition (CONCUR keeps the row, OVERRULE
  says why). The pass writes no ledger row: it proposes and never cancels, closes or claims. --dry-run decides and
  writes nothing; --apply is the default; --quiet records the pass without posting. --ensure-timer reports the
  cadence the door renders (routes.json timers.stale); nothing installs itself here.";

fn lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_owned).collect()
}

fn refused(text: &str, rc: i32) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: lines(text), rc }
}

pub fn writes(words: &[String]) -> bool {
    words.len() >= 2 && words[0] == "stale" && words[1] == "sweep" && !argv::asks_help(words) && !words.iter().any(|w| w == "--dry-run")
}

pub fn command(tasks: &Tasks, st: &Settings, words: &[String]) -> CliAnswer {
    let args = &words[1.min(words.len())..];
    let answer = verb(tasks, st, args);
    if argv::asks_help(words) {
        as_help(answer)
    } else {
        answer
    }
}

fn as_help(answer: CliAnswer) -> CliAnswer {
    if answer.rc != 2 {
        return answer;
    }
    let mut text = Vec::new();
    for line in answer.lines.iter().chain(&answer.notes) {
        let mut line = line.clone();
        for ask in [" --help asks for usage", " -h asks for usage", "--help asks for usage", "-h asks for usage"] {
            line = line.replace(ask, "");
        }
        let line = line.trim_end();
        if !line.is_empty() && !line.ends_with(':') {
            text.push(line.find("usage:").map_or(line, |at| &line[at..]).to_owned());
        }
    }
    CliAnswer::out(0, text)
}

fn verb(tasks: &Tasks, st: &Settings, words: &[String]) -> CliAnswer {
    let sweeping = words.first().is_some_and(|w| w == "sweep") && !words[1..].iter().any(|w| w == "-h" || w == "--help");
    let mut unavailable = Vec::new();
    let mut rows = Default::default();
    let mut propose = false;
    if sweeping {
        match fold_read(st, tasks) {
            // `serve` ages the view itself; the routed union's rows are the same read's second half and stay unused here.
            Ok((view, _rows)) => (rows, propose) = (view, true),
            Err(why) => unavailable.push(format!(
                "task fold unread: {why}; the propose-dispatch half is closed on an unread fold, so nothing was proposed"
            )),
        }
    }
    let post = propose && !words.iter().any(|w| w == "--dry-run" || w == "--ensure-timer");
    let store = tasks.chat_store();
    serve(tasks.root(), &store, st, words, &rows, post, &unavailable)
}

fn serve(root: &Path, store: &fleetd_chat::ChatStore, st: &Settings, words: &[String], rows: &crate::union::View, post: bool, unavailable: &[String]) -> CliAnswer {
    if words.is_empty() || matches!(words[0].as_str(), "-h" | "--help" | "help") {
        return CliAnswer::out(0, lines(USAGE));
    }
    let (sub, rest) = (&words[0], &words[1..]);
    if sub != "sweep" {
        return match sub.as_str() {
            "doctor" if rest.is_empty() => doctor(root, st),
            "doctor" => refused(USAGE, 2),
            "redispatch" => refused("fleet stale redispatch is not served by this release: the sweep PROPOSES in the alerts room and never records a successor; reassign the row in `fab task` with the reviewer named there", 2),
            _ => refused(&format!("fleet stale: unknown subverb {} (want: sweep|doctor)\n{USAGE}", repr(sub)), 2),
        };
    }
    if let Some(bad) = rest.iter().find(|w| !FLAGS.contains(&w.as_str())) {
        return refused(&format!("fleet stale sweep: unknown flag {}\n{USAGE}", repr(bad)), 2);
    }
    let has = |flag: &str| rest.iter().any(|w| w == flag);
    if has("--apply") && has("--dry-run") {
        return refused("fleet stale sweep: --apply and --dry-run contradict each other — nothing was done", 2);
    }
    if has("--ensure-timer") {
        return CliAnswer::out(0, vec!["fleet stale sweep: the cadence is managed by fleet-stale-bot.timer (configured via timers.stale); nothing installs itself here".into()]);
    }
    if !st.stale_sweep {
        return CliAnswer::out(0, vec!["stale.sweep is off; nothing swept".into()]);
    }
    let dry = has("--dry-run");
    let poster = |owner: &str, text: &str, key: &str| post_digest(store, st, owner, text, key);
    let report = sweep(root, st, rows, clock::now(), !dry, has("--quiet"), post.then_some(&poster as &dyn Fn(&str, &str, &str) -> Result<bool, String>), unavailable);
    if has("--json") {
        return CliAnswer::out(if report.unavailable.is_empty() { 0 } else { 1 }, vec![pyjson::dumps_indented(&report.json(), 1)]);
    }
    let mut notes: Vec<String> = report.unavailable.iter().map(|why| format!("fleet stale sweep: source UNAVAILABLE — {why} (its rows are UNKNOWN, not fine)")).collect();
    notes.extend(report.failed.iter().map(|(owner, why)| format!("fleet stale sweep: digest to @{owner} FAILED to post: {why} — its rows stay unlatched and re-propose next sweep")));
    let rc = if (!report.unavailable.is_empty() && report.swept == 0) || !report.failed.is_empty() { 1 } else { 0 };
    CliAnswer { lines: report.lines(dry), notes, rc }
}

struct Item {
    id: String,
    owner: String,
    title: String,
    age_s: i64,
}

struct Late {
    id: String,
    owner: String,
    title: String,
    past_s: i64,
}

struct WaitPerson {
    id: String,
    owner: String,
    title: String,
    /// The person's name as the row states it.
    person: String,
    /// How long the row has stood with this wait, in seconds.
    age_s: i64,
}

fn stamp(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => clock::parse_stamp(s),
        _ => None,
    }
}

fn text_of(row: &Map<String, Value>, key: &str) -> String {
    match row.get(key) {
        Some(Value::String(s)) => s.trim().to_owned(),
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(other) => other.to_string(),
    }
}

fn aged<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, now: f64, bound: u64) -> (Vec<Item>, u64) {
    let (mut out, mut unmeasured) = (Vec::new(), 0);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if !OPEN.contains(&row.get("status").and_then(Value::as_str).unwrap_or("")) {
            continue;
        }
        let first = row.get("last_updated").filter(|v| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some(""));
        let Some(at) = stamp(first.or(row.get("ts"))) else {
            unmeasured += 1;
            continue;
        };
        let age = now - at;
        if age < bound as f64 {
            continue;
        }
        out.push(Item { id: id.clone(), owner: text_of(row, "owner"), title: text_of(row, "title"), age_s: age as i64 });
    }
    out.sort_by(|a, b| b.age_s.cmp(&a.age_s).then_with(|| a.id.cmp(&b.id)));
    (out, unmeasured)
}

/// A row's due is read the way its own clock reads it: a number as an instant, a stamp as its instant. A row with NO due
/// at all is neither late nor unread — an open row with no clock is what `fab task add`'s own `--recheck` answers, and
/// counting it either way would be reading a missing number as a fault. A due that IS there and does not read is the
/// unread one, counted and named. A row the fold answers as CLOSED is not late, in either record's word
/// (`crate::record::closed`: a native row's `state`, a routed row's `status`).
fn due_past<R: std::borrow::Borrow<Map<String, Value>>>(rows: &BTreeMap<String, R>, now: f64, bound: u64) -> (Vec<Late>, u64) {
    let (mut out, mut unread) = (Vec::new(), 0);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if crate::record::closed(row) {
            continue;
        }
        if fleetd_bones::row_block::after_wait(row).is_some() {
            continue;
        }
        let held = row.get("due").filter(|v| !matches!(v, Value::Null | Value::Bool(false)));
        let Some(due) = held.and_then(|v| stamp(Some(v))) else {
            // No due at all is not a fault; a due that is there and does not read is, and is counted.
            if held.is_some() {
                unread += 1;
            }
            continue;
        };
        let past = now - due;
        if past < bound as f64 {
            continue;
        }
        out.push(Late { id: id.clone(), owner: text_of(row, "owner"), title: text_of(row, "title"), past_s: past as i64 });
    }
    out.sort_by(|a, b| b.past_s.cmp(&a.past_s).then_with(|| a.id.cmp(&b.id)));
    (out, unread)
}

#[derive(Debug)]
struct Proposal {
    id: String,
    /// Who answers it: the project's authored lead, or the project itself when nobody is named to answer.
    who: String,
    proposed_by: String,
    /// How long the proposal has stood, in seconds.
    held_s: i64,
    /// How it is confirmed, or what makes a lead able to confirm it — the SAME words `fab task show` prints for this
    /// row (`crate::verbs::close::way_out`), never a second wording.
    command: String,
}

#[derive(Debug)]
struct Landed {
    id: String,
    owner: String,
    title: String,
    /// How long ago the naming commit reached the trunk, in seconds.
    age_s: i64,
    sha: String,
}

fn marked_waits(row: &Map<String, Value>) -> bool {
    row.get("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|r| r.starts_with("waits:"))
}

fn last_note(row: &Map<String, Value>) -> Option<f64> {
    let newest = row
        .get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| stamp(c.get("at")))
        .fold(None, |best: Option<f64>, at| Some(best.map_or(at, |b| b.max(at))));
    newest.or_else(|| ["created", "at", "ts"].iter().find_map(|k| stamp(row.get(*k))))
}

fn proposals<R: std::borrow::Borrow<Map<String, Value>>>(
    root: &Path,
    rows: &BTreeMap<String, R>,
    now: f64,
    reach_s: u64,
) -> (Vec<Proposal>, u64) {
    let (mut out, mut unled) = (Vec::new(), 0u64);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if crate::record::closed(row) || marked_waits(row) {
            continue;
        }
        let Some(proposal) = row.get("close_proposal").filter(|p| p.is_object()) else { continue };
        let at = stamp(proposal.get("at")).or_else(|| last_note(row)).unwrap_or(now);
        if now - at > reach_s as f64 {
            continue;
        }
        let project = crate::verbs::tagged_project(row);
        let key = project.and_then(|p| crate::custodyserve::project_key(root, Some(p)));
        let policy = fleetd_seats::team::home_policy(root);
        let team: Result<Option<fleetd_seats::team::Team>, String> = match (&key, &policy) {
            (Some(key), Ok(policy)) => fleetd_seats::team::team_of(root, key, policy),
            (Some(_), Err(why)) => Err(why.clone()),
            (None, _) => Ok(None),
        };
        let named = team.as_ref().ok().and_then(Option::as_ref).and_then(|t| t.lead());
        if named.is_none() {
            unled += 1;
        }
        out.push(Proposal {
            id: id.clone(),
            who: named.unwrap_or_else(|| project.unwrap_or("<no project>").to_owned()),
            proposed_by: proposal.get("by").and_then(Value::as_str).unwrap_or_default().to_owned(),
            held_s: (now - at).max(0.0) as i64,
            command: crate::verbs::close::way_out(root, row, project, &team, proposal),
        });
    }
    out.sort_by(|a, b| a.held_s.cmp(&b.held_s).then_with(|| a.id.cmp(&b.id)));
    (out, unled)
}

fn landed<R: std::borrow::Borrow<Map<String, Value>>>(
    rows: &BTreeMap<String, R>,
    commits: &[(String, f64, String)],
    now: f64,
    reach_s: u64,
) -> (Vec<Landed>, u64) {
    let (mut out, mut unread) = (Vec::new(), 0u64);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if crate::record::closed(row) || marked_waits(row) {
            continue;
        }
        let Some(note) = last_note(row) else {
            unread += 1;
            continue;
        };
        let Some((sha, at, _)) = commits.iter().find(|(_, _, msg)| crate::resident::rowclock::cites(msg, id)) else {
            continue;
        };
        if now - at > reach_s as f64 || *at <= note {
            continue;
        }
        out.push(Landed {
            id: id.clone(),
            owner: text_of(row, "owner"),
            title: text_of(row, "title"),
            age_s: (now - *at).max(0.0) as i64,
            sha: sha.chars().take(11).collect(),
        });
    }
    out.sort_by(|a, b| b.age_s.cmp(&a.age_s).then_with(|| a.id.cmp(&b.id)));
    (out, unread)
}

fn agent_names(root: &Path) -> BTreeSet<String> {
    let seats_dir = root.join("seats");
    if !seats_dir.is_dir() {
        return BTreeSet::new();
    }
    fleetd_seats::record::Register::new(seats_dir.clone(), seats_dir).names().unwrap_or_default()
}

fn holds_row_id(waits: &str) -> bool {
    !fleetd_infra::taskid::explicit_task_ids(waits).is_empty()
}

/// Returns the person's name as the row states it (the first capitalized token that is not an agent, not the owner and
/// not a date/version/row token), so the digest can name WHO the wait is on.
fn wait_person(row: &Map<String, Value>, agents: &BTreeSet<String>, owner_names: &[String]) -> Option<String> {
    let waits = row.get("waits_for").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    // A wait on the owner is never ended by the sweep (the owner's words are not a wait to be closed by a machine),
    // and a row marked `waits:owner` / `owner-only` / `needs-person` is the owner's own wait.
    if fleetd_infra::owner_wait::marked_waits_on_owner(&Value::Object(row.clone())) {
        return None;
    }
    // A wait that holds a task row id is recorded: the ask is in that row, so it is not "a wait nobody asked about".
    if holds_row_id(waits) {
        return None;
    }
    // A wait on a date, a version or a machine names no person: it is a clock, a release or a box, not a human.
    if names_only_clock_or_version(waits) {
        return None;
    }
    // A wait that names any agent (register, as a phrase — seat names carry hyphens and dots, so a whole-token match
    // would never hit) is a wait on an agent, not a person.
    if names_an_agent(waits, agents) {
        return None;
    }
    // The person is a token that is neither the owner (owner_names) nor a common function word.
    let person = person_token(waits, owner_names)?;
    Some(person)
}

fn names_an_agent(waits: &str, agents: &BTreeSet<String>) -> bool {
    let lower = waits.to_ascii_lowercase();
    agents.iter().any(|a| !a.is_empty() && lower.contains(&a.to_ascii_lowercase()))
}

fn names_only_clock_or_version(waits: &str) -> bool {
    let lower = waits.to_ascii_lowercase();
    // A date: a month name, a day-of-week, or a `MM-DD` / `YYYY-MM-DD` / `HH:MM` token.
    let has_date = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec", "mon", "tue", "wed", "thu", "fri", "sat", "sun"]
        .iter()
        .any(|m| lower.contains(m))
        || regex_like_date(&lower);
    // A version: `N.N.N` or `vN.N`.
    let has_version = waits.contains(".0.") || waits.contains(".1.") || waits.contains(".2.") || waits.to_ascii_lowercase().starts_with('v');
    has_date || has_version
}

fn regex_like_date(lower: &str) -> bool {
    // A `NN-NN` or `NNNN-NN-NN` or `NN:NN` token: a run of digits/dashes/colons holding a separator and at least 4 chars.
    lower
        .split(|c: char| !(c.is_ascii_digit() || c == '-' || c == ':'))
        .any(|tok| tok.len() >= 4 && (tok.contains('-') || tok.contains(':')))
}

fn person_token(waits: &str, owner_names: &[String]) -> Option<String> {
    // Split on every non-alphanumeric, so a possessive ("the teammate's") reads as the name "teammate".
    for tok in waits.split(|c: char| !c.is_alphanumeric()) {
        let clean = tok;
        if clean.is_empty() {
            continue;
        }
        // An acronym or a version, not a name: all caps, or carrying a digit.
        let upper_count = clean.chars().filter(|c| c.is_uppercase()).count();
        let has_digit = clean.chars().any(|c| c.is_numeric());
        if has_digit || upper_count > 1 {
            continue;
        }
        let lower = clean.to_ascii_lowercase();
        // The owner is not a person the sweep ends (the owner's own asks are never ended).
        if owner_names.iter().any(|n| n.to_lowercase() == lower) {
            continue;
        }
        // A common function word, not a name.
        if COMMON_NON_NAMES.contains(&lower.as_str()) {
            continue;
        }
        return Some(clean.to_owned());
    }
    None
}

#[derive(Debug)]
struct HoldFreed {
    id: String,
    owner: String,
    title: String,
    /// What already happened, in the row's own words: when the end ran out, which task closed, which commit is live.
    kind: String,
    /// How long ago the end ran out, in seconds; 0 when the row names no passed end.
    past_s: i64,
}

fn waits_on_person(row: &Map<String, Value>, owner: &str) -> bool {
    use fleetd_infra::owner_wait;
    if owner_wait::marked_waits_on_owner(&Value::Object(row.clone())) {
        return true;
    }
    let text = hold_words(row);
    let phrases: Vec<String> = owner_wait::DEFAULT_PHRASES.iter().map(|p| (*p).to_owned()).collect();
    !owner.is_empty() && owner_wait::hands_a_question(&text, &[owner.to_owned()], &phrases).is_some()
}

/// The hold text a row's wait is said in: the stand-down's reason, ends and reason test. The row's own title, next and
/// comments are NOT read: the hold waits on what its hold text names, and a sha or task id named elsewhere on the row
/// (a cure it recorded, a plan it cited) is evidence about the row, not the thing it waits for.
fn hold_words(row: &Map<String, Value>) -> String {
    row.get("standdown")
        .filter(|v| !v.is_null())
        .and_then(Value::as_object)
        .map(|h| {
            ["reason", "ends", "reason_test"]
                .iter()
                .filter_map(|k| h.get(*k).and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

fn end_passed(row: &Map<String, Value>, now: f64, lift_s: f64) -> Option<i64> {
    let hold = row.get("standdown").filter(|v| !v.is_null()).and_then(Value::as_object)?;
    let end = crate::actuator::standdown_end(hold, lift_s)?;
    (end <= now).then(|| (now - end).max(0.0) as i64)
}

/// The sha-shaped tokens `text` names: 7 to 40 lower hex with at least one digit and one letter, the same shape
/// [`crate::resident::rowclock::proofs`] reads (a card id or a meld id is not one; git cannot be asked about it).
fn sha_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '/'))
        .filter(|tok| {
            (7..=40).contains(&tok.len())
                && tok.bytes().all(|b| b.is_ascii_hexdigit())
                && tok.bytes().any(|b| b.is_ascii_digit())
                && tok.bytes().any(|b| b.is_ascii_lowercase())
        })
        .map(str::to_owned)
        .collect()
}

fn names_closed_task(id: &str, row: &Map<String, Value>, rows: &BTreeMap<String, impl std::borrow::Borrow<Map<String, Value>>>) -> Option<String> {
    for token in hold_words(row).split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '_' || c == '-')) {
        if token == id || !token.contains('/') {
            continue;
        }
        let named = rows.get(token).map(|r| crate::record::closed(r.borrow())).unwrap_or(false);
        if named {
            return Some(token.to_owned());
        }
    }
    None
}

const COMMON_NON_NAMES: &[&str] = &[
    "the", "a", "an", "and", "or", "of", "to", "in", "on", "at", "by", "for", "with", "its", "his", "her", "their",
    "my", "your", "our", "day", "week", "hour", "minute", "second", "yes", "no", "list", "agent", "person",
    "computer", "machine", "box", "seat", "runner", "count", "pass", "round", "window", "release", "version",
    "image", "exam", "spec", "text", "cut", "address", "network", "restart", "proxies", "side", "end", "summaries",
    "night", "wall", "questions", "sealed", "use", "far", "member", "skill", "store", "hint", "instalment", "push",
    "check", "main", "building", "days", "writes", "load", "test", "build", "folders", "memory", "evening", "mode",
    "live", "set", "close", "items", "read", "one", "first", "has", "switch", "blowers", "shrouds", "power", "leads",
    "card", "downloads", "speaker", "microphone", "pcs", "back", "dinner", "three", "full", "idle", "queued",
    "reserve", "stop", "cure", "guard", "kill", "reading", "page", "fresh", "stranger", "machines", "forecast", "hit",
    "screen", "pictures", "helper", "target", "talking", "over", "own", "start", "nine", "agents", "nobody",
    "restarted", "clear", "drained", "tuesday", "sunday", "monday", "friday", "saturday", "thursday", "wednesday",
    "am", "pm", "pt", "utc", "z", "rollout", "post", "compaction", "run", "bytes", "turn", "across", "seats",
    "families", "qualifying", "past", "finished", "messaged", "cards", "taking", "work", "quick", "medium", "leaves",
    "house", "word", "only", "each", "email", "row", "yes", "back", "on", "it", "is", "be", "as", "up", "so", "if",
    "then", "than", "that", "this", "these", "those", "there", "here", "when", "where", "why", "how", "all", "any",
    "some", "not", "but", "was", "were", "been", "being", "am", "are", "do", "does", "did", "have", "has", "had",
    "will", "would", "can", "could", "should", "may", "might", "must", "shall", "got", "get", "gets", "going", "go",
    "come", "comes", "back", "out", "off", "into", "about", "after", "before", "between", "through", "during", "until",
    "while", "once", "again", "also", "just", "only", "still", "already", "now", "today", "tomorrow", "yesterday",
    "soon", "later", "earlier", "final", "last", "next", "first", "second", "third", "fourth", "fifth", "done", "end",
    "ends", "ended", "finish", "finished", "start", "starts", "started", "begin", "begins", "began", "open", "opens",
    "closed", "closes", "close", "wait", "waits", "waited", "waiting", "ask", "asks", "asked", "answer", "answers",
    "answered", "reply", "replies", "replied", "confirm", "confirms", "confirmed", "decide", "decides", "decided",
    "clear", "cleared", "drained", "ready", "pick", "picked", "up", "it", "its", "own", "the", "their", "them", "they",
    "we", "us", "you", "your", "yours", "me", "mine", "he", "him", "she", "her", "hers", "who", "whom", "whose",
    "which", "what", "whatever", "whoever", "everything", "nothing", "something", "anything", "everyone", "no one",
    "nobody", "somebody", "anybody", "each", "every", "either", "neither", "both", "few", "many", "more", "most",
    "other", "others", "another", "such", "same", "different", "new", "old", "good", "bad", "right", "left", "true",
    "false", "may", "might", "must", "shall", "should", "would", "can", "cannot", "could", "will", "would",
    // Single letters and possessive fragments a split leaves behind ("owner's" -> "owner" + "s").
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w",
    "x", "y", "z", "owner", "the", "their", "them", "they", "its", "his", "her", "hers", "my", "your", "our", "mine",
    "yours", "ours", "s", "t", "d", "re", "ve", "ll", "m",
];

fn wait_persons<R: std::borrow::Borrow<Map<String, Value>>>(
    rows: &BTreeMap<String, R>,
    now: f64,
    agents: &BTreeSet<String>,
    owner_names: &[String],
) -> (Vec<WaitPerson>, u64) {
    let (mut out, recorded) = (Vec::new(), 0u64);
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        let Some(person) = wait_person(row, agents, owner_names) else { continue };
        let at = last_note(row).unwrap_or(now);
        let age = (now - at).max(0.0);
        out.push(WaitPerson {
            id: id.clone(),
            owner: text_of(row, "owner"),
            title: text_of(row, "title"),
            person,
            age_s: age as i64,
        });
    }
    out.sort_by(|a, b| b.age_s.cmp(&a.age_s).then_with(|| a.id.cmp(&b.id)));
    (out, recorded)
}

fn rev_list_ancestors(repo: &Path, git: &Git, live: &str, ask: &[String]) -> Result<BTreeSet<String>, String> {
    let not_live = format!("^{live}");
    let args: Vec<&str> = ["rev-list"].into_iter().chain(ask.iter().map(String::as_str)).chain([not_live.as_str(), "--"]).collect();
    let ran = git.run(repo, &args);
    ran.ok().then(|| ran.out.lines().map(str::to_owned).collect::<BTreeSet<_>>()).ok_or(ran.err)
}

/// The commits git itself cannot resolve. One `git cat-file` over the whole list, asked only when a read has already
/// failed: `git rev-list` fails outright on ONE unresolvable token, so this is what tells a token git cannot resolve
/// from a read that did not happen at all.
fn unresolvable(repo: &Path, git: &Git, ask: &[String]) -> Result<BTreeSet<String>, String> {
    let stdin = ask.iter().map(|s| format!("{s}\n")).collect::<String>().into_bytes();
    let how = How { stdin: Some(&stdin), ..How::default() };
    let ran = git.call(repo, &["cat-file", "--batch-check=%(objectname) %(objecttype)"], how);
    if !ran.ok() {
        return Err(ran.err);
    }
    let known = ran
        .out
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(name, kind)| (name.trim().to_owned(), kind.trim())))
        .filter(|(_, kind)| matches!(*kind, "commit" | "tree" | "blob" | "tag"))
        .map(|(name, _)| name)
        .collect::<BTreeSet<_>>();
    Ok(ask.iter().filter(|sha| !known.contains(*sha)).cloned().collect())
}

fn live_commits(root: &Path, repo: &Path, git: &Git, tokens: &[String]) -> Result<Vec<String>, String> {
    let Some(live) = fleetd_seats::duty::live_release_commit(root) else {
        return Err(format!("{} names no live release commit to read against", root.display()));
    };
    // Only a full 40-hex OID is asked of git: a card id, a meld id or a truncated token git cannot resolve, and a
    // release git will not answer for, are never called live.
    let mut full = tokens
        .iter()
        .filter(|t| t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()))
        .cloned()
        .collect::<Vec<_>>();
    full.sort();
    full.dedup();
    if full.is_empty() {
        return Ok(Vec::new());
    }
    let mut on_live = Vec::new();
    let mut ask = full;
    let mut read: Option<Result<BTreeSet<String>, String>> = None;
    'read: while !ask.is_empty() {
        let asked = ask.clone();
        for sha in &ask {
            let held = fleetd_infra::revlist_cache::is_ancestor(repo, sha, &live, || {
                read.get_or_insert_with(|| rev_list_ancestors(repo, git, &live, &asked)).clone().map(|lacked| !lacked.contains(sha))
            });
            match held {
                Ok(true) => on_live.push(sha.clone()),
                // git answered: this commit is in the repo and is NOT an ancestor of the live release.
                Ok(false) => {}
                Err(e) => {
                    let bad = unresolvable(repo, git, &asked).map_err(|why| format!("{e}; the checkout did not answer for any of the tokens either ({why})"))?;
                    if bad.is_empty() {
                        return Err(e);
                    }
                    ask.retain(|sha| !bad.contains(sha));
                    read = None;
                    continue 'read;
                }
            }
        }
        break;
    }
    Ok(on_live)
}

fn holds_freed<R: std::borrow::Borrow<Map<String, Value>>>(
    root: &Path,
    st: &Settings,
    rows: &BTreeMap<String, R>,
    now: f64,
    git: &Git,
) -> (Vec<HoldFreed>, Vec<String>) {
    let lift_s = crate::resident::idleassigned::STANDDOWN_LIFT_S;
    let (mut out, mut why) = (Vec::new(), Vec::new());
    // The shas the held rows' texts name are gathered first, so the live release is read once and git is asked
    // once over the whole list (the shape `landed_marks` and `version_waits` already take).
    let mut tokens: Vec<String> = Vec::new();
    for row in rows.values() {
        let row: &Map<String, Value> = row.borrow();
        if row.get("standdown").filter(|v| !v.is_null()).is_none() || crate::record::closed(row) {
            continue;
        }
        tokens.extend(sha_tokens(&hold_words(row)));
    }
    tokens.sort();
    tokens.dedup();
    let live = match measured_checkout(st) {
        None => BTreeMap::new(),
        Some(repo) => match live_commits(root, &repo, git, &tokens) {
            Ok(on_live) => on_live.into_iter().map(|sha| (sha.clone(), format!("{sha} in live"))).collect(),
            Err(e) => {
                why.push(format!("the live release was not read ({e}); no hold is named for a commit that is live"));
                BTreeMap::new()
            }
        },
    };
    for (id, row) in rows {
        let row: &Map<String, Value> = row.borrow();
        if row.get("standdown").filter(|v| !v.is_null()).is_none() || crate::record::closed(row) {
            continue;
        }
        let owner = text_of(row, "owner");
        if waits_on_person(row, &owner) {
            continue;
        }
        let words = hold_words(row);
        let mut kind = None;
        if let Some(past) = end_passed(row, now, lift_s) {
            kind = Some((format!("hold's end passed {} ago", fmt_age(past)), past));
        }
        if kind.is_none() {
            if let Some(named) = names_closed_task(id, row, rows) {
                kind = Some((format!("hold text names {named}, closed"), 0));
            }
        }
        if kind.is_none() {
            if let Some((sha, what)) = sha_tokens(&words).into_iter().find_map(|t| live.get(&t).map(|w| (t, w.clone()))) {
                let _ = sha;
                kind = Some((format!("hold text names a commit {what}"), 0));
            }
        }
        let Some((kind, past_s)) = kind else { continue };
        out.push(HoldFreed {
            id: id.clone(),
            owner: owner.clone(),
            title: text_of(row, "title"),
            kind,
            past_s,
        });
    }
    out.sort_by(|a, b| b.past_s.cmp(&a.past_s).then_with(|| a.id.cmp(&b.id)));
    (out, why)
}

fn trunk_commits(repo: &Path, st: &Settings, git: &Git, since: f64, max: usize) -> Result<Vec<(String, f64, String)>, String> {
    let Some((_, common)) = crate::vcs::common_of(repo) else {
        return Err(format!("{} is no readable checkout", repo.display()));
    };
    let trunk = crate::commitproof::trunk_reference(repo, &common, git, st.board.git_file_bytes)?;
    let ran = git.call(
        repo,
        &[
            "log",
            &trunk,
            &format!("--since=@{}", since.floor() as i64),
            &format!("-n{max}"),
            "--format=%H%x1f%ct%x1f%s",
        ],
        How { read: true, ..How::default() },
    );
    if !ran.ok() {
        return Err(format!("git log {trunk} in {}: {}", repo.display(), ran.err.trim()));
    }
    let out: Vec<(String, f64, String)> = ran
        .out
        .lines()
        .filter_map(|line| {
            let (sha, rest) = line.split_once('\x1f')?;
            let (at, msg) = rest.split_once('\x1f')?;
            let at = at.trim().parse::<f64>().ok()?;
            (!sha.is_empty()).then(|| (sha.to_owned(), at, msg.to_owned()))
        })
        .collect();
    Ok(out)
}

fn fmt_age(seconds: i64) -> String {
    fleetd_infra::time::ago_words(seconds.max(60))
}

pub mod late_probe {
    use std::sync::Mutex;
    static LATE: Mutex<Vec<String>> = Mutex::new(Vec::new());
    pub(crate) fn set(ids: Vec<String>) {
        *LATE.lock().unwrap_or_else(|e| e.into_inner()) = ids;
    }
    pub fn take() -> Vec<String> {
        std::mem::take(&mut *LATE.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[allow(clippy::too_many_arguments)]
fn digest(owner: &str, items: &[&Item], bound: u64, late: &[&Late], proposals: &[&Proposal], landed: &[&Landed], wait_persons: &[&WaitPerson], holds: &[&HoldFreed]) -> String {
    let mut out = vec![format!("fleet stale sweep: {} row(s) untouched past {}{}", items.len(), fmt_age(bound as i64), if owner.is_empty() { " (no owner recorded)" } else { "" })];
    for item in items {
        let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
        out.push(format!("  {:<14} {:<6} {title}-> CONCUR to keep it, OVERRULE with why", item.id, fmt_age(item.age_s)));
    }
    // An owner's late rows are named beside his untouched ones, never folded into them: a row untouched for three days
    // and a row two weeks past its own due are two different asks, and the owner answers them differently.
    if !late.is_empty() {
        out.push(format!("  {} row(s) past their own due:", late.len()));
        for item in late {
            let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
            out.push(format!("  {:<14} {:<6} {title}-> late; move the due, or close it with a cause", item.id, fmt_age(item.past_s)));
        }
    }
    // A row that LOOKS done: it names what to do with it, because a digest that names a thing and says nothing about
    // what to do is a nag, not a list.
    if !proposals.is_empty() {
        out.push(format!("  {} close proposal(s) standing, oldest first — another expert of the project may confirm one:", proposals.len()));
        for p in proposals {
            out.push(format!(
                "  {:<14} {:<5} proposed by {}, {}d ago -> confirm it or say why not: {}",
                p.id,
                fmt_age(p.held_s),
                if p.proposed_by.is_empty() { "an unnamed seat" } else { p.proposed_by.as_str() },
                (p.held_s as f64 / 86_400.0).floor() as i64,
                crate::text::cut(&p.command.replace('\n', " / "), 400)
            ));
        }
    }
    if !landed.is_empty() {
        out.push(format!("  {} row(s) whose number stands in a commit on the trunk newer than your last note:", landed.len()));
        for item in landed {
            let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
            out.push(format!("  {:<14} {:<6} {title}-> landed {what} as {sha}: landed: criterion met? close it with the cause, or move the due", item.id, fmt_age(item.age_s), what = fmt_age(item.age_s), sha = item.sha));
        }
    }
    if !wait_persons.is_empty() {
        out.push(format!("  {} row(s) whose waits-for names a person and holds no row id of the ask:", wait_persons.len()));
        for item in wait_persons {
            let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
            out.push(format!("  {:<14} {:<6} {title}-> waits on {}: name where they were asked, or end the wait", item.id, fmt_age(item.age_s), item.person));
        }
    }
    if !holds.is_empty() {
        out.push(format!("  {} hold(s) whose wait already happened:", holds.len()));
        for item in holds {
            let title = if item.title.is_empty() { String::new() } else { format!("\"{}\" ", item.title.chars().take(60).collect::<String>()) };
            out.push(format!("  {:<14} {title}-> {}: end the hold (`fab task standdown {} --end WHY`) or say why it still stands", item.id, item.kind, item.id));
        }
    }
    out.push("Reply CONCUR or OVERRULE per line, on the row in `fab task`.".into());
    out.join("\n")
}

#[allow(clippy::too_many_arguments)]
fn fingerprint(owner: &str, items: &[&Item], late: &[&Late], proposals: &[&Proposal], landed: &[&Landed], wait_persons: &[&WaitPerson], holds: &[&HoldFreed]) -> String {
    let mut ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    ids.sort();
    let mut days: Vec<i64> = items.iter().map(|i| i.age_s.div_euclid(86_400)).collect();
    days.sort();
    let mut late_ids: Vec<&str> = late.iter().map(|i| i.id.as_str()).collect();
    late_ids.sort();
    let mut late_days: Vec<i64> = late.iter().map(|i| i.past_s.div_euclid(86_400)).collect();
    late_days.sort();
    let mut prop_ids: Vec<&str> = proposals.iter().map(|p| p.id.as_str()).collect();
    prop_ids.sort();
    let mut prop_days: Vec<i64> = proposals.iter().map(|p| p.held_s.div_euclid(86_400)).collect();
    prop_days.sort();
    let mut land_ids: Vec<&str> = landed.iter().map(|l| l.id.as_str()).collect();
    land_ids.sort();
    let mut land_days: Vec<i64> = landed.iter().map(|l| l.age_s.div_euclid(86_400)).collect();
    land_days.sort();
    let mut wp_ids: Vec<&str> = wait_persons.iter().map(|w| w.id.as_str()).collect();
    wp_ids.sort();
    let mut wp_days: Vec<i64> = wait_persons.iter().map(|w| w.age_s.div_euclid(86_400)).collect();
    wp_days.sort();
    let mut hold_ids: Vec<&str> = holds.iter().map(|h| h.id.as_str()).collect();
    hold_ids.sort();
    let mut hold_days: Vec<i64> = holds.iter().map(|h| h.past_s.div_euclid(86_400)).collect();
    hold_days.sort();
    let key = pyjson::dumps_value(&json!([owner, ids, days, late_ids, late_days, prop_ids, prop_days, land_ids, land_days, wp_ids, wp_days, hold_ids, hold_days]), None, true);
    fleetd_infra::crypto::sha256_hex(key.as_bytes())[..16].to_owned()
}

fn still_latched(prior: Option<&Value>, fingerprint: &str, now: f64, repropose_s: u64) -> bool {
    let Some(prior) = prior.and_then(Value::as_object) else { return false };
    prior.get("fingerprint").and_then(Value::as_str) == Some(fingerprint)
        && match prior.get("at") {
            Some(Value::Number(at)) => now - at.as_f64().unwrap_or(0.0) < repropose_s as f64,
            _ => true,
        }
}

/// `stale.file`, expanded: `{global}` is the state root, `{fleet}` its parent, `~` the home.
fn state_path(root: &Path, st: &Settings) -> PathBuf {
    let raw = st.stale_file.replace("{global}", &root.display().to_string()).replace("{fleet}", &root.parent().unwrap_or(root).display().to_string());
    match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            std::env::var_os("HOME").map_or_else(|| PathBuf::from(&raw), |h| PathBuf::from(format!("{}{rest}", h.to_string_lossy())))
        }
        _ => PathBuf::from(raw),
    }
}

/// The latch's document: absent is Ok(None); a link, a non-regular file, or bytes that are no JSON are Err naming
/// why, never an empty latch. Opened without following a link or blocking.
fn read_latch(path: &Path) -> Result<Option<Value>, String> {
    const MAX_LATCH_BYTES: u64 = 16 << 20;
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(path, MAX_LATCH_BYTES, false) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
        Ok(read) => read,
    };
    fleetd_infra::json::decode(&bytes).map(Some).map_err(|e| e.to_string())
}

fn latched_rows(latch: Result<Option<Value>, String>) -> Map<String, Value> {
    latch.ok().flatten().and_then(|d| d.get("rows").and_then(Value::as_object).cloned()).unwrap_or_default()
}

fn latch_lock(path: &Path, st: &Settings) -> Option<fleetd_infra::fs::LockGuard> {
    let dir = path.parent()?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).ok()?;
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let deadline = Instant::now()
        .checked_add(st.ledger.lock_wait)
        .unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(3600));
    fleetd_infra::fs::LockGuard::exclusive_until(&lock, deadline, st.ledger.lock_poll).ok()
}

fn record(path: &Path, latched: &Map<String, Value>, now: f64) -> bool {
    let body = pyjson::dumps_value(&json!({"schema": SCHEMA, "at": now, "rows": latched}), None, true) + "\n";
    fleetd_infra::fs::replace_atomic(path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).is_ok()
}

use std::os::unix::fs::DirBuilderExt;

fn post_digest(store: &fleetd_chat::ChatStore, st: &Settings, _owner: &str, text: &str, key: &str) -> Result<bool, String> {
    let seed = fleetd_chat::agreement::load_machine_seed(store).ok().flatten();
    match fleetd_chat::post::machine_row(store, &st.alerts_room, SENDER, text, seed.as_ref(), Some(key)) {
        Ok(row) => Ok(row.id.is_some_and(|id| !id.is_empty())),
        Err(fleetd_chat::error::ChatError::KeyReused(_)) => Ok(true),
        Err(e) => Err(format!("ChatError: {e}")),
    }
}

struct Report {
    swept: usize,
    digests: Vec<(String, String)>,
    posted: Vec<String>,
    failed: Vec<(String, String)>,
    latched: usize,
    unmeasured: u64,
    unavailable: Vec<String>,
    bound_s: u64,
    late: usize,
    late_unread: u64,
    due_bound_s: u64,
    proposals: usize,
    unled: u64,
    landed: usize,
    wait_persons: usize,
    wait_recorded: u64,
    /// Why the trunk could not be read, when a checkout IS named: the pass says this rather than answering the clean
    /// pass of "nothing landed". An estate that names no checkout measures no trunk and says nothing.
    trunk: Vec<String>,
    holds: usize,
    hold_unread: Vec<String>,
    at: f64,
}

impl Report {
    fn json(&self) -> PyJson {
        let s = |t: &str| PyJson::Str(t.to_owned());
        let n = |v: u64| PyJson::Int(v.to_string());
        PyJson::Object(vec![
            ("swept".into(), n(self.swept as u64)),
            ("digests".into(), PyJson::Object(self.digests.iter().map(|(o, t)| (o.clone(), s(t))).collect())),
            ("posted".into(), PyJson::Array(self.posted.iter().map(|o| s(o)).collect())),
            ("failed".into(), PyJson::Array(self.failed.iter().map(|(o, w)| PyJson::Object(vec![("owner".into(), s(o)), ("why".into(), s(w))])).collect())),
            ("latched".into(), n(self.latched as u64)),
            ("unmeasured".into(), n(self.unmeasured)),
            ("unavailable".into(), PyJson::Array(self.unavailable.iter().map(|w| s(w)).collect())),
            ("bound_s".into(), n(self.bound_s)),
            ("late".into(), n(self.late as u64)),
            ("late_unread".into(), n(self.late_unread)),
            ("due_bound_s".into(), n(self.due_bound_s)),
            ("proposals".into(), n(self.proposals as u64)),
            ("unled".into(), n(self.unled)),
            ("landed".into(), n(self.landed as u64)),
            ("wait_persons".into(), n(self.wait_persons as u64)),
            ("wait_recorded".into(), n(self.wait_recorded)),
            ("trunk".into(), PyJson::Array(self.trunk.iter().map(|w| s(w)).collect())),
            ("holds".into(), n(self.holds as u64)),
            ("hold_unread".into(), PyJson::Array(self.hold_unread.iter().map(|w| s(w)).collect())),
            ("at".into(), PyJson::Float(self.at)),
        ])
    }

    fn lines(&self, dry: bool) -> Vec<String> {
        let mut out = Vec::new();
        for (owner, text) in &self.digests {
            if dry {
                out.push(format!("--- would post (@{owner}) ---"));
            }
            out.extend(lines(text));
        }
        if self.digests.is_empty() {
            out.push(format!("fleet stale sweep: no row is past its {} untouched bound", fmt_age(self.bound_s as i64)));
        }
        let status = if self.digests.is_empty() {
            "nothing to post".to_owned()
        } else if dry {
            "would post".to_owned()
        } else {
            format!("{} posted", self.posted.len())
        };
        let failed = if self.failed.is_empty() { String::new() } else { format!(", {} FAILED", self.failed.len()) };
        out.push(format!("fleet stale sweep: {} aged row(s), {} digest(s) {status}, {} latched{failed}", self.swept, self.digests.len(), self.latched));
        if self.unmeasured > 0 {
            out.push(format!("  {} open row(s) carry no readable stamp: never age-measurable, counted not dropped", self.unmeasured));
        }
        if self.late > 0 || self.late_unread > 0 {
            out.push(format!("  {} open row(s) past their own due by more than {}; {} carry a due that does not read", self.late, fmt_age(self.due_bound_s as i64), self.late_unread));
        }
        if self.proposals > 0 || self.landed > 0 {
            out.push(format!(
                "  {} close proposal(s) standing{} and {} open row(s) whose work reached the trunk after their last note",
                self.proposals,
                if self.unled > 0 { format!(", {} of them naming no lead", self.unled) } else { String::new() },
                self.landed
            ));
        }
        if self.wait_persons > 0 || self.wait_recorded > 0 {
            out.push(format!(
                "  {} open row(s) whose waits-for names a person and holds no row id of the ask ({} hold a row id, so the ask is recorded)",
                self.wait_persons, self.wait_recorded
            ));
        }
        for why in &self.trunk {
            out.push(format!("  trunk UNREADABLE: {why} — no row is named as landed, which is not the same as none"));
        }
        if self.holds > 0 {
            out.push(format!("  {} open row(s) held by a wait that already happened", self.holds));
        }
        for why in &self.hold_unread {
            out.push(format!("  live release UNREADABLE: {why} — no hold is named for a commit that is live, which is not the same as none"));
        }
        out
    }
}

type Poster<'a> = &'a dyn Fn(&str, &str, &str) -> Result<bool, String>;

#[allow(clippy::too_many_arguments)]
fn sweep<R: std::borrow::Borrow<Map<String, Value>>>(root: &Path, st: &Settings, rows: &BTreeMap<String, R>, now: f64, post: bool, quiet: bool, poster: Option<Poster>, unavailable: &[String]) -> Report {
    let bound = st.stale_untouched_after_s;
    let (items, unmeasured) = aged(rows, now, bound);
    let due_after = st.stale_due_after_s;
    let (late, late_unread) = due_past(rows, now, due_after);
    late_probe::set(late.iter().map(|l| l.id.clone()).collect());
    let mut late_by_owner: BTreeMap<&str, Vec<&Late>> = BTreeMap::new();
    for item in &late {
        late_by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let mut by_owner: BTreeMap<&str, Vec<&Item>> = BTreeMap::new();
    for item in &items {
        by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let agents = agent_names(root);
    let owner_names = crate::owner::owner_names(st);
    let (wait_persons_list, wait_recorded) = wait_persons(rows, now, &agents, &owner_names);
    let mut wp_by_owner: BTreeMap<&str, Vec<&WaitPerson>> = BTreeMap::new();
    for item in &wait_persons_list {
        wp_by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let reach_s = st.stale_look_days * 86_400;
    let (proposals, unled) = proposals(root, rows, now, reach_s);
    let mut trunk: Vec<String> = Vec::new();
    let landed = match measured_checkout(st) {
        // No checkout is named: the three settings that name one are all optional, so this estate measures no trunk.
        // Nothing to read is not a fault, and nothing is said; a checkout that IS named and refuses below is.
        None => Vec::new(),
        Some(repo) => match trunk_commits(&repo, st, &Git { timeout: TRUNK_GIT_TIMEOUT }, now - reach_s as f64, TRUNK_LOG_MAX) {
            Ok(commits) => landed(rows, &commits, now, reach_s).0,
            Err(why) => {
                trunk.push(why);
                Vec::new()
            }
        },
    };
    let (holds, hold_unread) = holds_freed(root, st, rows, now, &Git { timeout: TRUNK_GIT_TIMEOUT });
    let mut hold_by_owner: BTreeMap<&str, Vec<&HoldFreed>> = BTreeMap::new();
    for item in &holds {
        hold_by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let mut prop_by_lead: BTreeMap<&str, Vec<&Proposal>> = BTreeMap::new();
    for p in &proposals {
        prop_by_lead.entry(p.who.as_str()).or_default().push(p);
    }
    let mut land_by_owner: BTreeMap<&str, Vec<&Landed>> = BTreeMap::new();
    for item in &landed {
        land_by_owner.entry(item.owner.as_str()).or_default().push(item);
    }
    let path = state_path(root, st);
    // A pass that may record holds the latch's lock from its read to its record.
    let held = if post { latch_lock(&path, st) } else { None };
    let mut latched = latched_rows(read_latch(&path));
    let (mut digests, mut kept, mut failed, mut posted) = (Vec::new(), 0, Vec::new(), Vec::new());
    let mut owners: Vec<&str> = by_owner.keys().copied().collect();
    // An owner with no untouched row but a row past its own due is named too: the ledger's parking lot is answered for
    // every owner the fold holds, not only the ones a three-day bound happens to reach.
    for owner in late_by_owner.keys() {
        if !owners.iter().any(|o| o == owner) {
            owners.push(owner);
        }
    }
    // A lead with a proposal standing on one of his rows, an owner whose work reached the trunk after his last
    // note, an owner whose row waits on a person nobody asked about, and an owner whose holds were freed by waits
    // that already happened, are named too: each is owed its answer whoever happens to hold the row.
    for who in prop_by_lead.keys().chain(land_by_owner.keys()).chain(wp_by_owner.keys()).chain(hold_by_owner.keys()) {
        if !owners.iter().any(|o| o == who) {
            owners.push(who);
        }
    }
    owners.sort();
    for owner in owners {
        let group = by_owner.get(owner).map_or(&[][..], |v| &v[..]);
        let late_group = late_by_owner.get(owner).map_or(&[][..], |v| &v[..]);
        let prop_group = prop_by_lead.get(owner).map_or(&[][..], |v| &v[..]);
        let land_group = land_by_owner.get(owner).map_or(&[][..], |v| &v[..]);
        let wp_group = wp_by_owner.get(owner).map_or(&[][..], |v| &v[..]);
        let hold_group = hold_by_owner.get(owner).map_or(&[][..], |v| &v[..]);
        let print = fingerprint(owner, group, late_group, prop_group, land_group, wp_group, hold_group);
        // One row can be asked of two: its owner, and the lead who alone ends it. Each ask has its own latch.
        let mine = |id: &str| format!("{owner} {id}");
        let still = |id: &str| still_latched(latched.get(&mine(id)), &print, now, st.stale_repropose_s);
        let ids: Vec<&str> = (group.iter().map(|i| i.id.as_str()))
            .chain(late_group.iter().map(|i| i.id.as_str()))
            .chain(prop_group.iter().map(|p| p.id.as_str()))
            .chain(land_group.iter().map(|l| l.id.as_str()))
            .chain(wp_group.iter().map(|w| w.id.as_str()))
            .chain(hold_group.iter().map(|h| h.id.as_str()))
            .collect();
        // An ask is held only when there IS one and every row of it is still latched. `all` over an empty group is
        // vacuously true, so an owner with no untouched row but a row past its own due would be held by nothing.
        if !ids.is_empty() && ids.iter().all(|id| still(id)) {
            kept += group.len();
            continue;
        }
        let fresh: Vec<String> = ids.iter().filter(|id| !still(id)).map(|id| mine(id)).collect();
        let text = digest(owner, group, bound, late_group, prop_group, land_group, wp_group, hold_group);
        digests.push((if owner.is_empty() { "(unowned)".to_owned() } else { owner.to_string() }, text.clone()));
        if !post || quiet {
            continue;
        }
        match poster.map_or(Ok(false), |p| p(owner, &text, &print)) {
            Err(why) => {
                failed.push((owner.to_string(), why));
                continue;
            }
            Ok(false) => {
                failed.push((owner.to_string(), "the digest row was not written".into()));
                continue;
            }
            Ok(true) => {}
        }
        posted.push(owner.to_string());
        for id in fresh {
            latched.insert(id, json!({"fingerprint": print, "at": now, "owner": owner}));
        }
    }
    if post && (!posted.is_empty() || quiet) && held.is_some() {
        // An ask nobody has made for a whole window holds nothing back; it leaves with the pass that records.
        latched.retain(|_, row| row["at"].as_f64().is_some_and(|at| now - at < st.stale_repropose_s as f64));
        record(&path, &latched, now);
    }
    drop(held);
    Report {
        swept: items.len(),
        digests,
        posted,
        failed,
        latched: kept,
        unmeasured,
        unavailable: unavailable.to_vec(),
        bound_s: bound,
        late: late.len(),
        late_unread,
        due_bound_s: due_after,
        proposals: proposals.len(),
        unled,
        landed: landed.len(),
        wait_persons: wait_persons_list.len(),
        wait_recorded,
        trunk,
        holds: holds.len(),
        hold_unread,
        at: now,
    }
}

fn doctor(root: &Path, st: &Settings) -> CliAnswer {
    let path = state_path(root, st);
    let unknown = |line: String| CliAnswer::out(1, vec![line]);
    let doc: Value = match read_latch(&path) {
        Ok(None) => {
            return unknown(format!("UNKNOWN  fleet stale doctor: no sweep has recorded a pass at {}; the door's fleet-stale-bot.timer runs one every 30min", path.display()))
        }
        Err(e) => return unknown(format!("UNKNOWN  fleet stale doctor: {} does not read ({e})", path.display())),
        Ok(Some(doc)) => doc,
    };
    let Some(at) = doc.get("at").and_then(Value::as_f64).filter(|_| doc.get("at").is_some_and(Value::is_number)) else {
        return unknown(format!("UNKNOWN  fleet stale doctor: {} carries no pass stamp", path.display()));
    };
    let rows = doc.get("rows").and_then(Value::as_object).map_or(0, Map::len);
    let age = (clock::now() - at).max(0.0) as i64;
    CliAnswer::out(0, vec![format!("OK  fleet stale doctor: the last pass was {} ago, {rows} latched row(s) in {}", fmt_age(age), path.display())])
}

pub const TICK_USAGE: &str = "usage: fleetd tick stale run [--state-root DIR] [--dry-run] [--quiet] [--json]";

/// The resident's own fold over `tasks`' root, the read `fab task list` answers through, in the (id, row) shape [`sweep`] ages.
pub fn read_fold(st: &Settings, tasks: &Tasks) -> Result<BTreeMap<String, Map<String, Value>>, String> {
    let (view, _rows) = fold_read(st, tasks)?;
    Ok(view.iter().map(|(id, row)| (id.clone(), (**row).clone())).collect())
}

pub fn end_asks(root: &Path, tasks: &Tasks, dry: bool) -> Result<Vec<(String, String, Vec<String>)>, String> {
    let store = fleetd_chat::store::resolve_chat_store(root, None);
    let settings = fleetd_chat::settings::Settings::new(root);
    fleetd_chat::pending::Pending { store: &store, settings: &settings }.end_asks(
        |ids| {
            let rows = tasks.rows_where(|row| row.get("id").and_then(Value::as_str).is_some_and(|id| ids.contains(id)))?;
            Ok(rows
                .iter()
                .filter_map(|row| {
                    let obj = row.as_object()?;
                    let id = obj.get("id")?.as_str()?.to_owned();
                    let end = if record::closed(obj) {
                        stamp(obj.get("closed").and_then(|c| c.get("at"))).or_else(|| stamp(obj.get("closed_at"))).unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    let owner = record::owner_of(obj).to_lowercase();
                    let recheck = crate::verbs::recheck_at(obj);
                    Some((id, (end, owner, recheck)))
                })
                .collect())
        },
        dry,
    )
}

/// [`Tasks::task_union`], the one read the sweep and the timer age. The record is live: the resident appends to it while a
/// cold read verifies its seal, so the append's race is re-proved a bounded few times before the read says it cannot. Any
/// other Err — an absent record, a torn chain, a bound spent — is the record's own answer and refuses on the first read.
/// native-only: whether the file is there; the rows are `Tasks::task_union`'s
fn fold_read(st: &Settings, tasks: &Tasks) -> Result<TaskUnion, String> {
    let path = tasks.root().join(&st.ledger_file);
    let held = std::fs::metadata(&path).is_ok_and(|m| m.is_file());
    if !held {
        return Err(format!("the task record {} is absent", path.display()));
    }
    let mut why = String::new();
    for attempt in 0..READ_VERIFY_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(st.ledger.lock_poll);
        }
        match read_once(tasks, st, attempt) {
            Ok(read) => return Ok(read),
            Err(read) => {
                // Only the append's race is re-proved. An absent, torn or unreadable record refuses on the first read and
                // stays the UNKNOWN it is.
                if !the_append_race(&read) {
                    return Err(read);
                }
                why = read;
            }
        }
    }
    Err(why)
}

/// One read of the record. Under `#[cfg(test)]` a seam stands in for the read itself, answering what the read would
/// answer for that attempt, so the re-prove is measured at a boundary instead of racing a timer: no test forces a real
/// record to move, and a test can make a read refuse under the words it really refused under.
#[cfg(test)]
fn read_once(tasks: &Tasks, st: &Settings, attempt: usize) -> Result<TaskUnion, String> {
    let seam = READ_VERIFY_SEAM.lock().unwrap_or_else(|e| e.into_inner());
    // The seam stands in for the read whatever it would have answered: a test makes the read refuse under the words a
    // real read really refused under, and counts every attempt.
    if let Some(words) = seam.as_ref().and_then(|hook| hook(attempt)) {
        return Err(words);
    }
    tasks.task_union(st)
}

#[cfg(not(test))]
fn read_once(tasks: &Tasks, st: &Settings, _attempt: usize) -> Result<TaskUnion, String> {
    tasks.task_union(st)
}

/// The bounded re-prove, `ledger.lock_poll` apart — the cadence the ledger's own waits poll at, and the same bound
/// `fleetd-chat`'s owner cards already read their ledger under (`fleetd_chat::owner_cards::READ_VERIFY_ATTEMPTS`, the
/// append's race named in its `read`). A record that keeps moving, or is really torn, still refuses once the bound is
/// spent, and its refusal is the pass's UNAVAILABLE, never the zero of "nothing stale".
const READ_VERIFY_ATTEMPTS: usize = 3;

/// The append's race: a writer seals the record's chain while this read's cold verify checks it, and the verify's closing
/// compare then reads a ledger that moved under it (fleetd-infra `fs::chain::verify_inner`: "ledger changed during causal
/// verification", "causal chain changed during verification"). Any other Err is the record's own answer and is not
/// re-proved: an absent, torn or unreadable record refuses on the first read and stays the UNKNOWN it is.
fn the_append_race(why: &str) -> bool {
    why.contains("changed during") && why.contains("verification")
}

/// The read's own words for one attempt, in place of the real read's Err. Never set outside `#[cfg(test)]`.
#[cfg(test)]
#[allow(clippy::type_complexity)]
static READ_VERIFY_SEAM: std::sync::Mutex<Option<std::sync::Arc<dyn Fn(usize) -> Option<String> + Send + Sync>>> =
    std::sync::Mutex::new(None);

pub fn tick(root: &Path, st: &Settings, rows: &BTreeMap<String, Map<String, Value>>, unavailable: &[String], dry: bool, quiet: bool, as_json: bool) -> (i32, String, String) {
    let store = fleetd_chat::store::resolve_chat_store(root, None);
    let poster = |owner: &str, text: &str, key: &str| post_digest(&store, st, owner, text, key);
    let report = sweep(root, st, rows, clock::now(), !dry, quiet, (!dry).then_some(&poster as &dyn Fn(&str, &str, &str) -> Result<bool, String>), unavailable);
    let mut out = String::new();
    if as_json {
        out = pyjson::dumps_indented(&report.json(), 1) + "\n";
    } else {
        for (owner, text) in &report.digests {
            if dry {
                out.push_str(&format!("--- would post (@{owner}) ---\n"));
            }
            out.push_str(text);
            out.push('\n');
        }
        let status = if dry { "would post".to_owned() } else { format!("{} posted", report.posted.len()) };
        out.push_str(&format!("staletick: {} aged row(s), {} digest(s) {status}, {} latched\n", report.swept, report.digests.len(), report.latched));
        if report.late > 0 || report.late_unread > 0 {
            out.push_str(&format!("staletick: {} open row(s) past their own due by more than {}, {} carry a due that does not read\n", report.late, fmt_age(report.due_bound_s as i64), report.late_unread));
        }
        if report.proposals > 0 || report.landed > 0 {
            out.push_str(&format!("staletick: {} close proposal(s) standing, {} of them naming no lead, {} open row(s) whose work reached the trunk after their last note\n", report.proposals, report.unled, report.landed));
        }
        if report.wait_persons > 0 || report.wait_recorded > 0 {
            out.push_str(&format!("staletick: {} open row(s) whose waits-for names a person and holds no row id of the ask, {} hold a row id (ask recorded)\n", report.wait_persons, report.wait_recorded));
        }
        if report.holds > 0 {
            out.push_str(&format!("staletick: {} open row(s) held by a wait that already happened\n", report.holds));
        }
        for why in &report.trunk {
            out.push_str(&format!("staletick: trunk UNREADABLE \u{2014} {why}; no row is named as landed, which is not the same as none\n"));
        }
        for why in &report.hold_unread {
            out.push_str(&format!("staletick: live release UNREADABLE \u{2014} {why}; no hold is named for a commit that is live, which is not the same as none\n"));
        }
    }
    let mut err = String::new();
    for why in &report.unavailable {
        err.push_str(&format!("staletick: source UNAVAILABLE \u{2014} {why}\n"));
    }
    for (owner, why) in &report.failed {
        err.push_str(&format!("staletick: digest to @{owner} FAILED to post: {why} \u{2014} its rows stay unlatched and re-propose next pass\n"));
    }
    let rc = if (!report.unavailable.is_empty() && report.swept == 0) || !report.failed.is_empty() { 1 } else { 0 };
    (rc, out, err)
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn latch_lock_does_not_panic_on_duration_max() {
        let dir = std::env::temp_dir().join(format!("g5-w3-stale-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = Settings::from_values(&Map::new()).unwrap();
        st.ledger.lock_wait = std::time::Duration::MAX;
        let guard = latch_lock(&dir.join("stale.json"), &st);
        assert!(guard.is_some());
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_latch_rejects_oversized_file_before_allocating() {
        let dir = std::env::temp_dir().join(format!("g5-w3-stale-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("stale.json");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len((16 << 20) + 1).unwrap();
        drop(f);
        let res = read_latch(&big);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            res.as_ref().is_err_and(|e| e.contains("bound")),
            "oversized latch must fail the byte bound, got: {res:?}"
        );
    }

    /// danger: false-green: the append's race is the ONLY Err re-proved.
    #[test]
    fn a_torn_record_refuses_on_the_first_read_and_a_moving_one_spends_its_reproves() {
        let dir = std::env::temp_dir().join(format!("g5-w3-stale-reprove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = Settings::from_values(&Map::new()).unwrap();
        st.ledger.lock_poll = std::time::Duration::from_millis(1);

        // Phase one: a record that holds bytes no ledger can hold. Its refusal is the record's own, and it is read once.
        std::fs::write(dir.join(&st.ledger_file), "this is not an append chain\n".repeat(64)).unwrap();
        let torn = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = torn.clone();
        *READ_VERIFY_SEAM.lock().unwrap() = Some(std::sync::Arc::new(move |_n| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some("unknown or torn legacy append chain".to_owned())
        }));
        let read = read_fold(&st, &Tasks::open(&dir));
        let why = read.expect_err("a torn record is an UNKNOWN, never a fold");
        assert!(!the_append_race(&why), "the torn record's refusal is not the append's race, got: {why}");
        assert_eq!(torn.load(std::sync::atomic::Ordering::SeqCst), 1, "a real refusal is read once, got {torn:?}");

        // Phase two: a record that keeps moving under the read. The re-prove is bounded and the last word is still
        // UNAVAILABLE, never the zero of "nothing stale".
        std::fs::write(dir.join(&st.ledger_file), format!("{}\n", json!({"id": "task/1", "kind": "task", "state": "open"}))).unwrap();
        let moving = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = moving.clone();
        *READ_VERIFY_SEAM.lock().unwrap() = Some(std::sync::Arc::new(move |_n| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some("ledger changed during causal verification".to_owned())
        }));
        let read = read_fold(&st, &Tasks::open(&dir));
        *READ_VERIFY_SEAM.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(&dir);
        let why = read.expect_err("a record that keeps moving is an UNKNOWN, never a fold");
        assert_eq!(why, "ledger changed during causal verification");
        assert_eq!(
            moving.load(std::sync::atomic::Ordering::SeqCst),
            READ_VERIFY_ATTEMPTS,
            "the re-prove is bounded by READ_VERIFY_ATTEMPTS, spent on the last attempt"
        );
    }

    /// The append's race is named by the ledger's own closing compare (fleetd-infra `fs::chain::verify_inner`); the record
    /// that is merely absent, or torn, refuses under words this must NOT match.
    #[test]
    fn only_the_append_race_is_reproved_and_no_other_refusal() {
        for race in [
            "ledger changed during causal verification",
            "causal chain changed during verification",
        ] {
            assert!(the_append_race(race), "{race:?} is the append's race");
        }
        for not in [
            "unknown or torn legacy append chain",
            "causal chain content mismatch",
            "the task record /x/follow.jsonl is absent",
        ] {
            assert!(!the_append_race(not), "{not:?} is the record's own answer, not the append's race");
        }
    }

    #[test]
    fn the_digest_names_both_lists_with_what_to_do_and_a_waits_row_stays_out() {
        let now = clock::now();
        let reach = 604_800u64;
        let root = std::env::temp_dir().join(format!("t14625-tooth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let row = |id: &str, owner: &str, extra: Value| -> Map<String, Value> {
            let mut m = json!({"id": id, "state": "open", "owner": owner, "title": id, "project": "p", "created": now - reach as f64})
                .as_object().unwrap().clone();
            for (k, v) in extra.as_object().unwrap() {
                m.insert(k.clone(), v.clone());
            }
            m
        };
        let mut rows: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        rows.insert("task/11".into(), row("task/11", "seat-a", json!({"close_proposal": {"by": "seat-a", "at": now - 172_800.0, "reason": "cured", "flags": ["--cause"]}})));
        rows.insert("task/12".into(), row("task/12", "seat-b", json!({})));
        rows.insert("task/13".into(), row("task/13", "seat-c", json!({"refs": ["waits:task/99"], "close_proposal": {"by": "seat-c", "at": now - 3600.0, "reason": "waiting"}})));
        rows.insert("task/25099".into(), row("task/25099", "seat-d", json!({"waits_for": "the teammate's own clear yes to the list (row de3468bd3db3) and the agent's DRAINED with it", "created": now - 3600.0})));
        // A wait on AN AGENT (a seat in the register) is not a wait on a person: excluded.
        rows.insert("task/24262".into(), row("task/24262", "seat-e", json!({"waits_for": "a build-runner runner to pick it up", "created": now - 3600.0})));
        // A wait on the OWNER is never ended by the sweep: excluded.
        rows.insert("task/25345".into(), row("task/25345", "seat-f", json!({"waits_for": "a medium leaves the house only on the owner's word", "created": now - 3600.0})));
        // A wait on a DATE names no person: excluded.
        rows.insert("task/24897".into(), row("task/24897", "seat-g", json!({"waits_for": "2026-12-27 08:30Z the box comes back", "created": now - 3600.0})));
        // A CLOSED row that still waits on a person and holds no row id: looked at too (the STATES rule) — a finished
        // ask stays work for ever if only open rows are read.
        rows.insert("task/22788".into(), row("task/22788", "seat-h", json!({"state": "done", "waits_for": "a teammate's yes to each email", "created": now - 3600.0})));

        let agents: BTreeSet<String> = ["build-runner", "test-seat"].iter().map(|s| s.to_string()).collect();
        let owner_names = vec!["owner".to_string()];
        let (wp, recorded) = wait_persons(&rows, now, &agents, &owner_names);
        let wp_ids: Vec<&str> = wp.iter().map(|w| w.id.as_str()).collect();
        assert!(wp_ids.contains(&"task/25099"), "the 15099 shape (waits on a person, no row id) MUST land: {wp_ids:?}");
        assert!(!wp_ids.contains(&"task/24262"), "a wait on an agent is not a wait on a person: {wp_ids:?}");
        assert!(!wp_ids.contains(&"task/25345"), "a wait on the owner is never ended by the sweep: {wp_ids:?}");
        assert!(!wp_ids.contains(&"task/24897"), "a wait on a date names no person: {wp_ids:?}");
        assert!(wp_ids.contains(&"task/22788"), "a CLOSED row still waiting on a person is looked at too (STATES rule): {wp_ids:?}");
        assert_eq!(recorded, 0, "no row holds a task row id, so none is recorded");
        // The digest names the person and the row, with what to do.
        let wp_ref: Vec<&WaitPerson> = wp.iter().collect();
        let wtext = digest("seat-d", &[], 0, &[], &[], &[], &wp_ref, &[]);
        assert!(wtext.contains("task/25099"), "the wait-person row is named in the digest:\n{wtext}");
        assert!(wtext.contains("teammate"), "the digest names WHO the wait is on:\n{wtext}");
        rows.insert("task/14".into(), row("task/14", "seat-a", json!({"standdown": {"reason": "held", "until": now - 3600.0, "by": "seat-a", "ts": now - 7200.0}})));
        rows.insert("task/15".into(), row("task/15", "seat-b", json!({"standdown": {"reason": "waits for task/16 to close", "by": "seat-b", "ts": now - 7200.0}})));
        rows.insert("task/16".into(), row("task/16", "seat-d", json!({"state": "done", "standdown": {"reason": "waits for task/15", "by": "seat-d", "ts": now - 7200.0}})));
        rows.insert("task/17".into(), row("task/17", "seat-e", json!({"standdown": {"reason": "waits for task/18 to end", "by": "seat-e", "ts": now - 7200.0}})));
        rows.insert("task/18".into(), row("task/18", "seat-f", json!({"state": "open"})));
        rows.insert("task/19".into(), row("task/19", "seat-g", json!({"standdown": {"reason": "the owner must decide: yes or no", "by": "seat-g", "ts": now - 7200.0}})));
        rows.insert("task/20".into(), row("task/20", "seat-h", json!({"standdown": {"reason": "held", "until": now + 3600.0, "by": "seat-h", "ts": now - 7200.0}})));

        let (props, _) = proposals(&root, &rows, now, reach);
        assert_eq!(props.len(), 1, "only the standing proposal is named: {props:?}");
        assert_eq!(props[0].id, "task/11");
        // What to do about it, in the SAME words `fab task show` gives this row (crate::verbs::close::way_out): the
        // lead's close command when a lead is authored, else the command that makes one nameable.
        assert!(props[0].command.contains("fleet team set p"), "{}", props[0].command);

        let commits = vec![("abc123def456".to_owned(), now - 3600.0, "fix(front): the stale sweep names task/12".to_owned())];
        let (landed, unread) = landed(&rows, &commits, now, reach);
        assert_eq!((unread, landed.len()), (0, 1), "only the row a commit names is landed: {landed:?}");
        assert_eq!(landed[0].id, "task/12");

        let props_ref: Vec<&Proposal> = props.iter().collect();
        let landed_ref: Vec<&Landed> = landed.iter().collect();
        let (holds, hold_unread) = holds_freed(&root, &Settings::from_values(&Map::new()).unwrap(), &rows, now, &Git { timeout: std::time::Duration::from_secs(5) });
        assert!(hold_unread.is_empty(), "the live release read said nothing: {hold_unread:?}");
        assert_eq!(holds.len(), 2, "only the freed holds are named: {holds:?}");
        let hold_ids: Vec<&str> = holds.iter().map(|h| h.id.as_str()).collect();
        assert!(hold_ids.contains(&"task/14"), "the hold whose end ran out is named: {holds:?}");
        assert!(hold_ids.contains(&"task/15"), "the hold naming a closed task is named: {holds:?}");
        let hold_ref: Vec<&HoldFreed> = holds.iter().collect();
        let wp_ref: Vec<&WaitPerson> = wp.iter().collect();
        let text = digest("seat-a", &[], 0, &[], &props_ref, &landed_ref, &wp_ref, &hold_ref);
        let said = |what: &str| text.lines().find(|l| l.contains(what)).unwrap_or_default().to_owned();
        for (row, want) in [("task/11", "confirm it or say why not"), ("task/12", "landed: criterion met?"), ("task/14", "end the hold")] {
            let line = said(row);
            assert!(!line.is_empty(), "{row} is not named in the digest:\n{text}");
            assert!(line.contains(want), "{row} is named with no {want}: {line}");
        }
        assert!(!text.contains("task/13"), "a waits row is out of both lists: {text}");
        assert!(!text.contains("task/17"), "a hold waiting on an open task is not freed: {text}");
        assert!(!text.contains("task/19"), "a hold waiting on a person is not this list's: {text}");
        assert!(!text.contains("task/20"), "a hold whose end is ahead is not named: {text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_tick_posts_to_live_front_chat_store_not_global_chat() {
        let dir = std::env::temp_dir().join(format!("g5-stale-split-chat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let front = dir.join(fleetd_chat::store::FRONT_STATE_DIR);
        std::fs::create_dir_all(front.join("chat")).unwrap();
        let st = Settings::load(&dir).unwrap();
        let old = clock::now() - (st.stale_untouched_after_s as f64 + 3600.0);
        let mut rows = BTreeMap::new();
        rows.insert(
            "task/777".to_owned(),
            json!({"id": "task/777", "status": "open", "owner": "seat-a", "title": "aged item", "last_updated": old})
                .as_object()
                .unwrap()
                .clone(),
        );

        let (rc, _out, err) = tick(&dir, &st, &rows, &[], false, false, false);
        let store = fleetd_chat::store::resolve_chat_store(&dir, None);
        let posted = fleetd_chat::read::read_room_all(&store, &st.alerts_room).unwrap_or_default();
        let stale_exists = dir.join("chat").join(format!("{}.jsonl", st.alerts_room)).exists();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(rc, 0, "stale tick failed: {err}");
        assert!(!stale_exists, "stale sweep must not write into stale <global>/chat/alerts.jsonl");
        assert_eq!(posted.len(), 1, "digest must land in live front chat store: {posted:?}");
        assert!(posted[0].text.as_deref().unwrap_or_default().contains("task/777"));
    }

    #[test]
    fn the_replay_names_the_passed_holds_and_at_most_three_false() {
        let dir = std::env::temp_dir().join(format!("t15507-replay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // A throwaway repo with two commits: the ancestor is the commit a hold text names, the descendant (HEAD) is
        // the live release. `is_ancestor` (the SAME reader `holds_freed` runs) then answers the named sha live.
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = Git { timeout: std::time::Duration::from_secs(5) };
        let setup: [&[&str]; 3] = [
            &["init", "-q"],
            &["config", "user.email", "replay@test"],
            &["config", "user.name", "replay"],
        ];
        for args in setup {
            let ran = git.run(&repo, args);
            assert!(ran.ok(), "git {} failed: {}", args.join(" "), ran.err);
        }
        let first = git.run(&repo, &["commit", "--allow-empty", "-q", "-m", "first"]);
        assert!(first.ok(), "git commit failed: {}", first.err);
        let first_sha = {
            let ran = git.run(&repo, &["rev-parse", "HEAD"]);
            assert!(ran.ok(), "git rev-parse failed: {}", ran.err);
            ran.out.trim().to_owned()
        };
        let second = git.run(&repo, &["commit", "--allow-empty", "-q", "-m", "second"]);
        assert!(second.ok(), "git commit failed: {}", second.err);
        let live_sha = {
            let ran = git.run(&repo, &["rev-parse", "HEAD"]);
            assert!(ran.ok(), "git rev-parse failed: {}", ran.err);
            ran.out.trim().to_owned()
        };
        // A commit that is NOT an ancestor of live: a side branch off the first commit, so it is in the repo (git can
        // resolve it) but is not on live's history (is_ancestor answers no). This is the sha the not-live arm asks of
        // git and gets a real "not held" for — a 40-zero sha would never be asked, because [`sha_tokens`] wants a
        // lowercase letter and git cannot resolve it.
        let side = git.run(&repo, &["branch", "side", &first_sha]);
        assert!(side.ok(), "git branch failed: {}", side.err);
        let checkout_side = git.run(&repo, &["checkout", "-q", "side"]);
        assert!(checkout_side.ok(), "git checkout failed: {}", checkout_side.err);
        let side_commit = git.run(&repo, &["commit", "--allow-empty", "-q", "-m", "side-commit"]);
        assert!(side_commit.ok(), "git commit failed: {}", side_commit.err);
        let not_live_sha = {
            let ran = git.run(&repo, &["rev-parse", "HEAD"]);
            assert!(ran.ok(), "git rev-parse failed: {}", ran.err);
            ran.out.trim().to_owned()
        };
        // No need to check back out: the estate's `live` names live_sha by hash, and is_ancestor is asked of git over
        // the object database, so HEAD does not matter for the read. The side commit stays a real object git can
        // resolve but not an ancestor of live_sha.

        // The estate the replay reads its live release from: <dir>/estate/{releases,live}, the shape
        // `estate_live_release_commit` answers, with `live` naming the live commit (HEAD) above.
        let estate = dir.join("estate");
        std::fs::create_dir_all(estate.join("releases").join(&live_sha)).unwrap();
        std::os::unix::fs::symlink(estate.join("releases").join(&live_sha), estate.join("live")).unwrap();
        let mut settings = Map::new();
        settings.insert(
            fleetd_seats::seathooks::ESTATE_ROOT_KEY.to_owned(),
            Value::String(estate.display().to_string()),
        );
        std::fs::write(dir.join("settings.json"), Value::Object(settings).to_string()).unwrap();

        let mut st = Settings::from_values(&Map::new()).unwrap();
        // The replay reads its live release and its checkout from the throwaway estate and repo above, never from
        // the hub's: `land.meter.repo` names the checkout `holds_freed` reads the live commits from.
        st.measured_repo = repo.display().to_string();

        let now = clock::now();
        let reach = 604_800u64;
        // The record shape `holds_freed` reads: a nested `standdown` whose `until` is the instant the record stores as
        // a JSON number (crate::update::hold_over writes it as Option<f64>), not the journal's rendered string.
        let row = |id: &str, owner: &str, hold_reason: &str, ends: Value, until: Value, state: &str| -> Map<String, Value> {
            json!({
                "id": id, "state": state, "owner": owner, "title": id, "created": now - reach as f64,
                "hold_reason": hold_reason, "ends": ends, "until": until,
                "standdown": {"reason": hold_reason, "ends": ends, "until": until, "by": owner, "ts": now - 3600.0},
            })
            .as_object()
            .unwrap()
            .clone()
        };
        let mut rows: BTreeMap<String, Map<String, Value>> = BTreeMap::new();

        // VERDICT PASSED, arm end_passed: twelve rows whose written end ran out (`until` a past instant).
        let past = now - 7_200.0;
        let mut passed: BTreeSet<String> = BTreeSet::new();
        for (i, owner) in ["seat-a", "seat-b", "seat-c", "seat-d", "seat-e", "seat-f", "seat-g", "seat-h", "seat-i", "seat-j", "seat-k", "seat-l"].iter().enumerate() {
            let id = format!("task/100{i:02}");
            rows.insert(id.clone(), row(&id, owner, "build after the event", json!(null), json!(past), "open"));
            passed.insert(id);
        }

        // VERDICT PASSED, arm names_closed_task: a row whose hold text names a task the fold answers closed.
        let closed_id = "task/9000".to_owned();
        rows.insert(closed_id.clone(), row(&closed_id, "seat-z", "the ask this hold rests on", json!(null), json!(now + 3_600.0), "done"));
        let names_id = "task/100c".to_owned();
        rows.insert(names_id.clone(), row(&names_id, "seat-m", &format!("waits for {closed_id} to land"), json!(null), json!(now + 3_600.0), "open"));
        passed.insert(names_id);

        // VERDICT PASSED, arm live_commits: a row whose hold text names the ancestor commit, which the live release
        // (HEAD) holds. Its own end is ahead, so the sha is the only arm that can name it.
        let live_id = "task/100d".to_owned();
        rows.insert(live_id.clone(), row(&live_id, "seat-n", &format!("waits for the next version; {first_sha} read whole"), json!(null), json!(now + 3_600.0), "open"));
        passed.insert(live_id);

        // NOT PASSED — more than 3 rows a naive "name everything" detector would wrongly name, so the false assert
        // has a real tooth: a detector that names every open held row would name 5 false and the assert (<=3) fails.
        // (a) a hold whose end is still AHEAD (no arm fires).
        let ahead_id = "task/100e".to_owned();
        rows.insert(ahead_id.clone(), row(&ahead_id, "seat-o", "build after the next version", json!(null), json!(now + 86_400.0), "open"));
        // (b) a hold waiting on a PERSON: marked `waits:owner`, so [`waits_on_person`] keeps it out even though its end passed.
        let person_id = "task/100f".to_owned();
        let mut person_row = row(&person_id, "seat-p", "the owner must answer first", json!(null), json!(past), "open");
        person_row.insert("waits".to_owned(), json!("owner"));
        rows.insert(person_id.clone(), person_row);
        // (c) a hold naming a commit the live release does NOT hold: the side commit, which git CAN resolve (it is a
        // real object) but is NOT an ancestor of live, so is_ancestor answers no. (A 40-zero sha would never be asked
        // of git at all, because sha_tokens wants a lowercase letter; this sha is asked and gets a real "not held".)
        let notlive_id = "task/100g".to_owned();
        rows.insert(notlive_id.clone(), row(&notlive_id, "seat-q", &format!("waits for {not_live_sha}"), json!(null), json!(now + 3_600.0), "open"));
        // (d) a hold whose text names a task that is still OPEN (names_closed_task finds nothing).
        let open_named_id = "task/100h".to_owned();
        rows.insert(open_named_id.clone(), row(&open_named_id, "seat-r", "waits for task/100e to finish", json!(null), json!(now + 3_600.0), "open"));
        // (e) a hold with NO written end and NO sha and NO closed task named: every arm stays silent.
        let no_end_id = "task/100i".to_owned();
        rows.insert(no_end_id.clone(), row(&no_end_id, "seat-s", "held for a reason nobody wrote down", json!(null), json!(Value::Null), "open"));

        let (holds, hold_unread) = holds_freed(&dir, &st, &rows, now, &git);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(hold_unread.is_empty(), "the live release read said something: {hold_unread:?}");

        let named: BTreeSet<String> = holds.iter().map(|h| h.id.clone()).collect();
        // The verdict set is the INDEPENDENT list above, not the fixture's own keys: a false is a named row its verdict
        // does not mark PASSED. The fixture carries 5 NOT-PASSED rows a name-everything detector would wrongly name.
        let found = named.iter().filter(|id| passed.contains(*id)).count();
        let false_positive = named.len() - found;
        // The bar: at least 12 verdict-PASSED rows named, at most 3 false.
        assert!(found >= 12, "the sweep named only {found} of the verdict-PASSED holds: {named:?}");
        assert!(false_positive <= 3, "the sweep named {false_positive} rows its verdict does not mark PASSED: {named:?}");
        // The five NOT-PASSED rows must EACH stay out on their own: a detector that names them (even two of them,
        // which the <=3 bar above would still let through) is a failure, so each is named here explicitly.
        for not_passed in [&ahead_id, &person_id, &notlive_id, &open_named_id, &no_end_id] {
            assert!(!named.contains(not_passed), "the sweep wrongly named NOT-PASSED row {not_passed}: {named:?}");
        }

        let live_hold_id = "task/100d".to_owned();
        let two = std::env::temp_dir().join(format!("t16704-two-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&two);
        std::fs::create_dir_all(two.join("repo")).unwrap();
        std::fs::create_dir_all(two.join("estate").join("releases")).unwrap();
        let repo2 = two.join("repo");
        let setup2: [&[&str]; 3] = [
            &["init", "-q"],
            &["config", "user.email", "replay@test"],
            &["config", "user.name", "replay"],
        ];
        for args in setup2 {
            let ran = git.run(&repo2, args);
            assert!(ran.ok(), "git {} failed: {}", args.join(" "), ran.err);
        }
        let head = |git: &Git, repo: &Path| -> String {
            let ran = git.run(repo, &["rev-parse", "HEAD"]);
            assert!(ran.ok(), "git rev-parse failed: {}", ran.err);
            ran.out.trim().to_owned()
        };
        let ancestor = git.run(&repo2, &["commit", "--allow-empty", "-q", "-m", "ancestor"]);
        assert!(ancestor.ok(), "git commit failed: {}", ancestor.err);
        let ancestor_sha = head(&git, &repo2);
        let descendant = git.run(&repo2, &["commit", "--allow-empty", "-q", "-m", "descendant"]);
        assert!(descendant.ok(), "git commit failed: {}", descendant.err);
        let live2 = head(&git, &repo2);
        std::fs::create_dir_all(two.join("estate").join("releases").join(&live2)).unwrap();
        std::os::unix::fs::symlink(two.join("estate").join("releases").join(&live2), two.join("estate").join("live")).unwrap();
        let mut two_settings = Map::new();
        two_settings.insert(
            fleetd_seats::seathooks::ESTATE_ROOT_KEY.to_owned(),
            Value::String(two.join("estate").display().to_string()),
        );
        std::fs::write(two.join("settings.json"), Value::Object(two_settings).to_string()).unwrap();
        let mut two_st = Settings::from_values(&Map::new()).unwrap();
        two_st.measured_repo = repo2.display().to_string();
        // One row whose hold names an ANCESTOR of live2 and whose end is AHEAD: live_commits is the only arm that
        // can name it, so what it says is exactly what the arm says.
        let mut one: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        one.insert(live_hold_id.clone(), row(&live_hold_id, "seat-n", &format!("waits for {ancestor_sha}"), json!(null), json!(now + 3_600.0), "open"));

        // CONTROL, where the thing would be: a readable checkout and a readable `live` name the hold.
        let (named_ok, why) = holds_freed(&two, &two_st, &one, now, &git);
        assert!(why.is_empty(), "a readable read said the live release was not read: {why:?}");
        assert!(named_ok.iter().any(|h| h.id == live_hold_id), "the control hold was not named on a readable read: {named_ok:?}");

        // (a) A CHECKOUT THAT IS NO REPOSITORY: the read fails and says why, and names no hold.
        let no_repo = two.join("no-repo");
        std::fs::create_dir_all(&no_repo).unwrap();
        let mut no_repo_st = Settings::from_values(&Map::new()).unwrap();
        no_repo_st.measured_repo = no_repo.display().to_string();
        let (holds, why) = holds_freed(&two, &no_repo_st, &one, now, &git);
        assert!(holds.is_empty(), "a checkout that is no repository named a hold: {holds:?}");
        assert_eq!(why.len(), 1, "a checkout that is no repository said neither read nor unread: {why:?}");
        assert!(why[0].contains("not a git repository"), "the reason does not name the checkout that did not read: {:?}", why[0]);

        // (b) A LIVE RELEASE THAT DOES NOT READ: the estate's `live` names nothing, so the read fails and says why.
        std::fs::remove_dir_all(two.join("estate").join("live")).unwrap();
        let (holds, why) = holds_freed(&two, &two_st, &one, now, &git);
        assert!(holds.is_empty(), "a live release that does not read named a hold: {holds:?}");
        assert_eq!(why.len(), 1, "a live release that does not read said neither read nor unread: {why:?}");
        assert!(why[0].contains("no live release"), "the reason does not say the live release was not read: {:?}", why[0]);
        let _ = std::fs::remove_dir_all(&two);
    }
}

#[cfg(test)]
mod end_asks_machine_tests {
    use super::*;
    use crate::record::{Expect, Record};
    use crate::settings::Settings as TaskSettings;
    use serde_json::json;

    /// A bare estate: `root` holds the task record and the chat store beside it, as `resolve_chat_store(root, None)` reads
    /// them with no front dir. seat-a owns the row; seat-b is the seat a hand-off names.
    fn estate(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("g5-end-asks-machine-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        std::fs::write(dir.join("chat/.roster.json"), json!({"seat-a": {}, "seat-b": {}}).to_string()).unwrap();
        dir
    }

    fn row(id: &str, owner: &str, at: f64) -> Value {
        json!({"id": id, "kind": "task", "state": "open", "title": id, "owner": owner, "refs": [],
            "next": "do it", "due": at + 86_400.0, "created": at - 60.0, "rev": 1, "ev": "add", "by": owner, "at": at - 30.0})
    }

    fn write_rows(dir: &std::path::Path, rows: &[Value]) {
        let body: String = rows.iter().map(|r| format!("{}\n", r)).collect();
        std::fs::write(dir.join("follow.jsonl"), body).unwrap();
    }

    /// Close `id` through the record's own door: `state` becomes `done` and `closed.at` is stamped now, the shape
    /// [`record::closed`] and the [`end_asks`] closure read.
    fn close(dir: &std::path::Path, id: &str) {
        let st = TaskSettings::load(dir).unwrap();
        let mut rec = Record::open(dir, st).unwrap();
        rec.locked(|r| {
            let prev = r.full(id)?.unwrap_or_else(|| row(id, "seat-a", crate::clock::now()).as_object().unwrap().clone());
            let mut new = prev.clone();
            new.insert("state".into(), json!("done"));
            new.insert("closed".into(), json!({"at": crate::clock::now(), "by": "seat-a", "why": "done"}));
            r.publish(new, Expect::Row(&prev))
        }).unwrap();
    }

    /// A machine row of `sender` into `seat`'s DM lane, posted the way the real hand-off / recheck post it (`machine_row_next`
    /// under the subsystem, text addressed with `@seat`), and answered with its row id.
    fn machine_dm(dir: &std::path::Path, seat: &str, sender: &str, text: &str) -> String {
        let store = fleetd_chat::store::resolve_chat_store(dir, None);
        store.ensure_dirs().unwrap();
        let lane = fleetd_chat::store::dm_room(seat);
        let addressed = fleetd_chat::store::address_dm_text(seat, text);
        let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
        fleetd_chat::post::machine_row_next(&store, &lane, sender, &addressed, seed.as_ref(), None, None)
            .expect("the machine row posts")
            .id
            .expect("the machine row carries an id")
    }

    /// A `bones` row into `seat`'s DM lane, posted the way the real standdown-watch posts it: `machine_row` under the
    /// subsystem with the RAW text, which begins `[ACT] @seat ...` and is NOT addressed with a leading `@seat` (the bones
    /// tell posts the text as built, standdownwatch.rs:159). Answered with its row id.
    fn bones_dm(dir: &std::path::Path, seat: &str, text: &str) -> String {
        let store = fleetd_chat::store::resolve_chat_store(dir, None);
        store.ensure_dirs().unwrap();
        let lane = fleetd_chat::store::dm_room(seat);
        let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
        fleetd_chat::post::machine_row_next(&store, &lane, "bones", text, seed.as_ref(), None, None)
            .expect("the bones row posts")
            .id
            .expect("the bones row carries an id")
    }

    /// The ids of the rows `seat` still owes, as `fleet chat pending` reads them.
    fn owed_ids(dir: &std::path::Path, seat: &str) -> Vec<String> {
        let store = fleetd_chat::store::resolve_chat_store(dir, None);
        let settings = fleetd_chat::settings::Settings::new(dir);
        let view = fleetd_chat::pending::Pending { store: &store, settings: &settings };
        let (_, rows, _) = view.comms_owed_rows(seat).unwrap();
        let mut ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        ids.sort();
        ids
    }

    /// The replay the row's `test` names: a hand-off to a seat, then a close, then `stale::end_asks`; that seat's pending
    /// names nothing. With the task still open it still names it; task/12 closed leaves the ask of task/123.
    #[test]
    fn end_asks_withdraws_the_machine_ask_of_a_task_that_ended_and_no_other() {
        let now = crate::clock::now();
        let handoff = |dir: &std::path::Path, seat: &str, rid: &str| {
            machine_dm(dir, seat, "goal-steps", &format!("[ACT] {rid} is yours now: seat-a handed it to you."))
        };

        // Phase one: task/12 handed to seat-b (the goal-steps "is yours now" row), task/123 handed too, then task/12
        // closed. `end_asks` withdraws the ask of task/12 and leaves the ask of task/123: the id is matched whole.
        // The task rows are owned by seat-b, the reader the notice is addressed to (the real hand-off posts the notice
        // to the task's owner, handoff.rs:1216).
        let dir = estate("closed");
        write_rows(&dir, &[row("task/12", "seat-b", now), row("task/123", "seat-b", now)]);
        let twelve = handoff(&dir, "seat-b", "task/12");
        let hundred_twenty_three = handoff(&dir, "seat-b", "task/123");
        close(&dir, "task/12");
        let ended = end_asks(&dir, &Tasks::open(&dir), false).unwrap();
        let owes = owed_ids(&dir, "seat-b");
        assert!(!owes.contains(&twelve), "the ended task's ask is withdrawn and seat-b owes nothing of it: {owes:?}");
        assert!(owes.contains(&hundred_twenty_three), "task/12 closed leaves the ask of task/123: {owes:?}");
        assert!(ended.iter().any(|(_, _, ids)| ids.contains(&"task/12".to_string())), "the ended task is named: {ended:?}");

        // Phase two: the same hand-off with the task STILL OPEN ends nothing, and seat-b still owes it. The task is owned
        // by seat-b, the reader the notice is addressed to.
        let open = estate("open");
        write_rows(&open, &[row("task/12", "seat-b", now)]);
        let twelve = handoff(&open, "seat-b", "task/12");
        let ended = end_asks(&open, &Tasks::open(&open), false).unwrap();
        let owes = owed_ids(&open, "seat-b");
        assert!(ended.is_empty(), "an open task's ask is not withdrawn: {ended:?}");
        assert!(owes.contains(&twelve), "seat-b still owes the open task's ask: {owes:?}");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&open);
    }

    /// The `bones` half of the criterion: "the time you set to look again" once the task ends. A recheck row is posted
    /// the way the standdown-watch posts it (raw text, `[ACT] @seat ...`, no leading `@seat`), the task closes, then
    /// `stale::end_asks`: that seat owes nothing. With the task still open it still names it.
    // danger: reached-people: a stale owed recheck notice reaches the seat as an unfinished ask forever
    #[test]
    fn end_asks_withdraws_the_bones_recheck_row_of_a_task_that_ended_and_no_other() {
        let now = crate::clock::now();

        let dir = estate("bones-closed");
        write_rows(&dir, &[row("task/12", "seat-b", now)]);
        let recheck = bones_dm(&dir, "seat-b", "[ACT] @seat-b task/12: the time you set to look again has come: do it");
        close(&dir, "task/12");
        let ended = end_asks(&dir, &Tasks::open(&dir), false).unwrap();
        let owes = owed_ids(&dir, "seat-b");
        assert!(!owes.contains(&recheck), "the ended task's recheck row is withdrawn and seat-b owes nothing of it: {owes:?}");
        assert!(ended.iter().any(|(_, _, ids)| ids.contains(&"task/12".to_string())), "the ended task is named: {ended:?}");
        let _ = std::fs::remove_dir_all(&dir);

        let open = estate("bones-open");
        write_rows(&open, &[row("task/12", "seat-b", now)]);
        let recheck = bones_dm(&open, "seat-b", "[ACT] @seat-b task/12: the time you set to look again has come: do it");
        let ended = end_asks(&open, &Tasks::open(&open), false).unwrap();
        let owes = owed_ids(&open, "seat-b");
        assert!(ended.is_empty(), "an open task's recheck row is not withdrawn: {ended:?}");
        assert!(owes.contains(&recheck), "seat-b still owes the open task's recheck row: {owes:?}");
        let _ = std::fs::remove_dir_all(&open);
    }

    /// The exact-opener guard: a `[ACT]` row of either sender that is NOT one of the two notices stays owed even when a
    /// task it mentions ends. A bones "fleet land, ... not landed" refusal, a bones "your rows are live at" page, a
    /// goal-steps `[ACT]` row whose id is not the first token, a goal-steps comment-ask, and the batched "are yours now"
    /// notice all survive task/12's close; the seat still owes them.
    // danger: reached-people: a needed look is withdrawn from the seat because a task it merely mentions ended
    #[test]
    fn end_asks_leaves_another_act_row_of_either_sender_owed_when_its_task_ends() {
        let now = crate::clock::now();
        let dir = estate("other-act");
        write_rows(&dir, &[row("task/12", "seat-b", now)]);
        let not_landed = bones_dm(&dir, "seat-b", "[ACT] @seat-b fleet land, demo: not landed: lane/helper-fleet-demotc-qwen-2-task-17390 (11111111): the type check is red when merged onto main; next: merge main into the branch, commit, and enter again");
        let live = bones_dm(&dir, "seat-b", "[ACT] @seat-b your rows are live at 2026-12-26T13:00Z (release 0123456789):\n- task/12 (t) sha a1b2c3d4e5: x");
        let wrong_first = machine_dm(&dir, "seat-b", "goal-steps", "[ACT] the type check is red for task/12: merge main and enter again");
        let comment_ask = machine_dm(&dir, "seat-b", "goal-steps", "[ACT] task/12: seat-a asked you in a comment: \"@seat-b is the count complete\" — answer with: fab task comment task/12 '<your answer>'");
        let batched = machine_dm(&dir, "seat-b", "goal-steps", "[ACT] task/12, task/13 are yours now: seat-a handed them to you");
        close(&dir, "task/12");
        let ended = end_asks(&dir, &Tasks::open(&dir), false).unwrap();
        let owes = owed_ids(&dir, "seat-b");
        assert!(owes.contains(&not_landed), "a bones not-landed refusal stays owed: {owes:?}");
        assert!(owes.contains(&live), "a bones rows-live page stays owed: {owes:?}");
        assert!(owes.contains(&wrong_first), "a goal-steps row whose first token is not an id stays owed: {owes:?}");
        assert!(owes.contains(&comment_ask), "a goal-steps comment-ask stays owed: {owes:?}");
        assert!(owes.contains(&batched), "a batched 'are yours now' notice stays owed: {owes:?}");
        assert!(ended.is_empty(), "no task is withdrawn by a row that is not one of the two notices: {ended:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The two kept-open endings the criterion names: a task handed on (its owner is no longer the reader) ends its
    /// "is yours now" row, and — for the recheck opening — a moved look (the recheck time lies ahead again) ends it.
    /// A task still owned by the reader, or with no recheck time, keeps its row.
    // danger: reached-people: a stale owed notice reaches the seat as an unfinished ask forever
    #[test]
    fn end_asks_withdraws_a_handed_on_and_a_moved_look_and_leaves_the_rest() {
        let now = crate::clock::now();

        // Handed on: task/12 was handed to seat-b (the notice is addressed to seat-b), then the owner changed to seat-c.
        let dir = estate("handed-on");
        write_rows(&dir, &[json!({"id": "task/12", "kind": "task", "state": "open", "title": "task/12", "owner": "seat-c", "refs": [],
            "next": "do it", "due": now + 86_400.0, "created": now - 60.0, "rev": 1, "ev": "add", "by": "seat-a", "at": now - 30.0})]);
        let notice = machine_dm(&dir, "seat-b", "goal-steps", "[ACT] task/12 is yours now: seat-a handed it to you.");
        let ended = end_asks(&dir, &Tasks::open(&dir), false).unwrap();
        let owes = owed_ids(&dir, "seat-b");
        assert!(!owes.contains(&notice), "a handed-on task's notice is withdrawn: {owes:?}");
        assert!(ended.iter().any(|(_, _, ids)| ids.contains(&"task/12".to_string())), "the handed-on task is named: {ended:?}");
        let _ = std::fs::remove_dir_all(&dir);

        // Still the reader's: task/13 is still owned by seat-b, so its notice stays owed.
        let dir = estate("still-own");
        write_rows(&dir, &[row("task/13", "seat-b", now)]);
        let notice = machine_dm(&dir, "seat-b", "goal-steps", "[ACT] task/13 is yours now: seat-a handed it to you.");
        let ended = end_asks(&dir, &Tasks::open(&dir), false).unwrap();
        let owes = owed_ids(&dir, "seat-b");
        assert!(ended.is_empty(), "a task still owned by the reader is not withdrawn: {ended:?}");
        assert!(owes.contains(&notice), "a task still owned by the reader keeps its notice: {owes:?}");
        let _ = std::fs::remove_dir_all(&dir);

        // Look moved: task/14 has a recheck time ahead of now, so its recheck notice ends.
        let dir = estate("look-moved");
        write_rows(&dir, &[json!({"id": "task/14", "kind": "task", "state": "open", "title": "task/14", "owner": "seat-b", "refs": [],
            "next": "do it", "created": now - 60.0, "rev": 1, "ev": "add", "by": "seat-a", "at": now - 30.0,
            "touched": now, "recheck_s": 3600.0})]);
        let recheck = bones_dm(&dir, "seat-b", "[ACT] @seat-b task/14: the time you set to look again has come: do it");
        let ended = end_asks(&dir, &Tasks::open(&dir), false).unwrap();
        let owes = owed_ids(&dir, "seat-b");
        assert!(!owes.contains(&recheck), "a moved look's recheck row is withdrawn: {owes:?}");
        assert!(ended.iter().any(|(_, _, ids)| ids.contains(&"task/14".to_string())), "the moved-look task is named: {ended:?}");
        let _ = std::fs::remove_dir_all(&dir);

        // No recheck time: task/15 has no recheck_s, so its recheck notice stays owed (the look did not move).
        let dir = estate("no-recheck");
        write_rows(&dir, &[row("task/15", "seat-b", now)]);
        let recheck = bones_dm(&dir, "seat-b", "[ACT] @seat-b task/15: the time you set to look again has come: do it");
        let ended = end_asks(&dir, &Tasks::open(&dir), false).unwrap();
        let owes = owed_ids(&dir, "seat-b");
        assert!(ended.is_empty(), "a task with no recheck time is not withdrawn: {ended:?}");
        assert!(owes.contains(&recheck), "a task with no recheck time keeps its recheck row: {owes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
