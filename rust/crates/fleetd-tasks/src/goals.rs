//! A round (`fab goal round`, and each due recheck on the clock) runs the check through `goalloop.run_argv`: crate::goalround.
//! `--host NODE` pins rounds via `goalround::host_argv` and checks `console.fabd_client_root` when bound (`verify_host_known`).
//! Owner-criteria goals (`fab goal add --words-ref ...`, `propose`, `measure`, `report`, `supersede`, `list --criteria`,
//! `cycle`, `sync`, `reconcile`) dispatch to `crate::goalcriteria`.

use crate::argv::{self, Arity, Flag};
use crate::clock::{iso, now, parse_duration, parse_stamp};
use crate::owner::{posture, py, truthy};
use crate::record::{closed, s, Expect, Record, Row};
use crate::settings::Settings;
use fleetd_infra::intent::PRIORITIES;
use crate::text::{self, field, repr};
use crate::verbs::{self, said, Say};
use crate::Tasks;
use fleetd_infra::duty::Roster;
use serde_json::{json, Map, Value};
use std::path::Path;

pub(crate) const GOAL_USAGE: &str = "usage: fab goal add TITLE... (--due WHEN | --recheck DUR) [--check CMD --bar '<=N'|'>=N' [--repo DIR] [--input PATH]... [--host NODE]] [--criterion TEXT]... [--ref REF]... [--owner SEAT] [--next TEXT] [--priority P0-P3] [--project NAME]\n       fab goal show|history ID | list [--all] [--json] | round ID | slowed ID TEXT... | done ID EVIDENCE... | abandon ID WHY... | revise ID [--title T] [--do TEXT --where TEXT --takes TEXT --if-not TEXT --tried TEXT] [--next T] [--owner S [--force --reason TEXT [--apply]]] [--due WHEN|--no-due] [--recheck DUR|--no-recheck] [--check CMD] [--bar B] [--repo DIR] [--input PATH]... [--host NODE|--no-host] [--project NAME] [--add-label LABEL]... [--remove-label LABEL]... [--because TEXT] | report [--since WHEN]\n       fab goal observed goal/N --evidence EVIDENCE [--close] (independent check of a legacy goal)\n       --host NODE makes the check host-bound: every round runs pinned hard on that node or records RED there, never another machine's number. It needs a fab runner in goalloop.run_argv and a node `fab nodes` lists.";
pub(crate) const GOAL_HELP: &str = "usage: fab goal add TITLE... (--due WHEN | --recheck DUR) [--check CMD --bar '<=N'|'>=N' [--repo DIR] [--input PATH]... [--host NODE]] [--criterion TEXT]... [--ref REF]... [--owner SEAT] [--next TEXT] [--priority P0-P3] [--project NAME]\n       fab goal show|history ID | list [--all] [--json] | round ID | slowed ID TEXT... | done ID EVIDENCE... | abandon ID WHY... | revise ID [--title T] [--do TEXT --where TEXT --takes TEXT --if-not TEXT --tried TEXT] [--next T] [--owner S [--force --reason TEXT [--apply]]] [--due WHEN|--no-due] [--recheck DUR|--no-recheck] [--check CMD] [--bar B] [--repo DIR] [--input PATH]... [--host NODE|--no-host] [--project NAME] [--add-label LABEL]... [--remove-label LABEL]... [--because TEXT] | report [--since WHEN]\n       fab goal observed goal/N --evidence EVIDENCE [--close] (independent check of a legacy goal)\n       --host NODE makes the check host-bound: every round runs pinned hard on that node or records RED there, never another machine's number. It needs a fab runner in goalloop.run_argv and a node `fab nodes` lists.\nusage: fab goal add TITLE... --owner SEAT --words-ref REF (--act TEXT (--due WHEN|--recheck DUR) | --from ID) [--why TEXT] [--project NAME] [--priority RANK] [--force-new --because TEXT]\n       fab goal propose ID | revise ID | measure ID KEY --pass VALUE|--fail VALUE --how CMD [--ref REF]\n       fab goal report ID POST | supersede ID --owner-ref REF [--by ID]\n       fab goal show ID [--json] | list --criteria [--all|--done] [--json] | cycle [--since WHEN|--days N] [--json] | sync\n       fab goal reconcile --cursor SHA256 (admitted seats.manage operator; completes only a proved durable intent)\nadd reads WORDS: then CRITERIA: on stdin. Each criterion is '- outcome :: proof'; exactly one '-!' tests his why.\nrevise reads CRITERIA: only. Approval, evidence after that approval, closed children and an actual report are required for done.";
pub(crate) const STEP_USAGE: &str = "usage: fleet step TASK --act TEXT [--owner SEAT [--force --reason TEXT [--apply]]] [--priority P0-P3] (--due WHEN | --recheck DUR) [--waits-for TEXT] [--dry-run] | fleet step TASK [--done EVIDENCE [--open-children-stay] | --abandon WHY | --clear] [--dry-run] | fleet step --list [--json] | fleet step --import PATH [--dry-run]";

const GOAL_FLAGS: [Flag; 31] = [
    Flag("--do", "do", Arity::Value),
    Flag("--where", "where", Arity::Value),
    Flag("--takes", "takes", Arity::Value),
    Flag("--if-not", "if_not", Arity::Value),
    Flag("--tried", "tried", Arity::Value),
    Flag("--due", "due", Arity::Value),
    Flag("--recheck", "recheck", Arity::Value),
    Flag("--check", "check", Arity::Value),
    Flag("--bar", "bar", Arity::Value),
    Flag("--repo", "repo", Arity::Value),
    Flag("--criterion", "criteria", Arity::Many),
    Flag("--ref", "refs", Arity::Many),
    Flag("--owner", "owner", Arity::Value),
    Flag("--next", "next", Arity::Value),
    Flag("--title", "title", Arity::Value),
    Flag("--no-due", "no_due", Arity::Switch),
    Flag("--no-recheck", "no_recheck", Arity::Switch),
    Flag("--json", "json", Arity::Switch),
    Flag("--all", "all", Arity::Switch),
    Flag("--since", "since", Arity::Value),
    Flag("--priority", "priority", Arity::Value),
    Flag("--project", "project", Arity::Value),
    Flag("--because", "because", Arity::Value),
    Flag("--add-label", "add_label", Arity::Many),
    Flag("--remove-label", "remove_label", Arity::Many),
    Flag("--input", "inputs", Arity::Many),
    Flag("--host", "host", Arity::Value),
    Flag("--no-host", "no_host", Arity::Switch),
    Flag("--force", "force", Arity::Switch),
    Flag("--reason", "reason", Arity::Value),
    Flag("--apply", "apply", Arity::Switch),
];

const OBSERVED_FLAGS: [Flag; 2] = [
    Flag("--evidence", "evidence", Arity::Value),
    Flag("--close", "close", Arity::Switch),
];
const OBSERVED_USAGE: &str = "fab goal observed: use goal/N --evidence EVIDENCE [--close]";
/// The commit-proof door's refusal for the `fab goal` path, which does not yet thread the row's cwd and the `--repo`
/// override the door needs (crate::commitproof proves it on `fab task close|observed`): a goal that closes on a cited
/// commit is refused by name rather than taken on trust.
const COMMIT_PROOF_REFUSED: &str = "a cited commit is proven by the commit-proof door (crate::commitproof: resolved, an ancestor of the trunk, touching the row's paths), which `fab goal` does not yet thread a checkout into; prove it with `fab task observed`, or describe the outcome without a sha; nothing was recorded";

const STEP_FLAGS: [Flag; 20] = [
    Flag("--act", "next", Arity::Value),
    Flag("--owner", "owner", Arity::Value),
    Flag("--due", "due", Arity::Value),
    Flag("--waits-for", "waits_for", Arity::Value),
    Flag("--recheck", "recheck", Arity::Value),
    Flag("--done", "done", Arity::Value),
    Flag("--abandon", "abandon", Arity::Value),
    Flag("--clear", "clear", Arity::Switch),
    Flag("--list", "list", Arity::Switch),
    Flag("--json", "json", Arity::Switch),
    Flag("--sweep", "sweep", Arity::Switch),
    Flag("--ensure-timer", "ensure", Arity::Switch),
    Flag("--dry-run", "dry", Arity::Switch),
    Flag("--quiet", "quiet", Arity::Switch),
    Flag("--priority", "priority", Arity::Value),
    Flag("--import", "import", Arity::Value),
    Flag("--force", "force", Arity::Switch),
    Flag("--reason", "reason", Arity::Value),
    Flag("--apply", "apply", Arity::Switch),
    Flag("--open-children-stay", "open_children_stay", Arity::Switch),
];

const CRITERIA_VERBS: [&str; 6] = ["propose", "measure", "supersede", "cycle", "sync", "reconcile"];
const CHECK_FIELDS: [&str; 5] = ["check", "bar", "repo", "inputs", "host"];
const IMPORT_SENDER: &str = "goal-steps";
pub(crate) enum Stop {
    No(String),
    Same(String),
    Held {
        rid: String,
        why: String,
        qa: String,
        state: String,
    },
}

impl From<String> for Stop {
    fn from(why: String) -> Stop {
        Stop::No(why)
    }
}

fn say_lines(mut say: Say, lines: impl IntoIterator<Item = String>) -> Say {
    for line in lines {
        say.out(&line);
    }
    say
}

fn need_seat<'a>(say: Say, cmd: &str, seat: Option<&'a str>) -> Result<&'a str, Say> {
    seat.ok_or_else(|| {
        say.fail(2, &format!("{cmd}: author UNKNOWN — no seat key was proved on this call. Nothing was written"))
    })
}

fn done(mut say: Say, what: &str, held_what: &str, got: Result<Row, Stop>, notes: &[String]) -> Say {
    match got {
        Ok(row) => {
            say.out(&format!("{} {} [{}]", s(&row, "id"), s(&row, "ev"), s(&row, "state")));
            for line in notes {
                say.out(&format!("  {line}"));
            }
        }
        Err(Stop::No(why)) => return say.fail(1, &format!("{what}: {why}")),
        Err(Stop::Same(line)) => {
            return say_lines(Say::default(), [line]);
        }
        Err(Stop::Held { rid, why, qa, state }) => {
            let label = if qa.is_empty() { "held" } else { qa.as_str() };
            let (command, who) = verbs::qa_remedy(&rid);
            say.code = 3;
            say.err(&format!("{held_what}: {rid} is {label}, not closed: {why}; the record reads back: {state}; {who}: `{command}`"));
        }
    }
    say
}

fn is_criteria(t: &Tasks, args: &[String], body: Option<&str>) -> bool {
    let sub = args.first().map(String::as_str).unwrap_or("");
    if sub == "observed" {
        return false;
    }
    if body.is_some()
        || args.iter().any(|a| a == "--criteria")
        || CRITERIA_VERBS.contains(&sub)
        || args.iter().any(|a| matches!(a.split('=').next().unwrap_or(a), "--words-ref" | "--from"))
    {
        return true;
    }
    if matches!(sub, "show" | "revise" | "report") {
        if let Some(rid) = args.get(1).filter(|r| verbs::full_task_id(r)) {
            return t
                .with_record(|r| {
                    r.refresh()?;
                    Ok(r.get(rid).is_some_and(|rec| {
                        truthy(rec.get("criteria_goal"))
                            || rec
                                .get("goal")
                                .and_then(Value::as_object)
                                .and_then(|g| g.get("v"))
                                .and_then(Value::as_i64)
                                == Some(1)
                    }))
                })
                .unwrap_or(false);
        }
    }
    false
}

pub(crate) fn goal(
    t: &Tasks,
    args: &[String],
    seat: Option<&str>,
    roster: &dyn Roster,
    body: Option<&str>,
) -> Say {
    let say = Say::default();
    // The client sends an empty body when it read stdin for nothing; only words decide the port here.
    let body = body.filter(|b| !b.is_empty());
    if is_criteria(t, args, body) {
        let (out, state_change) = crate::goalcriteria::run(t, args, seat, roster, body);
        return told(t, out, state_change, seat.unwrap_or_default());
    }
    let by = match need_seat(say, "fab goal", seat) {
        Ok(by) => by,
        Err(failed) => return failed,
    };
    let say = Say::default();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        let mut say = say.fail(2, GOAL_USAGE);
        say.code = if args.is_empty() { 2 } else { 0 };
        return say;
    }
    let (verb, rest) = (args[0].as_str(), &args[1..]);
    let flags: &[Flag] = if verb == "observed" { &OBSERVED_FLAGS } else { &GOAL_FLAGS };
    let (fields, words) = match argv::take(rest, flags) {
        Ok(taken) => taken,
        Err(e) => return say.fail(2, &format!("fab goal: {e}")),
    };
    if verb == "report" {
        return report(t, say, &fields);
    }
    if verb == "round" {
        let Some(rid) = words.first() else { return say.fail(2, GOAL_USAGE) };
        // The round leg reaches the state door through `goalround::round`, which the CLI calls and only the CLI calls
        // (crate::goalround::round has this one caller). The seat that carried the ask hears the flip here as anywhere
        // else: read the state before, and hand the pair to the one notifier below.
        let before = state_before(t, rid);
        let got = crate::goalround::round(t, rid, Some(by));
        let changed = state_transition(&got, before, "goal round");
        let out = done(say, "fab goal round", "fab goal", got, &[]);
        return told(t, out, changed, by);
    }
    if verb == "revise" && verbs::switch(&fields, "force") && fields.contains_key("owner") {
        let Some(rid) = words.first() else { return say.fail(2, GOAL_USAGE) };
        let mut say = Say::default();
        return match revise_forced(t, rid, &fields, by, roster, &mut say) {
            Ok(()) => told(t, say, None, by),
            Err(why) => told(t, say.fail(1, &why), None, by),
        };
    }
    let (out, state_change) = t.with_record(|r| {
        r.refresh()?;
        Ok(goal_verb(r, Say::default(), verb, fields, &words, by, roster))
    })
    .unwrap_or_else(|e| (say.fail(3, &format!("fab goal: {e}")), None));
    told(t, out, state_change, by)
}

/// One state a row moved through, with the reason it moved: what [`told`] hands the notifier.
pub(crate) type StateChange = (Row, String, String, String);

/// The state `rid` holds before a write, empty when the row is unread or absent.
fn state_before(t: &Tasks, rid: &str) -> String {
    t.with_record(|r| {
        r.refresh()?;
        Ok(r.get(rid).map(|rec| s(rec, "state").to_owned()).unwrap_or_default())
    })
    .unwrap_or_default()
}

/// THE ONE PLACE `fab goal` TELLS. Every leg of the verb that moves a row's `state` hands its transition here, so the
/// seat that carried the owner's ask hears the flip from whichever leg moved it. The legs used to answer on their own
/// and the criteria and round legs answered silently: two surfaces of one fact, one of them wired.
fn told(t: &Tasks, out: Say, state_change: Option<StateChange>, by: &str) -> Say {
    if let Some((row, from_state, to_state, reason)) = state_change {
        crate::owner::asks::notify_owner_ask_task_state(t.root(), t.chat.as_ref(), &row, &from_state, &to_state, by, &reason);
    }
    out
}

fn goal_verb(
    r: &mut Record,
    mut say: Say,
    verb: &str,
    mut fields: Map<String, Value>,
    words: &[String],
    by: &str,
    roster: &dyn Roster,
) -> (Say, Option<StateChange>) {
    match verb {
        "add" => {
            if let Some(project) = verbs::flag(&fields, "project").map(str::to_owned) {
                let project = match crate::update::moved_project(r.root(), &project) {
                    Ok(project) => project,
                    Err(why) => return (say.fail(2, &format!("fab goal add: {why}")), None),
                };
                fields.insert("about".into(), Value::from(project.as_str()));
                fields.insert("project".into(), Value::from(project));
            }
            fields.insert("title".into(), Value::from(words.join(" ")));
            return (done(say, "fab goal add", "fab goal", create(r, "goal", None, &fields, by, roster, false), &[]), None);
        }
        "list" => return (list(r, say, None, verbs::switch(&fields, "all"), verbs::switch(&fields, "json"), verbs::flag(&fields, "project")), None),
        "observed" => {
            let evidence = verbs::flag(&fields, "evidence").unwrap_or("");
            if words.len() != 1 || evidence.is_empty() {
                return (say.fail(2, OBSERVED_USAGE), None);
            }
            let prev = r.get(&words[0]).map(|rec| s(rec, "state").to_owned()).unwrap_or_default();
            let got = observe(r, &words[0], evidence, by, roster, verbs::switch(&fields, "close"));
            let changed = state_transition(&got, prev, evidence);
            return (done(say, "fab goal observed", "fab goal", got, &[]), changed);
        }
        _ => {}
    }
    let Some(rid) = words.first() else { return (say.fail(2, GOAL_USAGE), None) };
    match verb {
        "show" => {
            let rec = match r.full(rid) {
                Ok(Some(rec)) => rec,
                Ok(None) => return (say.fail(1, &format!("fab goal: no follow-through record {rid}")), None),
                Err(why) => return (say.fail(2, &format!("fab goal: native task record UNKNOWN: {why}")), None),
            };
            let out = if verbs::switch(&fields, "json") {
                say.out(&encode(&rec));
                say
            } else {
                say_lines(say, verbs::show_lines(r, &rec))
            };
            (out, None)
        }
        "history" => {
            let hist = match r.history(rid) {
                Ok(hist) => hist,
                Err(why) => return (say.fail(1, &format!("fab goal history: {why}")), None),
            };
            if hist.is_empty() {
                return (say.fail(1, &format!("fab goal: no follow-through record {rid}")), None);
            }
            for h in &hist {
                let tail = match h.get("round").filter(|v| truthy(Some(v))) {
                    Some(round) => format!(
                        "{} {}",
                        if truthy(round.get("pass")) { "PASS" } else { "FAIL" },
                        match round.get("metric") {
                            None | Some(Value::Null) => py(round.get("why")),
                            Some(m) => format!("{} vs {}", posture::pct_g(m.as_f64().unwrap_or(0.0)), py(round.get("bar"))),
                        }
                    ),
                    None => s(h, "note").to_owned(),
                };
                say.out(&format!(
                    "{}  {:<8} {:<9} {:<16} {tail}",
                    iso(crate::record::f(h, "at").unwrap_or(0.0)),
                    s(h, "ev"),
                    s(h, "state"),
                    text::cut(s(h, "by"), 16)
                ));
            }
            (say, None)
        }
        "revise" => {
            let force = match force_of(&fields, by) {
                Ok(force) => force,
                Err(why) => return (say.fail(2, &format!("fab goal revise: {why}")), None),
            };
            if let Some(project) = verbs::flag(&fields, "project").map(str::to_owned) {
                match crate::update::moved_project(r.root(), &project) {
                    Ok(project) => {
                        fields.insert("project".into(), Value::from(project));
                    }
                    Err(why) => return (say.fail(2, &format!("fab goal revise: {why}")), None),
                }
            }
            if fields.contains_key("add_label") || fields.contains_key("remove_label") {
                if let Err(why) = crate::update::validate_labels(&mut fields) {
                    return (say.fail(2, &format!("fab goal revise: {why}")), None);
                }
            }
            let mut notes = Vec::new();
            let got = revise(r, rid, &fields, by, roster, force, false, &mut notes);
            (done(say, "fab goal revise", "fab goal", got, &notes), None)
        }
        "slowed" => {
            let reason = words[1..].join(" ");
            let prev = r.get(rid).map(|rec| s(rec, "state").to_owned()).unwrap_or_default();
            let got = slowed(r, rid, &reason, by);
            let changed = state_transition(&got, prev, &reason);
            (done(say, "fab goal slowed", "fab goal", got, &[]), changed)
        }
        "done" | "abandon" => {
            let state = if verb == "done" { "done" } else { "abandoned" };
            let reason = words[1..].join(" ");
            let prev = r.get(rid).map(|rec| s(rec, "state").to_owned()).unwrap_or_default();
            let got = close(r, rid, state, &reason, by, false, false);
            let changed = state_transition(&got, prev, &reason);
            (done(say, &format!("fab goal {verb}"), "fab goal", got, &[]), changed)
        }
        _ => (say.fail(2, GOAL_USAGE), None),
    }
}

fn state_transition(got: &Result<Row, Stop>, prev: String, reason: &str) -> Option<StateChange> {
    let row = got.as_ref().ok()?;
    let next = s(row, "state");
    (!prev.is_empty() && prev != next).then(|| (row.clone(), prev, next.to_owned(), reason.to_owned()))
}

fn report(t: &Tasks, say: Say, fields: &Map<String, Value>) -> Say {
    let settings = match Settings::load(t.root()) {
        Ok(st) => st,
        Err(e) => return say.fail(3, &format!("fab goal: {e}")),
    };
    let now = now();
    let since = match verbs::flag(fields, "since") {
        None => Some(now - settings.report_since_s as f64),
        Some(raw) if is_duration(raw) => Some(now - parse_duration(raw).unwrap_or(0) as f64),
        Some(raw) => parse_stamp(raw),
    };
    let Some(since) = since else {
        return say.fail(2, "fab goal report: --since wants NNh or an ISO-8601 UTC time");
    };
    match posture::report_lines(t, &settings, since) {
        Ok(lines) => say_lines(say, lines),
        Err(e) => say.fail(3, &format!("fab goal: {e}")),
    }
}

fn is_duration(raw: &str) -> bool {
    raw.len() > 1
        && raw.ends_with(['s', 'm', 'h', 'd'])
        && raw[..raw.len() - 1].bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn step(t: &Tasks, args: &[String], seat: Option<&str>, roster: &dyn Roster) -> Say {
    let by = match need_seat(Say::default(), "fleet step", seat) {
        Ok(by) => by,
        Err(failed) => return failed,
    };
    let say = Say::default();
    let (fields, words) = match argv::take(args, &STEP_FLAGS) {
        Ok(taken) => taken,
        Err(e) => return say.fail(2, &format!("fleet step: {e}")),
    };
    let on = |k: &str| verbs::switch(&fields, k);
    let (dry, listed, as_json) = (on("dry"), on("list"), on("json"));
    if on("quiet") && !(on("sweep") || on("ensure")) {
        return say.fail(2, "fleet step: --quiet goes with --sweep or --ensure-timer only; a write is never quiet");
    }
    if on("sweep") || on("ensure") {
        return say_lines(say, ["fleet step: nothing to run — the resident's clock pages each due at its instant (no sweep, no timer unit)".to_owned()]);
    }
    if let Some(path) = verbs::flag(&fields, "import").map(str::to_owned) {
        if let Some(word) = words.first() {
            return say.fail(2, &format!("fleet step --import: takes the index path alone, not {}\n{STEP_USAGE}", repr(word)));
        }
        return t
            .with_record(|r| {
                r.refresh()?;
                Ok(import_answer(say, import_steps(r, Path::new(&path), by, dry), dry))
            })
            .unwrap_or_else(|e| Say::default().fail(3, &format!("fleet step: {e}")));
    }
    let task_word = if words.len() == 1 && !listed && !verbs::goal_id(&words[0]) {
        match t.with_record(|r| {
            r.refresh()?;
            Ok(verbs::resolve_task_id(&words[0], r, &verbs::Asker { root: t.root(), state: t.root(), seat: None, cwd: None }))
        }) {
            Ok(Ok(rid)) => Some(rid),
            Ok(Err(why)) => return say.fail(2, &format!("fleet step: {why}")),
            Err(why) => return Say::default().fail(3, &format!("fleet step: {why}")),
        }
    } else {
        None
    };
    let one_task = task_word.is_some();
    if on("force") && one_task && fields.contains_key("owner") && !(listed || dry || on("clear") || fields.contains_key("done") || fields.contains_key("abandon")) {
        return step_forced(t, task_word.as_deref().unwrap(), &fields, by, roster).unwrap_or_else(|e| Say::default().fail(3, &format!("fleet step: {e}")));
    }
    if one_task && (fields.contains_key("done") || fields.contains_key("abandon") || fields.contains_key("clear")) {
        let rid = task_word.as_deref().unwrap();
        let native_row = t
            .with_record(|r| { r.refresh()?; Ok(r.full(rid).ok().flatten()) })
            .unwrap_or(None);
        if let Ok(st) = Settings::load(t.root()) {
            if let Ok(rows) = t.union_rows(&st) {
                if crate::legacy::pick(native_row.as_ref(), rows.get(rid)) == crate::legacy::Home::Legacy {
                    if fields.contains_key("abandon") && !fields.contains_key("done") {
                        let why = verbs::flag(&fields, "abandon").unwrap_or("");
                        return abandon_routed(t, &st, &rows, rid, why, by, dry, as_json, say);
                    }
                    return say.fail(1, &format!("fleet step: {rid} lives in a routed ledger; end it with: fab task close {rid} \"<why>\""));
                }
            }
        }
    }
    let (out, state_change) = t.with_record(|r| {
        r.refresh()?;
        if listed {
            return Ok((list(r, say, Some("task"), false, as_json, None), None));
        }
        if !one_task {
            return Ok((say.fail(2, STEP_USAGE), None));
        }
        Ok(step_row(r, say, task_word.as_deref().unwrap(), fields, by, roster, dry))
    })
    .unwrap_or_else(|e| (Say::default().fail(3, &format!("fleet step: {e}")), None));
    if !dry {
        if let Some((row, from_state, to_state, reason)) = state_change {
            crate::owner::asks::notify_owner_ask_task_state(t.root(), t.chat.as_ref(), &row, &from_state, &to_state, by, &reason);
        }
    }
    out
}

fn step_forced(t: &Tasks, rid: &str, fields: &Map<String, Value>, by: &str, roster: &dyn Roster) -> Result<Say, String> {
    let say = Say::default();
    let refused = |code: i32, why: &str| Ok(Say::default().fail(code, &format!("fleet step: {why}")));
    let force = match force_of(fields, by).and_then(|_| crate::override_door::ask(by, verbs::flag(fields, "reason"), "cli")) {
        Ok(force) => force,
        Err(why) => return refused(2, &why),
    };
    let st = Settings::load(t.root())?;
    // The right comes before anything is touched, as in `verbs::claim_forced`: settling an earlier intent writes to the row's
    // custody, and only one who may force it may cause that. The row is read again below, after that settling.
    let held = t.with_record(|r| {
        r.refresh()?;
        Ok(r.get(rid).filter(|rec| !closed(rec)).cloned())
    })?;
    let Some(held) = held else { return refused(2, &format!("--force moves a held row; {rid} holds no open record")) };
    if let Err(why) = verbs::may_force(t, &st, &held, &force) {
        return refused(1, &why);
    }
    match t.with_custody(|c| c.actuator().prepared_force(rid))? {
        Ok(None) => {}
        Ok(Some(earlier)) => {
            if let Err(why) = verbs::recover_prepared(t, rid, &earlier)? {
                return refused(1, &why);
            }
        }
        Err(why) => return refused(1, &format!("UNKNOWN: {why}")),
    }
    let mut notes = Vec::new();
    let read = t.with_record(|r| {
        r.refresh()?;
        let Some(rec) = r.get(rid).filter(|rec| !closed(rec)).cloned() else {
            return Ok(Err((2, format!("--force moves a held row; {rid} holds no open record"))));
        };
        Ok(match revised(r, &rec, fields, by, roster, now(), true, &mut notes) {
            Ok(new) => Ok((rec, new, r.path().to_path_buf())),
            Err(Stop::No(why) | Stop::Same(why)) => Err((1, why)),
            Err(Stop::Held { why, .. }) => Err((1, why)),
        })
    })?;
    let (rec, mut new, source) = match read {
        Ok(read) => read,
        Err((code, why)) => return refused(code, &why),
    };
    let (old, to) = (s(&rec, "owner").trim().to_owned(), s(&new, "owner").to_owned());
    if old.is_empty() || old.eq_ignore_ascii_case(&to) {
        return refused(1, &format!("{rid} has no other holder to force it from; move it without --force"));
    }
    let lead = match verbs::may_force(t, &st, &rec, &force) {
        Ok(lead) => lead,
        Err(why) => return refused(1, &why),
    };
    let lease = match t.with_custody(|c| c.actuator().lease_of(rid))? {
        Ok(lease) => lease,
        Err(why) => return refused(1, &format!("UNKNOWN: {why}")),
    };
    // The old holder's claim mark goes with the row; a mark the new owner already holds stays.
    if let Some(refs) = new.get_mut("refs").and_then(Value::as_array_mut) {
        refs.retain(|r| r.as_str().and_then(|r| r.strip_prefix(verbs::CLAIM_REF)).is_none_or(|holder| holder.eq_ignore_ascii_case(&to)));
    }
    verbs::stamp(&mut new, "revise", by, Value::from(format!("forced by {}: {}", force.by, force.reason)), now());
    crate::automeld::prepare(&mut new, "revise", by, &st);
    let state = s(&new, "state").to_owned();
    let ask = verbs::Forced { id: rid, by, to: &to, old: &old, kind: "owner", force: &force, lead: lead.as_deref(), lease: lease.as_deref(), approve: verbs::switch(fields, "apply") };
    Ok(match verbs::force_move(t, &ask, &rec, &source, new)? {
        Ok(verbs::Moved::Proposed(apply)) => say_lines(say, [format!("forced move of {rid}: proposed, nothing was written; apply it with: {apply}")]),
        Ok(verbs::Moved::Done { undo }) => {
            let _ = crate::automeld::after_native(t, &st, rid, "revise", by);
            say_lines(say, [format!("{rid} revise [{state}]"), format!("  {rid} is {to}'s, forced from {old}; {old} is fenced off it and told. Undo: {undo}")])
        }
        Err(why) => return refused(1, &why),
    })
}

fn step_row(
    r: &mut Record,
    say: Say,
    rid: &str,
    mut fields: Map<String, Value>,
    by: &str,
    roster: &dyn Roster,
    dry: bool,
) -> (Say, Option<StateChange>) {
    let stay = verbs::switch(&fields, "open_children_stay");
    let as_json = verbs::switch(&fields, "json");
    let path = r.path().display().to_string();
    let answer = |say: Say, got: Result<Row, Stop>, notes: &[String]| {
        if dry { preview(say, &path, got, as_json) } else { done(say, "fleet step", "fleet step", got, notes) }
    };
    if let Some(evidence) = verbs::flag(&fields, "done") {
        let prev = r.get(rid).map(|rec| s(rec, "state").to_owned()).unwrap_or_default();
        let got = close(r, rid, "done", evidence, by, dry, stay);
        let changed = (!dry).then(|| state_transition(&got, prev, evidence)).flatten();
        return (answer(say, got, &[]), changed);
    }
    if fields.contains_key("abandon") || verbs::switch(&fields, "clear") {
        let why = verbs::flag(&fields, "abandon")
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("cleared by {by}"));
        let prev = r.get(rid).map(|rec| s(rec, "state").to_owned()).unwrap_or_default();
        let got = close(r, rid, "abandoned", &why, by, dry, stay);
        let changed = (!dry).then(|| state_transition(&got, prev, &why)).flatten();
        return (answer(say, got, &[]), changed);
    }
    if ["next", "due", "recheck", "owner", "priority"].iter().all(|k| !fields.contains_key(*k)) {
        let rec = match r.full(rid) {
            Ok(Some(rec)) => rec,
            Ok(None) => return (say.fail(1, &format!("fleet step: {rid} has no step — `fleet step {rid} --act TEXT --due WHEN`")), None),
            Err(why) => return (say.fail(2, &format!("fleet step: native task record UNKNOWN: {why}")), None),
        };
        return (say_lines(say, verbs::show_lines(r, &rec)), None);
    }
    let force = match force_of(&fields, by) {
        Ok(force) => force,
        Err(why) => return (say.fail(2, &format!("fleet step: {why}")), None),
    };
    let current = r.get(rid).cloned();
    if current.as_ref().is_some_and(|c| !closed(c)) {
        let mut notes = Vec::new();
        let got = revise(r, rid, &fields, by, roster, force, dry, &mut notes);
        return (answer(say, got, &notes), None);
    }
    if force {
        return (say.fail(2, &format!("fleet step: --force moves a held row; {rid} holds no open record")), None);
    }
    if !fields.contains_key("title") {
        let title = current.as_ref().map(|c| s(c, "title")).filter(|t| !t.is_empty()).unwrap_or(rid).to_owned();
        fields.insert("title".into(), Value::from(title));
    }
    (answer(say, create(r, "task", Some(rid), &fields, by, roster, dry), &[]), None)
}

fn preview(mut say: Say, path: &str, got: Result<Row, Stop>, as_json: bool) -> Say {
    let row = match got {
        Ok(row) => row,
        Err(Stop::No(why)) => return say.fail(1, &format!("fleet step: {why}")),
        Err(Stop::Same(line)) => return say_lines(Say::default(), [line]),
        Err(Stop::Held { .. }) => unreachable!("a dry close previews its latch"),
    };
    if as_json {
        say.out(&encode(&row));
        return say;
    }
    say.out(&format!("{} {} [{}] — dry run, nothing was written", s(&row, "id"), s(&row, "ev"), s(&row, "state")));
    say.out(&format!("  would append to {path}:"));
    say.out(&encode(&row));
    say
}

fn force_of(fields: &Map<String, Value>, by: &str) -> Result<bool, String> {
    if !verbs::switch(fields, "force") {
        return if fields.contains_key("reason") { Err("--reason goes with --force".into()) } else { Ok(false) };
    }
    let reason = verbs::flag(fields, "reason").unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if by.is_empty() {
        return Err("a forced move needs a proved caller".into());
    }
    if reason.is_empty() {
        return Err("--force needs --reason TEXT: the old holder and the lead are told why".into());
    }
    Ok(true)
}

fn valid_old_step(rid: &str, entry: &Value) -> bool {
    let text = |k: &str| entry.get(k).and_then(Value::as_str).is_some_and(|t| !t.is_empty());
    let num = |k: &str| entry.get(k).filter(|v| v.is_number()).and_then(Value::as_f64);
    verbs::full_task_id(rid) && !verbs::goal_id(rid) && entry.is_object() && text("act") && text("owner")
        && matches!((num("since"), num("due")), (Some(since), Some(due)) if due > since)
}

/// What one import read: the rows imported, already present and skipped, and the rows a dry run would append.
#[derive(Default)]
struct Imported {
    imported: Vec<String>,
    present: Vec<String>,
    skipped: Vec<String>,
    would: Vec<Row>,
}

fn import_steps(r: &mut Record, path: &Path, by: &str, dry: bool) -> Result<Imported, String> {
    let raw = match fleetd_infra::fs::read_no_follow(path, 64 << 20, false) {
        Ok((bytes, false)) => bytes,
        Ok((_, true)) => return Err("the old step index is UNKNOWN (past its read bound) — nothing was imported".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Imported::default()),
        Err(e) => return Err(format!("the old step index is UNKNOWN ({e}) — nothing was imported")),
    };
    let doc: Value = fleetd_infra::json::decode(&raw).map_err(|e| format!("the old step index is UNKNOWN ({e}) — nothing was imported"))?;
    let Some(steps) = doc.get("steps").and_then(Value::as_object).filter(|_| doc.get("schema") == Some(&Value::from(1))) else {
        return Err("the old step index is UNKNOWN (another or malformed schema) — nothing was imported".into());
    };
    let foreign: Vec<&str> = steps.keys().map(String::as_str)
        .filter(|rid| verbs::full_task_id(rid) && rid.split('/').next() != Some("task")).collect();
    if !foreign.is_empty() {
        return Err(format!(
            "the old step index names {}, id{} under another project's prefix; this record holds task/N. Nothing was imported: that row lives in its own project's ledger, and a second row under its id would be read as theirs",
            foreign.iter().take(5).copied().collect::<Vec<_>>().join(", "), if foreign.len() == 1 { "" } else { "s" }));
    }
    struct Everyone;
    impl Roster for Everyone {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
    }
    let mut report = Imported::default();
    let mut rids: Vec<&String> = steps.keys().collect();
    rids.sort();
    for rid in rids {
        let entry = &steps[rid];
        if !valid_old_step(rid, entry) {
            report.skipped.push(rid.clone());
            continue;
        }
        if r.get(rid).is_some() {
            report.present.push(rid.clone());
            continue;
        }
        let now = now();
        let act = field(entry.get("act").and_then(Value::as_str).unwrap_or(""));
        let due = entry.get("due").and_then(Value::as_f64).unwrap_or(0.0);
        let mut shaped = Map::new();
        shaped.insert("title".into(), Value::from(act.clone()));
        shaped.insert("next".into(), Value::from(act.clone()));
        shaped.insert("due".into(), Value::from(iso(due.max(now + 1.0))));
        if let Some(p) = entry.get("priority").filter(|p| !p.is_null()) {
            shaped.insert("priority".into(), p.clone());
        }
        let mut rec = verbs::admit(r, "task", &shaped, IMPORT_SENDER, now, &Everyone).map_err(|e| format!("{rid} could not be imported: {e}"))?;
        rec.insert("id".into(), Value::from(rid.as_str()));
        rec.insert("owner".into(), Value::from(field(entry.get("owner").and_then(Value::as_str).unwrap_or(""))));
        rec.insert("due".into(), entry["due"].clone());
        // The old step's own `since` is when it was filed, so the history reads as the step's.
        rec.insert("created".into(), entry["since"].clone());
        let row = append(r, rec, "import", by, Value::from("from the old step index"), None, dry).map_err(|e| match e {
            Stop::No(why) => why,
            Stop::Same(line) => line,
            Stop::Held { why, .. } => why,
        })?;
        if dry { report.would.push(row) } else { report.imported.push(rid.clone()) }
    }
    Ok(report)
}

fn import_answer(mut say: Say, got: Result<Imported, String>, dry: bool) -> Say {
    let report = match got {
        Ok(report) => report,
        Err(why) => return say.fail(3, &format!("fleet step --import: {why}")),
    };
    if dry {
        say.out(&format!("fleet step --import: dry run, nothing was written — {} would be imported, {} already present, {} skipped",
            report.would.len(), report.present.len(), report.skipped.len()));
        for row in &report.would {
            say.out(&format!("  would import {}", s(row, "id")));
            say.out(&format!("  {}", encode(row)));
        }
        return say;
    }
    say.out(&format!("fleet step --import: {} imported, {} already present, {} skipped", report.imported.len(), report.present.len(), report.skipped.len()));
    for rid in &report.imported {
        say.out(&format!("  imported {rid}"));
    }
    for rid in &report.skipped {
        say.out(&format!("  skipped  {rid} (malformed entry, or an id this record cannot hold)"));
    }
    say
}

fn list(r: &Record, mut say: Say, kind: Option<&str>, include_closed: bool, as_json: bool, project: Option<&str>) -> Say {
    let today = crate::custodyserve::Today::of(r.root());
    let rows: Vec<&Row> = r
        .items(include_closed)
        .into_iter()
        .filter(|rec| kind.is_none_or(|k| s(rec, "kind") == k))
        .filter(|rec| project.is_none_or(|p| verbs::tagged_project(rec).map(|w| today.name(w)) == Some(today.name(p))))
        .collect();
    if as_json {
        if include_closed {
            let mut full_rows = Vec::with_capacity(rows.len());
            for rec in rows {
                let id = s(rec, "id");
                if r.is_cold(id) {
                    match r.full(id) {
                        Ok(Some(full)) => full_rows.push(full),
                        Ok(None) => full_rows.push(rec.clone()),
                        Err(why) => return say.fail(2, &format!("native task record UNKNOWN: {why}")),
                    }
                } else {
                    full_rows.push(rec.clone());
                }
            }
            say.out(&encode(&full_rows));
        } else {
            say.out(&encode(&rows));
        }
        return say;
    }
    if rows.is_empty() {
        say.out(&format!("no {}{} records. {}", if include_closed { "" } else { "open " }, kind.unwrap_or("follow-through"), verbs::FIRST_RECORD));
        return say;
    }
    let now = crate::clock::now();
    for rec in rows {
        let full_row;
        let rec = if include_closed && r.is_cold(s(rec, "id")) {
            match r.full(s(rec, "id")) {
                Ok(full) => {
                    full_row = full;
                    full_row.as_ref().unwrap_or(rec)
                }
                Err(why) => return say.fail(2, &format!("native task record UNKNOWN: {why}")),
            }
        } else {
            rec
        };
        let d = verbs::deadline(rec).map_or("-".into(), |(at, what)| {
            let stamp = iso(at);
            format!("{what} {}", stamp.get(5..16).unwrap_or(&stamp))
        });
        let pin = rec.get("check").and_then(|c| c.get("host")).and_then(Value::as_str).filter(|h| !h.is_empty());
        say.out(&format!(
            "{:<12} {:<9} {:<16} {:<12} {:<36} {}{}",
            s(rec, "id"),
            verbs::shown_state(r, rec, now),
            text::cut(s(rec, "owner"), 16),
            d,
            verbs::next_cell(rec),
            verbs::list_title(rec),
            pin.map(|h| format!("  @{h}")).unwrap_or_default()
        ));
    }
    say
}

fn encode<T: serde::Serialize>(v: &T) -> String {
    String::from_utf8_lossy(&fleetd_infra::json::encode(v).unwrap_or_default()).into_owned()
}

pub(crate) fn append(
    r: &mut Record,
    mut row: Row,
    ev: &str,
    by: &str,
    note: Value,
    expect: Option<Row>,
    dry: bool,
) -> Result<Row, Stop> {
    verbs::stamp(&mut row, ev, by, note, now());
    if dry {
        return Ok(row);
    }
    r.locked(|r| match &expect {
        Some(rec) => r.publish(row, Expect::Row(rec)),
        None => r.publish(row, Expect::Absent),
    })
    .map_err(Stop::No)
}

fn create(
    r: &mut Record,
    kind: &str,
    rid: Option<&str>,
    fields: &Map<String, Value>,
    by: &str,
    roster: &dyn Roster,
    dry: bool,
) -> Result<Row, Stop> {
    let now = now();
    let mut rec = verbs::admit(r, kind, fields, by, now, roster)?;
    verify_host_known(r.root(), rec.get("check"))?;
    let Some(rid) = rid else {
        let prefix = if kind == "goal" { "goal/" } else { "task/" };
        let mint = |r: &Record| {
            let top = r
                .ids()
                .filter_map(|id| id.strip_prefix(prefix))
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .filter_map(|n| n.parse::<u64>().ok())
                .max()
                .unwrap_or(0);
            format!("{prefix}{}", top + 1)
        };
        if dry {
            rec.insert("id".into(), Value::from(mint(r)));
            return append(r, rec, "add", by, Value::Null, None, true);
        }
        return r
            .locked(|r| {
                rec.insert("id".into(), Value::from(mint(r)));
                verbs::stamp(&mut rec, "add", by, Value::Null, now);
                r.publish(rec, Expect::Absent)
            })
            .map_err(Stop::No);
    };
    let current = r.full(rid).map_err(Stop::No)?;
    if let Some(cur) = &current {
        if truthy(cur.get("criteria_goal")) {
            return Err(Stop::No(
                "criteria goals cannot be replaced through fleet step; use fab goal".into(),
            ));
        }
        if !closed(cur) {
            return Err(Stop::No(format!(
                "{rid} already has an open follow-through record; revise it instead"
            )));
        }
        if let Some(why) = crate::handoff::grant_refusal(r.root(), &r.settings, cur, by, by) {
            return Err(Stop::No(why));
        }
        for k in ["about", "project"] {
            if !rec.contains_key(k) && !s(cur, k).is_empty() {
                rec.insert(k.into(), Value::from(field(s(cur, k))));
            }
        }
        let rev = cur.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1;
        rec.insert("rev".into(), Value::from(rev));
    }
    rec.insert("id".into(), Value::from(rid));
    append(r, rec, "add", by, Value::Null, current, dry)
}

#[allow(clippy::too_many_arguments)]
fn revise(
    r: &mut Record,
    rid: &str,
    fields: &Map<String, Value>,
    by: &str,
    roster: &dyn Roster,
    force: bool,
    dry: bool,
    notes: &mut Vec<String>,
) -> Result<Row, Stop> {
    let Some(rec) = r.full(rid).map_err(Stop::No)? else {
        return Err(Stop::No(format!("no follow-through record {rid}")));
    };
    if closed(&rec) {
        return Err(Stop::No(format!(
            "{rid} is {} — add it again to reopen",
            s(&rec, "state")
        )));
    }
    if force && !fields.contains_key("owner") {
        return Err(Stop::No("--force moves an owner: name --owner SEAT".into()));
    }
    if dry && force {
        return Err(Stop::No("--dry-run cannot preview a forced move: it writes an override receipt of its own".into()));
    }
    let mut new = revised(r, &rec, fields, by, roster, now(), force, notes)?;
    let new_row = fleetd_infra::owner_wait::card_answers_on(&new, fields);
    let whole = serde_json::Value::from(new_row.clone());
    if fleetd_infra::owner_wait::asked_for_answers(&rec, &new_row, fields) {
        let judged = fleetd_infra::owner_wait::judge_card(&whole);
        if !judged.enters() {
            return Err(Stop::No(fleetd_infra::owner_wait::card_refusal("fab goal revise", &whole, &judged)));
        }
        if let Some(note) = fleetd_infra::owner_wait::card_note("fab goal revise", &judged) {
            notes.push(note);
        }
    }
    new = new_row;
    if force {
        return Err(Stop::No(format!("{rid} was already moved through the override door; nothing else was written")));
    }
    let note = revise_note(&rec, &new, fields);
    append(r, new, "revise", by, note, Some(rec), dry)
}

/// `fab goal revise ID --owner SEAT --force --reason TEXT`: the forced leg [`step_forced`] runs for `fleet step`, so the old holder is fenced off the row and told, and the caller hears what moved rather than a stub saying that nothing could be forced.
fn revise_forced(
    t: &Tasks,
    rid: &str,
    fields: &Map<String, Value>,
    by: &str,
    roster: &dyn Roster,
    say: &mut Say,
) -> Result<(), String> {
    let force = crate::override_door::ask(by, verbs::flag(fields, "reason"), "cli")?;
    let st = Settings::load(t.root())?;
    let held = t
        .with_record(|r| {
            r.refresh()?;
            Ok(r.get(rid).filter(|rec| !closed(rec)).cloned())
        })?;
    let Some(held) = held else {
        return Err(format!("--force moves a held row; {rid} holds no open record"));
    };
    let lead = verbs::may_force(t, &st, &held, &force)?;
    let lease = t
        .with_custody(|c| c.actuator().lease_of(rid))
        .map_err(|why| format!("UNKNOWN: {why}"))?
        .map_err(|why| format!("UNKNOWN: {why}"))?;
    let read = t
        .with_record(|r| {
            r.refresh()?;
            let Some(rec) = r.get(rid).filter(|rec| !closed(rec)).cloned() else {
                return Err(format!("--force moves a held row; {rid} holds no open record"));
            };
            match revised(r, &rec, fields, by, roster, now(), true, &mut Vec::new()) {
                Ok(new) => Ok((rec, new, r.path().to_path_buf())),
                Err(Stop::No(why) | Stop::Same(why)) => Err(why),
                Err(Stop::Held { why, .. }) => Err(why),
            }
        })?;
    let (rec, mut new, source) = read;
    let (old, to) = (s(&rec, "owner").trim().to_owned(), s(&new, "owner").to_owned());
    if old.is_empty() || old.eq_ignore_ascii_case(&to) {
        return Err(format!("{rid} has no other holder to force it from; move it without --force"));
    }
    // The old holder's claim mark goes with the row; a mark the new owner already holds stays.
    if let Some(refs) = new.get_mut("refs").and_then(Value::as_array_mut) {
        refs.retain(|r| r.as_str().and_then(|r| r.strip_prefix(verbs::CLAIM_REF)).is_none_or(|holder| holder.eq_ignore_ascii_case(&to)));
    }
    verbs::stamp(&mut new, "revise", by, Value::from(format!("forced by {}: {}", force.by, force.reason)), now());
    crate::automeld::prepare(&mut new, "revise", by, &st);
    let state = s(&new, "state").to_owned();
    let ask = verbs::Forced {
        id: rid, by, to: &to, old: &old, kind: "owner", force: &force, lead: lead.as_deref(), lease: lease.as_deref(), approve: verbs::switch(fields, "apply"),
    };
    match verbs::force_move(t, &ask, &rec, &source, new)? {
        Ok(verbs::Moved::Proposed(apply)) => {
            say.out(&format!("forced move of {rid}: proposed, nothing was written; apply it with: {apply}"));
        }
        Ok(verbs::Moved::Done { undo }) => {
            let _ = crate::automeld::after_native(t, &st, rid, "revise", by);
            say.out(&format!("{rid} revise [{state}]"));
            say.out(&format!("  {rid} is {to}'s, forced from {old}; {old} is fenced off it and told. Undo: {undo}"));
        }
        Err(why) => return Err(why),
    }
    Ok(())
}

fn revise_note(rec: &Row, new: &Row, fields: &Map<String, Value>) -> Value {
    let why = crate::text::collapse(verbs::flag(fields, "because").unwrap_or(""));
    let mut parts: Vec<String> = Vec::new();
    if new.get("project_move") != rec.get("project_move") {
        if let Some(pm) = new.get("project_move").and_then(Value::as_object) {
            let from = pm.get("from").and_then(Value::as_str).unwrap_or("unscoped");
            let to = pm.get("to").and_then(Value::as_str).unwrap_or("");
            parts.push(format!("project {from} -> {to}"));
        }
    }
    if new.get("label_update") != rec.get("label_update") {
        if let Some(lu) = new.get("label_update").and_then(Value::as_object) {
            let added = lu.get("added").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
            let removed = lu.get("removed").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
            let summary: Vec<String> = added.map(|l| format!("+{l}")).chain(removed.map(|l| format!("-{l}"))).collect();
            if !summary.is_empty() {
                parts.push(format!("labels {}", summary.join(" ")));
            }
        }
    }
    match (parts.is_empty(), why.is_empty()) {
        (false, false) => Value::from(format!("{}: {why}", parts.join("; "))),
        (false, true) => Value::from(parts.join("; ")),
        (true, false) => Value::from(why),
        (true, true) => Value::Null,
    }
}

fn holder(r: &Record, roster: &dyn Roster, owner: &str) -> String {
    if owner.is_empty() || roster.known(owner) == Some(true) {
        return owner.to_owned();
    }
    fleetd_seats::record::lineage_name(r.root(), owner)
        .filter(|name| roster.known(name) == Some(true))
        .unwrap_or_else(|| owner.to_owned())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn revised(
    r: &Record,
    rec: &Row,
    fields: &Map<String, Value>,
    by: &str,
    roster: &dyn Roster,
    now: f64,
    forced: bool,
    notes: &mut Vec<String>,
) -> Result<Row, Stop> {
    let rid = s(rec, "id");
    verbs::guard_text_over_bound(fields)?;
    let mut new = rec.clone();
    let text_of = |k: &str| verbs::flag(fields, k).map(field);
    if let Some(title) = text_of("title") {
        new.insert("title".into(), Value::from(title));
    }
    if let Some(next) = text_of("next") {
        // A `next` that already holds these words changes nothing, so the instant beside them stays the instant they were
        // first written; a fresh stamp here would make the ask differ from the row and a repeat revise write instead of
        // answering unchanged (goals.rs's "already as asked").
        let kept = new.get("next").and_then(Value::as_str) == Some(next.as_str());
        new.insert("next".into(), Value::from(next));
        if !kept {
            new.insert("next_at".into(), Value::from(now));
        }
    }
    if let Some(to) = text_of("owner") {
        owner_error(roster, &to)?;
        if let Some(why) = take_refusal(r, rec, &to, by, notes).filter(|_| !forced) {
            return Err(Stop::No(format!(
                "{why} (--force --reason TEXT moves it anyway)"
            )));
        }
        // A forced move asked its own right first (`verbs::may_force`).
        if let Some(why) = (!forced && to != s(rec, "owner")).then(|| crate::handoff::grant_refusal(r.root(), &r.settings, rec, by, &to)).flatten() {
            return Err(Stop::No(why));
        }
        new.insert("owner".into(), Value::from(to));
    }
    let criteria: Vec<Value> = fields
        .get("criteria")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|c| Value::from(field(c)))
        .collect();
    if !criteria.is_empty() {
        new.insert("criteria".into(), Value::Array(criteria));
    }
    if let Some(p) = verbs::flag(fields, "priority") {
        if !PRIORITIES.contains(&p) {
            return Err(Stop::No(format!(
                "--priority is one of {}",
                PRIORITIES.join(", ")
            )));
        }
        new.insert("priority".into(), Value::from(p));
    }
    let why = crate::text::collapse(verbs::flag(fields, "because").unwrap_or(""));
    if let Some(target) = verbs::flag(fields, "project") {
        if let Some((moved, _old)) = crate::update::move_fields(&new, target, by, now, &why) {
            new = moved;
        }
    }
    if fields.contains_key("add_label") || fields.contains_key("remove_label") {
        let (add, remove) = crate::update::label_lists(fields);
        if let Some((labeled, _note)) = crate::update::label_fields(&new, &add, &remove, by, now, &why) {
            new = labeled;
        }
    }
    if verbs::switch(fields, "no_due") {
        new.insert("due".into(), Value::Null);
    }
    if verbs::switch(fields, "no_recheck") {
        new.insert("recheck_s".into(), Value::Null);
    }
    if s(rec, "state") == "orphaned" && !fields.contains_key("owner") {
        let current = holder(r, roster, s(rec, "owner"));
        if current == s(rec, "owner") || roster.known(&current) != Some(true) {
            return Err(Stop::No(format!(
                "{rid} is orphaned: its owner seat {} is gone — take it over with --owner SEAT",
                s(rec, "owner")
            )));
        }
        // Renamed, never gone: the row carries its seat's current name and leaves orphaned.
        new.insert("owner".into(), Value::from(current));
    }
    if fields.contains_key("due") || fields.contains_key("recheck") {
        let mut clock: Map<String, Value> = ["due", "recheck"]
            .into_iter()
            .filter_map(|k| fields.get(k).map(|v| (k.into(), v.clone())))
            .collect();
        if !clock.contains_key("priority") {
            if let Some(p) = new.get("priority").and_then(Value::as_str) {
                clock.insert("priority".into(), Value::from(p.to_owned()));
            }
        }
        for k in ["waits_for", "because"] {
            if let Some(v) = fields.get(k) { clock.insert(k.into(), v.clone()); }
        }
        if let Some(waits) = verbs::flag(fields, "waits_for") {
            let waits = waits.trim();
            if waits == "none" { new.remove("waits_for"); }
            else if !waits.is_empty() { new.insert("waits_for".into(), Value::from(waits.to_owned())); }
        }
        let verbs::Clocks { due, recheck, near } = verbs::clock_of(r, &clock, now)?;
        if let Some(said) = near {
            notes.push(format!("due_far {said}"));
        }
        if fields.contains_key("due") {
            new.insert("due".into(), due);
        }
        if fields.contains_key("recheck") {
            new.insert("recheck_s".into(), recheck);
        }
    }
    if CHECK_FIELDS.iter().any(|k| fields.contains_key(*k)) || verbs::switch(fields, "no_host") {
        let check = check_of(&r.settings, fields, rec.get("check").and_then(Value::as_object))?;
        verify_host_known(r.root(), check.as_ref())?;
        new.insert("check".into(), check.unwrap_or(Value::Null));
    }
    let has = |k: &str| truthy(new.get(k));
    if new.get("due").is_none_or(Value::is_null) && !has("recheck_s") {
        return Err(Stop::No(format!(
            "refused: that would leave {rid} with no due time and no recheck time"
        )));
    }
    if has("check") && !has("recheck_s") {
        return Err(Stop::No("a check reruns on --recheck DUR; give one".into()));
    }
    if s(&new, "kind") == "task" && s(&new, "next").is_empty() {
        return Err(Stop::No("refused: a task needs its next act".into()));
    }
    let state = if s(rec, "state") != "met" || new.get("check") != rec.get("check") {
        "active"
    } else {
        "met"
    };
    let rev = rec.get("rev").and_then(Value::as_u64).unwrap_or(1);
    let quiet = !["paged", "told", "led"].iter().any(|k| truthy(rec.get(*k))) && !has("recheck_s");
    if state == s(rec, "state") && quiet && same_row(&new, rec) {
        return Err(Stop::Same(said(
            rid,
            &format!("as asked ({state}, rev {rev})"),
        )));
    }
    for (k, v) in [
        ("state", Value::from(state)),
        ("touched", Value::from(now)),
        ("told", Value::Null),
        ("led", Value::Null),
        ("paged", Value::Null),
        ("rev", Value::from(rev + 1)),
    ] {
        new.insert(k.into(), v);
    }
    Ok(new)
}

fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) if x.is_f64() || y.is_f64() => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y)),
        (Value::Object(x), Value::Object(y)) => same_row(x, y),
        _ => a == b,
    }
}

fn same_row(a: &Row, b: &Row) -> bool {
    a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
}

fn owner_error(roster: &dyn Roster, owner: &str) -> Result<(), Stop> {
    if owner.to_lowercase() == "unowned" {
        return Ok(());
    }
    match roster.known(owner) {
        None => Err(Stop::No(format!(
            "the seat roster is UNKNOWN, so owner {} can't be checked — nothing was recorded",
            repr(owner)
        ))),
        Some(false) => Err(Stop::No(format!(
            "owner {} is not a seat on the roster — name the seat that holds this",
            repr(owner)
        ))),
        Some(true) => Ok(()),
    }
}

fn take_refusal(r: &Record, rec: &Row, to: &str, by: &str, notes: &mut Vec<String>) -> Option<String> {
    let rid = s(rec, "id");
    let holder = s(rec, "owner").trim();
    if holder.is_empty()
        || holder.to_lowercase() == to.to_lowercase()
        || s(rec, "state") == "orphaned"
    {
        return None;
    }
    let dispatching = matches!(
        rec.get("plan_outbox")
            .and_then(|p| p.get("state"))
            .and_then(Value::as_str),
        Some("pending" | "accepted")
    ) || rec
        .get("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|r| r.as_str().is_some_and(|r| r.starts_with("dispatch:")));
    if dispatching {
        return Some(format!(
            "{rid} is held by {holder}; a second taker is refused. {} wanted it, and only one seat may take a row. Take a row nobody holds, ask {holder} for `fab task handoff {rid} {}`, or take it over once its owner is gone.",
            if by.is_empty() { "this seat" } else { by },
            field(to)
        ));
    }
    if s(rec, "kind") != "task" {
        return Some(format!("{rid} custody UNKNOWN for {holder}: non-task execution custody is not proved by a task's child-lane census; a second taker is refused"));
    }
    // This match does NOT scope a grant by that repo, which is where it differs from commitproof: commitproof runs each
    // grant's `repo` through `normalize_checkout` and drops a grant whose checkout no longer reads (commitproof.rs),
    // then names the resolved checkout as one of the row's candidate repos. Here the bare lane name or the task id is
    // the whole of the match, so a lane name claimed in ANOTHER repo can refuse this row's take. The repo that would
    // scope it is the row's own (`commitproof::row_repos` reads `repo` / `check.repo`), and no row has one to give:
    // of 2896 distinct rows in the record exactly one carries a repo and none carries a repo AND a lane. A scope built
    // on it would drop nothing today, so it is not added; `--force --reason TEXT` (goals.rs `revised`) is the way past
    // a wrong refusal.
    let lanes = crate::commitproof::row_lanes(rec);
    match crate::custody::Book::open(r.root(), &r.settings).read() {
        Ok(grants) => {
            let held = grants.all_live().find(|(resource, grant)| {
                let claim_lane = resource
                    .strip_prefix("worktree:")
                    .and_then(|rest| rest.split_once(':'))
                    .map(|(_, lane)| lane)
                    .filter(|l| !l.is_empty());
                let matched_lane = claim_lane.is_some_and(|l| lanes.iter().any(|k| k == l));
                let matched_task = grant.get("task").and_then(Value::as_str) == Some(rid);
                matched_lane || matched_task
            });
            if let Some((resource, grant)) = held {
                let seat = grant.get("holder").and_then(Value::as_str).unwrap_or("unknown");
                return Some(format!(
                    "{rid} is held by {seat} ({}); a second taker is refused: the lane census reads a live claim on {resource}. {} wanted it, and only one seat may take a row. Take a row nobody holds, ask {seat} for `fab task handoff {rid} {}`, or take it over once its holder is gone.",
                    grants.holder(grant),
                    if by.is_empty() { "this seat" } else { by },
                    field(to)
                ));
            }
            None
        }
        Err(why) => {
            notes.push(format!(
                "{rid} custody NOT CHECKED for {holder}: the lane census did not read ({why}); the take is allowed, a broken reading never refuses. Re-read with `fab capacity` and `fleet q lanes`."
            ));
            None
        }
    }
}

fn slowed(r: &mut Record, rid: &str, words: &str, by: &str) -> Result<Row, Stop> {
    let Some(rec) = r.full(rid).map_err(Stop::No)? else {
        return Err(Stop::No(format!("no follow-through record {rid}")));
    };
    let words = field(words);
    if words.is_empty() {
        return Err(Stop::No("say what slowed you in one line".into()));
    }
    let state = if s(&rec, "state") == "open" {
        "active"
    } else {
        s(&rec, "state")
    }
    .to_owned();
    if s(&rec, "slowed") == words && state == s(&rec, "state") && !truthy(rec.get("recheck_s")) {
        return Err(Stop::Same(said(rid, "slowed by that")));
    }
    let mut new = rec.clone();
    new.insert("slowed".into(), Value::from(words.as_str()));
    new.insert("touched".into(), Value::from(now()));
    new.insert("state".into(), Value::from(state));
    append(r, new, "slowed", by, Value::from(words), Some(rec), false)
}

/// Whether `by` may end the task row `rec` as no longer needed.
fn may_abandon_row(root: &Path, settings: &Settings, rec: &Row, by: &str, maker: Option<&str>) -> Result<(), String> {
    use crate::resident::{ownerwait, values};
    let rid = s(rec, "id");
    if crate::owner::owner_names(settings).contains(&by.trim().to_lowercase()) {
        return Ok(());
    }
    if ownerwait::is_owner_ask(rec, &ownerwait::Knobs::of(&values(root)).label) {
        return Err(format!("{rid} is the owner's own ask, so only he ends it: his words close it, fab task close {rid} 'owner-withdrawn \"<quote>\"'"));
    }
    if crate::update::writer_may(rec, maker, by, "end") {
        return Ok(());
    }
    if !crate::handoff::may_move(root, settings, rec, by) {
        return Err(format!("only {rid}'s writer, owner seat, its project's lead or the integrator may end it as no longer needed; put the reason to them: fab task comment {rid} TEXT"));
    }
    Ok(())
}

fn may_abandon(r: &Record, rec: &Row, by: &str) -> Result<(), String> {
    let maker = r.maker(crate::record::s(rec, "id"));
    may_abandon_row(r.root(), &r.settings, rec, by, maker)
}

/// Abandon a routed legacy ledger row in the ledger that holds it (`status: "abandoned"`, never `"done"`, with who, when,
/// and why). Called outside the native record lock so the union lock is never taken inside the record lock.
#[allow(clippy::too_many_arguments)]
fn abandon_routed(
    t: &Tasks,
    st: &Settings,
    rows: &crate::union::Rows,
    rid: &str,
    why: &str,
    by: &str,
    dry: bool,
    as_json: bool,
    say: Say,
) -> Say {
    let why = field(why);
    if why.is_empty() {
        return say.fail(1, "fleet step: abandon needs the reason");
    }
    let paths = match crate::union::Paths::of(st) {
        Ok(p) => p,
        Err(e) => return say.fail(3, &format!("fleet step: {e}")),
    };
    let (ledger, held) = match crate::legacy::home(rows, &paths, rid) {
        Ok(h) => h,
        Err(e) => return say.fail(1, &format!("fleet step: {e}")),
    };
    let home_project = rows.homes.get(&held).cloned();
    let ts = now();
    let maker = t.with_record(|r| Ok(r.maker(&held).map(str::to_owned))).ok().flatten();
    let build = |prev: &Row| -> Result<Option<Row>, String> {
        let status = s(prev, "status");
        if status == "abandoned" {
            return Ok(None);
        }
        if !crate::legacy::open(prev) {
            return Err(format!("{held} is already {status}"));
        }
        let mut check = prev.clone();
        if verbs::tagged_project(&check).is_none() {
            if let Some(proj) = home_project.as_deref() {
                check.insert("project".into(), json!(proj));
            }
        }
        may_abandon_row(t.root(), st, &check, by, maker.as_deref())?;
        let mut row = crate::legacy::derived(prev, ts);
        for (k, v) in [
            ("status", json!("abandoned")),
            ("closed_reason", json!(why)),
            ("closed_by", json!(by)),
            ("closed_at", json!(ts)),
            ("closed_actor_source", json!("fab")),
            ("closed_actor_error", Value::Null),
        ] {
            row.insert(k.into(), v);
        }
        Ok(Some(row))
    };
    if dry {
        let prev = match rows.full(&held) {
            Ok(Some(row)) => row,
            Ok(None) => return say.fail(1, &format!("fleet step: no routed record {held}")),
            Err(e) => return say.fail(2, &format!("fleet step: routed task union UNKNOWN: {e}")),
        };
        let got = match build(&prev) {
            Ok(Some(row)) => Ok(row),
            Ok(None) => Err(Stop::Same(said(&held, "abandoned"))),
            Err(e) => Err(Stop::No(e)),
        };
        return preview(say, &ledger.display().to_string(), got, as_json);
    }
    let mut written: Option<Row> = None;
    match t.legacy_amend(st, &ledger, &held, |prev| {
        let next = build(prev)?;
        written = next.clone();
        Ok(next)
    }) {
        Ok(true) => {
            if let Some(row) = written.as_ref() {
                let from = rows.get(&held).map(|r| s(r, "status")).unwrap_or("open");
                crate::owner::asks::notify_owner_ask_task_state(t.root(), t.chat.as_ref(), row, from, "abandoned", by, &why);
            }
            say_lines(say, [format!("{held} close [abandoned]; {why} kept")])
        }
        Ok(false) => say_lines(say, [said(&held, "abandoned")]),
        Err(e) => say.fail(1, &format!("fleet step: {e}")),
    }
}

pub(crate) fn close(
    r: &mut Record,
    rid: &str,
    state: &str,
    words: &str,
    by: &str,
    dry: bool,
    open_children_stay: bool,
) -> Result<Row, Stop> {
    let rec = r.full(rid).map_err(Stop::No)?;
    if rec
        .as_ref()
        .is_some_and(|rec| truthy(rec.get("criteria_goal")))
    {
        return Err(Stop::No(
            "criteria goals close only through fab goal report or owner-authorized supersede"
                .into(),
        ));
    }
    let Some(rec) = rec else {
        return Err(Stop::No(format!("no follow-through record {rid}")));
    };
    if s(&rec, "state") == state {
        return Err(Stop::Same(said(rid, state)));
    }
    if closed(&rec) {
        return Err(Stop::No(format!("{rid} is already {}", s(&rec, "state"))));
    }
    if state == "abandoned" && s(&rec, "kind") == "task" {
        may_abandon(r, &rec, by).map_err(Stop::No)?;
    }
    let words = field(words);
    if words.is_empty() {
        return Err(Stop::No(
            if state == "done" {
                "done needs evidence (a commit sha, job id or artifact)"
            } else {
                "abandon needs the reason"
            }
            .into(),
        ));
    }
    let (mut children, mut qa, mut held) = (Vec::new(), String::new(), None);
    if state == "done" {
        if text::commit_cited(&words) {
            return Err(Stop::No(COMMIT_PROOF_REFUSED.into()));
        }
        qa = crate::settings::QA_LABEL.to_owned();
        children = verbs::open_children(r, rid);
        held = if qa.is_empty() {
            None
        } else {
            verbs::hold_why(&rec, &words, None, false)
        };
    }
    if !children.is_empty() && !open_children_stay {
        return Err(Stop::No(format!(
            "open sub-tasks: {}; close them first or explicitly use --open-children-stay",
            children.join(", ")
        )));
    }
    let mut new = rec.clone();
    if let Some(why) = held {
        let mut labels: Vec<Value> = rec
            .get("labels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !labels.iter().any(|l| l.as_str() == Some(qa.as_str())) {
            labels.push(Value::from(qa.as_str()));
        }
        new.insert("labels".into(), Value::Array(labels));
        new.insert("qa_close".into(), json!({"reason": words, "why": why, "ts": now(), "by": by, "open_children_stay": open_children_stay}));
        let read_back = match s(&new, "state") { "" => s(&new, "status").to_owned(), st => st.to_owned() };
        let row = append(
            r,
            new,
            "close-held",
            by,
            Value::from(why.as_str()),
            Some(rec),
            dry,
        )?;
        if dry {
            return Ok(row);
        }
        return Err(Stop::Held {
            rid: rid.to_owned(),
            why,
            qa,
            state: read_back,
        });
    }
    new.insert("state".into(), Value::from(state));
    new.remove("close_proposal");
    new.insert(
        "closed".into(),
        json!({"why": words, "by": by, "at": now()}),
    );
    if let Some(truth) = crate::duetruth::of(&new, now(), None) {
        new.insert("due_truth".into(), truth);
    }
    if !children.is_empty() {
        new.insert("open_children_at_close".into(), json!(children));
    }
    append(r, new, state, by, Value::from(words), Some(rec), dry)
}

fn observe(
    r: &mut Record,
    rid: &str,
    evidence: &str,
    by: &str,
    roster: &dyn Roster,
    close: bool,
) -> Result<Row, Stop> {
    if !rid
        .strip_prefix("goal/")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(Stop::No("use a legacy goal id (goal/N), not a task id".into()));
    }
    let Some(rec) = r
        .full(rid)
        .map_err(Stop::No)?
        .filter(|rec| s(rec, "kind") == "goal" && !truthy(rec.get("criteria_goal")))
    else {
        return Err(Stop::No(format!(
            "no legacy goal {rid}; criteria goals use fab goal measure and report"
        )));
    };
    let evidence = field(evidence);
    let empty = Map::new();
    let prev = verbs::obj(&rec, "observed").unwrap_or(&empty);
    let land = verbs::obj(&rec, "landed").cloned().unwrap_or_default();
    let binds = !prev.is_empty() && prev.get("sha").unwrap_or(&Value::Null) == land.get("sha").unwrap_or(&Value::Null);
    let same = binds && s(prev, "by") == by && s(prev, "evidence") == evidence;
    if closed(&rec) {
        if s(&rec, "state") == "done" && same {
            return Err(Stop::Same(said(rid, "done")));
        }
        return Err(Stop::No(format!("{rid} is already {}", s(&rec, "state"))));
    }
    let asked = verbs::obj(&rec, "qa_close").cloned().unwrap_or_default();
    if asked.is_empty() && land.is_empty() && !same {
        return Err(Stop::No(format!(
            "{rid} does not owe a QA observation; use fab goal done to request a close. To add evidence first: \
             fab goal revise {rid} --next '<what is next>' --because '<why>'"
        )));
    }
    let author = r
        .history(rid)
        .map_err(Stop::No)?
        .iter()
        .rev()
        .find(|h| s(h, "ev") == "add")
        .map(|h| s(h, "by").to_owned())
        .unwrap_or_default();
    let actor = by.to_lowercase();
    let claimants = [s(&rec, "owner"), author.as_str(), s(&asked, "by"), s(&land, "owner")];
    if claimants.iter().filter(|c| !c.is_empty()).any(|c| {
        c.to_lowercase() == actor || holder(r, roster, c).to_lowercase() == actor
    }) {
        return Err(Stop::No(
            "the observation needs an independent seat, not the goal author, owner, land or close claimant".into(),
        ));
    }
    if !text::specific(&evidence) || evidence == s(&asked, "reason") {
        return Err(Stop::No("name what was independently observed and give a checkable result or receipt, not the close reason".into()));
    }
    if same && !close {
        return Err(Stop::Same(said(rid, "observed")));
    }
    if text::commit_cited(&evidence) {
        return Err(Stop::No(COMMIT_PROOF_REFUSED.into()));
    }
    let now = now();
    let qa = crate::settings::QA_LABEL.to_owned();
    let mut new = rec.clone();
    new.insert(
        "observed".into(),
        json!({"evidence": evidence, "by": by, "ts": now, "owner": land.get("owner"), "land": land.get("land"), "sha": land.get("sha"), "rank": "told"}),
    );
    let labels: Vec<Value> = rec
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|l| l.as_str() != Some(qa.as_str()))
        .cloned()
        .collect();
    new.insert("labels".into(), Value::Array(labels));
    new.remove("qa_close");
    if close {
        let children = verbs::open_children(r, rid);
        if !children.is_empty() {
            return Err(Stop::No(format!(
                "open sub-tasks: {}; close them first or record the observation without --close",
                children.join(", ")
            )));
        }
        new.insert("state".into(), Value::from("done"));
        new.insert("closed".into(), json!({"why": evidence, "by": by, "at": now, "rank": "told"}));
        new.remove("closed_unverified");
    }
    append(r, new, "observed", by, Value::from(evidence), Some(rec), false)
}

pub(crate) fn check_of(
    st: &Settings,
    fields: &Map<String, Value>,
    current: Option<&Map<String, Value>>,
) -> Result<Option<Value>, String> {
    let given = |k: &str| fields.get(k).filter(|v| !v.is_null());
    if CHECK_FIELDS.iter().all(|k| given(k).is_none()) && !verbs::switch(fields, "no_host") {
        return Ok(None);
    }
    let held = |k: &str| current.and_then(|c| c.get(k)).filter(|v| !v.is_null());
    let cmd = given("check").or_else(|| held("cmd")).map(|v| py(Some(v))).unwrap_or_default();
    let bar = match given("bar") {
        Some(raw) => bar_of(&py(Some(raw))),
        None => held("bar").cloned(),
    };
    let Some(bar) = bar.filter(|_| !cmd.is_empty()) else {
        return Err("a check needs --check CMD and --bar '<=N' or '>=N'".into());
    };
    let repo = given("repo")
        .or_else(|| held("repo").filter(|v| truthy(Some(*v))))
        .map(|v| py(Some(v)))
        .unwrap_or_default();
    if !repo.is_empty() && !repo.starts_with('/') {
        return Err("--repo must be an absolute path".into());
    }
    if repo.is_empty() && st.goalloop.run_argv.iter().any(|w| w == "{repo}") {
        return Err(format!(
            "a check needs --repo DIR here: goalloop.run_argv ({}) ships that checkout to a fab node and runs the check there, and with no --repo every round would send nothing",
            st.goalloop.run_argv.join(" ")
        ));
    }
    let inputs: Vec<String> = given("inputs")
        .or_else(|| held("inputs"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|p| py(Some(p)))
        .collect();
    if inputs.len() > st.check_inputs_max || !inputs.iter().all(|p| p.starts_with('/')) {
        return Err(format!("--input takes up to {} absolute paths", st.check_inputs_max));
    }
    let names: std::collections::BTreeSet<&str> = inputs.iter().map(|p| p.rsplit('/').next().unwrap_or(p)).collect();
    if names.len() != inputs.len() {
        return Err("two --input files share a name; the stage holds each under its own name".into());
    }
    let host = match given("host") {
        Some(raw) => {
            let host = py(Some(raw)).trim().to_owned();
            if !node_name(&host) {
                return Err(format!(
                    "--host takes a node name (letters, digits, '.', '_', '-'), got {}",
                    crate::owner::pyrepr(Some(raw))
                ));
            }
            Some(host)
        }
        None if verbs::switch(fields, "no_host") => None,
        None => held("host").map(|h| py(Some(h))).filter(|h| !h.is_empty()),
    };
    if let Some(ref host) = host {
        crate::goalround::host_argv(&st.goalloop.run_argv, host)?;
    }
    let mut out = json!({"cmd": text::cut(&cmd, text::TEXT_MAX), "bar": bar, "repo": repo});
    if !inputs.is_empty() {
        out["inputs"] = json!(inputs.iter().map(|p| text::cut(p, text::TEXT_MAX)).collect::<Vec<_>>());
    }
    if let Some(host) = host {
        out["host"] = Value::from(host);
    }
    Ok(Some(out))
}

fn verify_host_known(root: &Path, check: Option<&Value>) -> Result<(), String> {
    let Some(host) = check
        .and_then(|c| c.get("host"))
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty())
    else {
        return Ok(());
    };
    let vals = crate::resident::values(root);
    let Some(client_root) = vals
        .get("console.fabd_client_root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    const FABD_TIMEOUT_S: f64 = 30.0;
    let timeout_s = FABD_TIMEOUT_S;
    let mut cmd = std::process::Command::new("fab");
    cmd.args(["nodes", "--json", "--client-root", client_root]);
    let Ok(ran) = fleetd_infra::child::capped(
        &mut cmd,
        None,
        crate::resident::safe_duration(timeout_s),
        1 << 20,
    ) else {
        return Ok(());
    };
    if !ran.status.is_some_and(|s| s.success()) {
        return Ok(());
    }
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&ran.out) else {
        return Ok(());
    };
    let Some(nodes) = doc.get("nodes").and_then(Value::as_array) else {
        return Ok(());
    };
    let known = nodes
        .iter()
        .filter_map(|row| row.get("node").and_then(Value::as_str))
        .any(|n| n == host);
    if !known {
        return Err(format!(
            "--host {host} is not a node fabd places on (`fab nodes` lists the estate), so every round would queue and measure nothing; nothing was pinned"
        ));
    }
    Ok(())
}

fn bar_of(raw: &str) -> Option<Value> {
    let raw = raw.trim();
    let (op, rest) = [
        ("<=", raw.strip_prefix("<=")),
        (">=", raw.strip_prefix(">=")),
    ]
    .into_iter()
    .find_map(|(op, r)| r.map(|r| (op, r)))?;
    let n = rest.trim_start();
    let digits = n.strip_prefix('-').unwrap_or(n);
    let (whole, frac) = digits
        .split_once('.')
        .map_or((digits, None), |(w, f)| (w, Some(f)));
    let ok = !whole.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit())
        && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()));
    if !ok {
        return None;
    }
    let value = n.parse::<f64>().ok()?;
    Some(json!({"op": op, "value": value}))
}

fn node_name(h: &str) -> bool {
    h.starts_with(|c: char| c.is_ascii_alphanumeric())
        && h.len() <= 64
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[cfg(test)]
mod take_census_tests {
    use super::*;

    #[test]
    fn take_of_a_row_whose_lane_a_seat_holds_is_refused_naming_the_holder() {
        let dir = std::env::temp_dir().join(format!("g5-goals-take-census-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let row = json!({
            "id": "task/1",
            "kind": "task",
            "state": "open",
            "ev": "add",
            "at": 1_796_000_000.0,
            "by": "seat-b",
            "owner": "seat-b",
            "title": "t",
            "next": "do the work",
            "due": "2030-01-01T00:00:00Z",
            "lane": "lane/held-lane",
        });
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        // The live book `fab work claim` writes: a grant on the row's lane, held by seat-b, claimed for task/1.
        let book = json!({
            "worktree:fleet:held-lane": {
                "holder": "seat-b", "session": null, "lease": "tok-1", "fence": 1,
                "exp_wall": 1_893_456_000.0, "ts": "2026-12-24T00:00:00Z", "task": "task/1",
            },
            "_fence": 1,
        });
        std::fs::write(dir.join("chat/.claims.json"), book.to_string()).unwrap();
        let st = Settings::from_values(&Map::new()).unwrap();
        let rec = Record::open(&dir, st).unwrap();
        struct Everyone;
        impl Roster for Everyone {
            fn known(&self, _: &str) -> Option<bool> { Some(true) }
        }
        let mut fields = Map::new();
        fields.insert("owner".into(), Value::from("seat-c"));
        let mut notes = Vec::new();
        let got = revised(
            &rec,
            rec.get("task/1").unwrap(),
            &fields,
            "seat-c",
            &Everyone,
            now(),
            false,
            &mut notes,
        );
        match got {
            Err(Stop::No(why)) => {
                assert!(why.contains("seat-b"), "the refusal names the holder: {why}");
                assert!(why.contains("held-lane"), "the refusal names the lane: {why}");
            }
            Ok(_) => panic!("a held lane refuses the take, naming its holder: the take was allowed"),
            Err(_) => panic!("a held lane refuses with a plain stop, naming its holder, not another kind of stop"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forced_goal_revise_moves_past_its_holder_instead_of_answering_the_stub() {
        let dir = std::env::temp_dir().join(format!("g5-goals-force-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("chat")).unwrap();
        let at = now() - 30.0;
        let row = json!({"id": "task/1", "kind": "task", "state": "open", "owner": "seat-old", "title": "t",
            "next": "do the work", "rev": 1, "ev": "add", "by": "seat-old", "at": at, "due": now() + 3600.0});
        std::fs::write(dir.join("follow.jsonl"), format!("{row}\n")).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"chat.owner_names": ["seat-owner"]}).to_string()).unwrap();
        let t = Tasks::open(&dir).with_custody_domain(&dir, &dir.join("chat"));
        struct Everyone;
        impl Roster for Everyone {
            fn known(&self, _: &str) -> Option<bool> { Some(true) }
        }
        let say = goal(
            &t,
            &["revise", "task/1", "--owner", "seat-new", "--force", "--reason", "the holder is gone"]
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
            Some("seat-owner"),
            &Everyone,
            None,
        );
        let said = format!("{}{}", say.lines().join("\n"), say.notes().join("\n"));
        assert!(!said.contains("nothing was forced"), "the stub answered instead of the move: {said}");
        // A forced move proposes what it would write and names the command that commits it, as `fleet step --owner --force` does.
        assert!(said.contains("seat-new") && said.contains("--force"), "the answer names neither the new holder nor the move that commits it: {said}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod step_union_tests {
    use super::*;
    use fleetd_infra::duty::{Call, Duty, Refusal};

    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    struct Everyone;
    impl Roster for Everyone {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
        fn with_authorized(&self, _: &Value, _: &str, f: &mut dyn FnMut()) -> Result<(), Refusal> { f(); Ok(()) }
    }

    /// A routed-union estate: the native record empty, one old-ledger row (`devp/18`) in its own ledger, routed by
    /// the route index — the shape `fab task show` prints as a routed task union row. The project is registered with
    /// its lead so the lead's close settles instead of parking as a proposal.
    fn estate(tag: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::var_os("TASKS_TEST_TMP").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let root = base.join(format!("g5-step-union-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fab/_global")).unwrap();
        std::fs::create_dir_all(root.join("fab/devp")).unwrap();
        std::fs::write(root.join("settings.json"), json!({"tasks.fab_home": root.join("fab")}).to_string()).unwrap();
        let bounds = Settings::from_values(&Map::new()).unwrap().ledger;
        let mut fleet = crate::ledger::Ledger::open(root.join("fab/_global/tasks.jsonl"), bounds).unwrap();
        let _held = fleet.lock().unwrap();
        fleet.append(&json!({"id": "task/1", "kind": "task", "status": "open", "title": "native"}).as_object().unwrap().clone()).unwrap();
        let row = json!({"id": "devp/18", "status": "in_progress", "title": "helm cred bridge", "project": "dev", "owner": "ds4flash",
            "criteria": ["the row is ended and leaves every list"], "refs": ["rust/crates/fleetd-tasks/src/goals.rs"]});
        let ledger = root.join("fab/devp/tasks.jsonl");
        let mut member = crate::ledger::Ledger::open(ledger.clone(), bounds).unwrap();
        let _held = member.lock().unwrap();
        member.append(&row.as_object().unwrap().clone()).unwrap();
        let routes = json!({"schema": 1, "kind": "fab-ledger-routes", "projects": {"dev": {
            "prefix": "devp", "keep_numbers": true, "org": "dev", "ledger": ledger.display().to_string(),
            "aliases": {}, "archive": null, "switched": null, "proof": null,
        }}});
        let index = root.join("fab/_global/ledger-routes.json");
        std::fs::write(&index, routes.to_string()).unwrap();
        std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o600)).unwrap();
        let repo = root.join("repo");
        std::fs::write(root.join("registry.json"), json!({"projects": {"dev": {"name": "dev", "path": repo}}}).to_string()).unwrap();
        std::fs::write(root.join("registry-authored.json"), json!({"version": 1, "projects": {"dev": {"path": repo,
            "team": {"v": 1, "members": [{"seat": "lead-seat", "family": "claude", "role": "lead"}]}}}}).to_string()).unwrap();
        std::fs::canonicalize(&root).unwrap()
    }

    fn close_row(t: &Tasks) -> (i64, String, String) {
        let caller = json!({"name": "lead-seat", "seat_id": "lead-seat", "principal_id": "lead-seat"});
        let r = t
            .call(&Call {
                op: "task.close",
                request: json!({"args": ["devp/18", "owner-withdrawn \"the owner took it back\""]}).as_object().unwrap(),
                caller: Some(&caller),
                roster: &Everyone,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
            })
            .expect("fab task close runs");
        (r["exit"].as_i64().unwrap_or(-1), r["stdout"].as_str().unwrap_or("").to_owned(), r["stderr"].as_str().unwrap_or("").to_owned())
    }

    #[test]
    fn step_on_a_routed_union_row_names_fab_task_close() {
        // 1. --done still refuses naming `fab task close`, which closes the row in its own ledger.
        {
            let root = estate("done");
            let t = Tasks::open(&root);
            let say = crate::goals::step(&t, &["devp/18".to_owned(), "--done".to_owned(), "probe".to_owned()], Some("lead-seat"), &Everyone);
            let (exit, stdout, stderr) = close_row(&t);
            let said = format!("{}{}", say.lines().join("\n"), say.notes().join("\n"));
            assert_ne!(say.code, 0, "done: step must not end a routed row: {said}");
            assert!(!said.contains("no follow-through record"), "done: the step door still claims the row holds no record: {said}");
            assert!(said.contains("fab task close devp/18"), "done: the refusal must name the door that ends the row: {said}");
            assert_eq!(exit, 0, "done: the door the refusal names must end the row: {stdout}{stderr}");
            let ledger: String = std::fs::read_to_string(root.join("fab/devp/tasks.jsonl")).unwrap();
            let last: Value = serde_json::from_str(ledger.lines().last().expect("the ledger keeps its row")).unwrap();
            assert_eq!(last.get("status").and_then(Value::as_str), Some("closed"), "done: the routed row closes in its own ledger: {ledger}");
            let native_text = std::fs::read_to_string(root.join("follow.jsonl")).unwrap_or_default();
            assert!(!native_text.contains("devp/18"), "done: no native copy is minted: {native_text}");
            let _ = std::fs::remove_dir_all(&root);
        }

        // 2. --abandon by a stranger is refused; by its owner reads abandoned with who, when, why, and stays readable.
        {
            let root = estate("abandon-owner");
            let t = Tasks::open(&root);
            let denied = crate::goals::step(&t, &["devp/18".to_owned(), "--abandon".to_owned(), "obsolete".to_owned()], Some("stranger-seat"), &Everyone);
            let denied_said = format!("{}{}", denied.lines().join("\n"), denied.notes().join("\n"));
            assert_ne!(denied.code, 0, "stranger must be refused: {denied_said}");
            assert!(denied_said.contains("owner seat"), "stranger refusal names who may end it: {denied_said}");
            let ledger_before: String = std::fs::read_to_string(root.join("fab/devp/tasks.jsonl")).unwrap();
            let last_before: Value = serde_json::from_str(ledger_before.lines().last().unwrap()).unwrap();
            assert_eq!(last_before.get("status").and_then(Value::as_str), Some("in_progress"), "stranger refusal leaves row open");

            let ok = crate::goals::step(&t, &["devp/18".to_owned(), "--abandon".to_owned(), "obsolete old row".to_owned()], Some("ds4flash"), &Everyone);
            assert_eq!(ok.code, 0, "owner abandon must succeed: {:?} {:?}", ok.lines(), ok.notes());
            let ok_out = ok.lines().join("\n");
            assert!(ok_out.contains("[abandoned]") && ok_out.contains("obsolete old row") && !ok_out.contains("already abandoned"), "first write must not say already abandoned: {ok_out}");
            let repeat = crate::goals::step(&t, &["devp/18".to_owned(), "--abandon".to_owned(), "obsolete old row".to_owned()], Some("ds4flash"), &Everyone);
            assert!(repeat.code == 0 && repeat.lines().join("\n").contains("already abandoned"), "repeat is idempotent: {:?}", repeat.lines());
            let ledger: String = std::fs::read_to_string(root.join("fab/devp/tasks.jsonl")).unwrap();
            let last: Value = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
            assert_eq!(last.get("status").and_then(Value::as_str), Some("abandoned"), "routed row reads abandoned, never done: {ledger}");
            assert_eq!(last.get("closed_by").and_then(Value::as_str), Some("ds4flash"));
            assert_eq!(last.get("closed_reason").and_then(Value::as_str), Some("obsolete old row"));
            assert!(last.get("closed_at").and_then(Value::as_f64).is_some_and(|at| at > 0.0));
            let native_text = std::fs::read_to_string(root.join("follow.jsonl")).unwrap_or_default();
            assert!(!native_text.contains("devp/18"), "abandon: no native copy is minted: {native_text}");

            let caller = json!({"name": "ds4flash", "seat_id": "ds4flash", "principal_id": "ds4flash"});
            let shown = t.call(&Call {
                op: "task.show",
                request: json!({"args": ["devp/18"]}).as_object().unwrap(),
                caller: Some(&caller),
                roster: &Everyone,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
            }).expect("fab task show reads abandoned routed row");
            let stdout = shown["stdout"].as_str().unwrap_or("");
            assert_eq!(shown["exit"].as_i64(), Some(0), "row stays readable: {shown}");
            assert!(stdout.contains("[abandoned]") && stdout.contains("obsolete old row"), "show prints abandoned + reason: {stdout}");
            let _ = std::fs::remove_dir_all(&root);
        }

        // 3. --abandon by project lead succeeds; owner-ask routed row is refused for both owner and lead.
        {
            let root = estate("abandon-lead-and-owner-ask");
            let bounds = Settings::from_values(&Map::new()).unwrap().ledger;
            let ledger_path = root.join("fab/devp/tasks.jsonl");
            let mut member = crate::ledger::Ledger::open(ledger_path.clone(), bounds).unwrap();
            let _held = member.lock().unwrap();
            member.append(&json!({"id": "devp/19", "status": "open", "title": "owner wish", "project": "dev", "owner": "ds4flash", "labels": ["owner-ask"]}).as_object().unwrap().clone()).unwrap();
            drop(_held);

            let t = Tasks::open(&root);
            let lead_ok = crate::goals::step(&t, &["devp/18".to_owned(), "--abandon".to_owned(), "lead cleanup".to_owned()], Some("lead-seat"), &Everyone);
            assert_eq!(lead_ok.code, 0, "project lead abandon must succeed: {:?} {:?}", lead_ok.lines(), lead_ok.notes());

            let ask_denied = crate::goals::step(&t, &["devp/19".to_owned(), "--abandon".to_owned(), "try drop".to_owned()], Some("lead-seat"), &Everyone);
            let ask_said = format!("{}{}", ask_denied.lines().join("\n"), ask_denied.notes().join("\n"));
            assert_ne!(ask_denied.code, 0, "owner-ask routed row must be refused: {ask_said}");
            assert!(ask_said.contains("owner's own ask"), "owner-ask refusal explains why: {ask_said}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
