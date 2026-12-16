//! The timed goal and task record's own verbs on `owner.run`: `fleet step` (a task's next act, owner and clock) and
//! `fab goal` (a goal: a title, a clock, and optionally a check its rounds measure against a bar), gen3 fleetd/follow.py
//! cmd_step and cmd_goal over Follow.create, revise, slowed and close. Both write the one record `fab task` reads (`record`),
//! through the same admission `fab task add` takes (`verbs::admit`), and answer gen3's lines.
//!
//! A round (`fab goal round`, and each due recheck on the clock) runs the check through `goalloop.run_argv`: crate::goalround.
//! `--host NODE` pins rounds via `goalround::host_argv` and checks `console.fabd_client_root` when bound (`verify_host_known`).
//! Owner-criteria goals (`fab goal add --words-ref ...`, `propose`, `measure`, `report`, `supersede`, `list --criteria`,
//! `cycle`, `sync`, `reconcile`) dispatch to `crate::goalcriteria`.
//!
//! A forced move's custody fence (`--force --reason`: override.py's `ask` and every check gen3's revise runs before `_forced`)
//! answers gen3's own unbound-custody UNKNOWN (`FORCE_UNBOUND`), and a cited commit on `fab goal` refuses until a checkout
//! is threaded (`COMMIT_PROOF_REFUSED`). `fleet step --import` (gen 1's goal-steps.json index) is built, admitting `task/N`
//! ids only. A take of a task row another seat holds is allowed and said, as gen3 allows it past an unbound lane census.

use crate::argv::{self, Arity, Flag};
use crate::clock::{iso, now, parse_duration, parse_stamp};
use crate::owner::{posture, py, truthy};
use crate::record::{closed, s, Expect, Record, Row};
use crate::settings::Settings;
use crate::text::{self, field, repr};
use crate::verbs::{self, said, Say};
use crate::Tasks;
use fleetd_infra::duty::Roster;
use serde_json::{json, Map, Value};
use std::path::Path;

/// gen3 follow.py GOAL_USAGE and STEP_USAGE, word for word.
pub(crate) const GOAL_USAGE: &str = "usage: fab goal add TITLE... (--due WHEN | --recheck DUR) [--check CMD --bar '<=N'|'>=N' [--repo DIR] [--input PATH]... [--host NODE]] [--criterion TEXT]... [--ref REF]... [--owner SEAT] [--next TEXT] [--priority P0-P3] [--project NAME]\n       fab goal show|history ID | list [--all] [--json] | round ID | slowed ID TEXT... | done ID EVIDENCE... | abandon ID WHY... | revise ID [--title T] [--next T] [--owner S [--force --reason TEXT [--apply]]] [--due WHEN|--no-due] [--recheck DUR|--no-recheck] [--check CMD] [--bar B] [--repo DIR] [--input PATH]... [--host NODE|--no-host] [--project NAME] [--add-label LABEL]... [--remove-label LABEL]... [--because TEXT] | report [--since WHEN]\n       fab goal observed goal/N --evidence EVIDENCE [--close] (independent check of a legacy goal)\n       --host NODE makes the check host-bound: every round runs pinned hard on that node or records RED there, never another machine's number. It needs a fab runner in goalloop.run_argv and a node `fab nodes` lists.";
/// What help on `fab goal` prints (gen3 ownerops usage): the timed goal's usage, then the criteria port's.
pub(crate) const GOAL_HELP: &str = "usage: fab goal add TITLE... (--due WHEN | --recheck DUR) [--check CMD --bar '<=N'|'>=N' [--repo DIR] [--input PATH]... [--host NODE]] [--criterion TEXT]... [--ref REF]... [--owner SEAT] [--next TEXT] [--priority P0-P3] [--project NAME]\n       fab goal show|history ID | list [--all] [--json] | round ID | slowed ID TEXT... | done ID EVIDENCE... | abandon ID WHY... | revise ID [--title T] [--next T] [--owner S [--force --reason TEXT [--apply]]] [--due WHEN|--no-due] [--recheck DUR|--no-recheck] [--check CMD] [--bar B] [--repo DIR] [--input PATH]... [--host NODE|--no-host] [--project NAME] [--add-label LABEL]... [--remove-label LABEL]... [--because TEXT] | report [--since WHEN]\n       fab goal observed goal/N --evidence EVIDENCE [--close] (independent check of a legacy goal)\n       --host NODE makes the check host-bound: every round runs pinned hard on that node or records RED there, never another machine's number. It needs a fab runner in goalloop.run_argv and a node `fab nodes` lists.\nusage: fab goal add TITLE... --owner SEAT --words-ref REF (--act TEXT (--due WHEN|--recheck DUR) | --from ID) [--why TEXT] [--project NAME] [--priority RANK] [--force-new --because TEXT]\n       fab goal propose ID | revise ID | measure ID KEY --pass VALUE|--fail VALUE --how CMD [--ref REF]\n       fab goal report ID POST | supersede ID --owner-ref REF [--by ID]\n       fab goal show ID [--json] | list --criteria [--all|--done] [--json] | cycle [--since WHEN|--days N] [--json] | sync\n       fab goal reconcile --cursor SHA256 (admitted seats.manage operator; completes only a proved durable intent)\nadd reads WORDS: then CRITERIA: on stdin. Each criterion is '- outcome :: proof'; exactly one '-!' tests his why.\nrevise reads CRITERIA: only. Approval, evidence after that approval, closed children and an actual report are required for done.";
pub(crate) const STEP_USAGE: &str = "usage: fleet step TASK --act TEXT [--owner SEAT [--force --reason TEXT [--apply]]] [--priority P0-P3] (--due WHEN | --recheck DUR) [--dry-run] | fleet step TASK [--done EVIDENCE [--open-children-stay] | --abandon WHY | --clear] [--dry-run] | fleet step --list [--json] | fleet step --import PATH [--dry-run]";

/// gen3 GOAL_FLAGS, with --criterion, --ref, --input, --add-label and --remove-label collecting.
const GOAL_FLAGS: [Flag; 26] = [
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

/// gen3 cmd_goal's flags for `observed` (follow.py d786b1ff): the evidence and the close.
const OBSERVED_FLAGS: [Flag; 2] = [
    Flag("--evidence", "evidence", Arity::Value),
    Flag("--close", "close", Arity::Switch),
];
const OBSERVED_USAGE: &str = "fab goal observed: use goal/N --evidence EVIDENCE [--close]";
/// The commit-proof door's refusal for the `fab goal` path, which does not yet thread the row's cwd and the `--repo`
/// override the door needs (crate::commitproof proves it on `fab task close|observed`): a goal that closes on a cited
/// commit is refused by name rather than taken on trust.
const COMMIT_PROOF_REFUSED: &str = "a cited commit is proven by the commit-proof door (crate::commitproof: resolved, an ancestor of the trunk, touching the row's paths), which `fab goal` does not yet thread a checkout into; prove it with `fab task observed`, or describe the outcome without a sha; nothing was recorded";

/// gen3 STEP_FLAGS.
const STEP_FLAGS: [Flag; 19] = [
    Flag("--act", "next", Arity::Value),
    Flag("--owner", "owner", Arity::Value),
    Flag("--due", "due", Arity::Value),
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

/// The subverbs that reach the criteria port (gen3 ownerops goal_is_criteria).
const CRITERIA_VERBS: [&str; 6] = ["propose", "measure", "supersede", "cycle", "sync", "reconcile"];
const CHECK_FIELDS: [&str; 5] = ["check", "bar", "repo", "inputs", "host"];
/// gen3 Follow._forced with no custody owner bound to fence the old holder (its `overrides`/`force_check` ports unbound):
/// gen5's custody has no forced-move fence yet, so an asked force is refused here, after every check gen3 runs first.
const FORCE_UNBOUND: &str = "UNKNOWN: no custody owner is bound to fence the old holder, so nothing was forced (two writers on one row is the failure a forced move must not make)";
/// gen3 follow.py SENDER: the old step watch's machine sender, the author an import's admission is checked as.
const IMPORT_SENDER: &str = "goal-steps";
/// What gen3's lane census answers when no lane reader is bound (follow.py lane_evidence): gen5 has none yet.
const NO_CENSUS: &str = "the lane custody reader is not bound";

/// How a record write stopped short of a row: refused, already as asked (gen3 Unchanged), or a close held for its check.
pub(crate) enum Stop {
    No(String),
    Same(String),
    Held {
        rid: String,
        why: String,
        qa: String,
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

/// gen3 _done, _held_close and ownerops.run's Unchanged answer: what one write says.
fn done(mut say: Say, what: &str, held_what: &str, got: Result<Row, Stop>, notes: &[String]) -> Say {
    match got {
        Ok(row) => {
            say.out(&format!("{} {} [{}]", s(&row, "id"), s(&row, "ev"), s(&row, "state")));
            for line in notes {
                say.out(&format!("  {line}"));
            }
        }
        Err(Stop::No(why)) => return say.fail(1, &format!("{what}: {why}")),
        Err(Stop::Same(line)) => return say_lines(Say::default(), [line]),
        Err(Stop::Held { rid, why, qa }) => {
            let label = if qa.is_empty() { "held" } else { qa.as_str() };
            let (command, who) = verbs::qa_remedy(&rid);
            say.err(&format!("{held_what}: {rid} is {label}, NOT closed: {why}; {who}: `{command}`"));
        }
    }
    say
}

/// gen3 ownerops goal_is_criteria: does this `fab goal` call reach the criteria port?
fn is_criteria(t: &Tasks, args: &[String], body: Option<&str>) -> bool {
    let sub = args.first().map(String::as_str).unwrap_or("");
    // gen3 ownerops (d786b1ff): the legacy goal door owns `observed`; evidence text (say "--from=...") cannot redirect it.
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

/// `fab goal` (gen3 cmd_goal).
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
        return crate::goalcriteria::run(t, args, seat, roster, body);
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
        // gen3 cmd_goal round (follow.py:4158). The check runs outside the record's lock, which a round of up to
        // goalloop.check_timeout_s must never hold.
        let Some(rid) = words.first() else { return say.fail(2, GOAL_USAGE) };
        return done(say, "fab goal round", "fab goal", crate::goalround::round(t, rid, Some(by)), &[]);
    }
    t.with_record(|r| {
        r.refresh()?;
        Ok(goal_verb(r, Say::default(), verb, fields, &words, by, roster))
    })
    .unwrap_or_else(|e| say.fail(3, &format!("fab goal: {e}")))
}

fn goal_verb(
    r: &mut Record,
    mut say: Say,
    verb: &str,
    mut fields: Map<String, Value>,
    words: &[String],
    by: &str,
    roster: &dyn Roster,
) -> Say {
    match verb {
        "add" => {
            if let Some(project) = verbs::flag(&fields, "project").map(str::to_owned) {
                let project = match crate::update::moved_project(r.root(), &project) {
                    Ok(project) => project,
                    Err(why) => return say.fail(2, &format!("fab goal add: {why}")),
                };
                fields.insert("about".into(), Value::from(project.as_str()));
                fields.insert("project".into(), Value::from(project));
            }
            fields.insert("title".into(), Value::from(words.join(" ")));
            return done(say, "fab goal add", "fab goal", create(r, "goal", None, &fields, by, roster, false), &[]);
        }
        "list" => return list(r, say, None, verbs::switch(&fields, "all"), verbs::switch(&fields, "json")),
        "observed" => {
            let evidence = verbs::flag(&fields, "evidence").unwrap_or("");
            if words.len() != 1 || evidence.is_empty() {
                return say.fail(2, OBSERVED_USAGE);
            }
            let got = observe(r, &words[0], evidence, by, roster, verbs::switch(&fields, "close"));
            return done(say, "fab goal observed", "fab goal", got, &[]);
        }
        _ => {}
    }
    let Some(rid) = words.first() else { return say.fail(2, GOAL_USAGE) };
    match verb {
        "show" => {
            let Some(rec) = r.get(rid) else {
                return say.fail(1, &format!("fab goal: no follow-through record {rid}"));
            };
            if verbs::switch(&fields, "json") {
                say.out(&encode(rec));
                say
            } else {
                say_lines(say, verbs::show_lines(r, rec))
            }
        }
        "history" => {
            let hist = match r.history(rid) {
                Ok(hist) => hist,
                Err(why) => return say.fail(1, &format!("fab goal history: {why}")),
            };
            if hist.is_empty() {
                return say.fail(1, &format!("fab goal: no follow-through record {rid}"));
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
            say
        }
        "revise" => {
            let force = match force_of(&fields, by) {
                Ok(force) => force,
                Err(why) => return say.fail(2, &format!("fab goal revise: {why}")),
            };
            if let Some(project) = verbs::flag(&fields, "project").map(str::to_owned) {
                match crate::update::moved_project(r.root(), &project) {
                    Ok(project) => {
                        fields.insert("project".into(), Value::from(project));
                    }
                    Err(why) => return say.fail(2, &format!("fab goal revise: {why}")),
                }
            }
            if fields.contains_key("add_label") || fields.contains_key("remove_label") {
                if let Err(why) = crate::update::validate_labels(&mut fields, &r.settings) {
                    return say.fail(2, &format!("fab goal revise: {why}"));
                }
            }
            let mut notes = Vec::new();
            let got = revise(r, rid, &fields, by, roster, force, false, &mut notes);
            done(say, "fab goal revise", "fab goal", got, &notes)
        }
        "slowed" => done(say, "fab goal slowed", "fab goal", slowed(r, rid, &words[1..].join(" "), by), &[]),
        "done" | "abandon" => {
            let state = if verb == "done" { "done" } else { "abandoned" };
            done(say, &format!("fab goal {verb}"), "fab goal", close(r, rid, state, &words[1..].join(" "), by, false, false), &[])
        }
        _ => say.fail(2, GOAL_USAGE),
    }
}

/// `fab goal report [--since WHEN]`: the morning report's lines over any window (gen3 cmd_goal report).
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

/// gen3 DURATION: digits and one unit, nothing else (a zero count matches, and reads as no time).
fn is_duration(raw: &str) -> bool {
    raw.len() > 1
        && raw.ends_with(['s', 'm', 'h', 'd'])
        && raw[..raw.len() - 1].bytes().all(|b| b.is_ascii_digit())
}

/// `fleet step` (gen3 cmd_step).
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
        // The cutover's one-way import of the old index. It takes no TASK word: the index names its own rows.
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
    t.with_record(|r| {
        r.refresh()?;
        if listed {
            return Ok(list(r, say, Some("task"), false, as_json));
        }
        if words.len() != 1 || !verbs::full_task_id(&words[0]) || verbs::goal_id(&words[0]) {
            return Ok(say.fail(2, STEP_USAGE));
        }
        Ok(step_row(r, say, &words[0], fields, by, roster, dry))
    })
    .unwrap_or_else(|e| Say::default().fail(3, &format!("fleet step: {e}")))
}

fn step_row(
    r: &mut Record,
    say: Say,
    rid: &str,
    mut fields: Map<String, Value>,
    by: &str,
    roster: &dyn Roster,
    dry: bool,
) -> Say {
    let stay = verbs::switch(&fields, "open_children_stay");
    let as_json = verbs::switch(&fields, "json");
    let path = r.path().display().to_string();
    let answer = |say: Say, got: Result<Row, Stop>, notes: &[String]| {
        if dry { preview(say, &path, got, as_json) } else { done(say, "fleet step", "fleet step", got, notes) }
    };
    if let Some(evidence) = verbs::flag(&fields, "done") {
        return answer(say, close(r, rid, "done", evidence, by, dry, stay), &[]);
    }
    if fields.contains_key("abandon") || verbs::switch(&fields, "clear") {
        let why = verbs::flag(&fields, "abandon")
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("cleared by {by}"));
        return answer(say, close(r, rid, "abandoned", &why, by, dry, stay), &[]);
    }
    if ["next", "due", "recheck", "owner", "priority"].iter().all(|k| !fields.contains_key(*k)) {
        let Some(rec) = r.get(rid) else {
            return say.fail(1, &format!("fleet step: {rid} has no step — `fleet step {rid} --act TEXT --due WHEN`"));
        };
        return say_lines(say, verbs::show_lines(r, rec));
    }
    let force = match force_of(&fields, by) {
        Ok(force) => force,
        Err(why) => return say.fail(2, &format!("fleet step: {why}")),
    };
    let current = r.get(rid).cloned();
    if current.as_ref().is_some_and(|c| !closed(c)) {
        let mut notes = Vec::new();
        let got = revise(r, rid, &fields, by, roster, force, dry, &mut notes);
        return answer(say, got, &notes);
    }
    if force {
        return say.fail(2, &format!("fleet step: --force moves a held row; {rid} holds no open record"));
    }
    if !fields.contains_key("title") {
        let title = current.as_ref().map(|c| s(c, "title")).filter(|t| !t.is_empty()).unwrap_or(rid).to_owned();
        fields.insert("title".into(), Value::from(title));
    }
    answer(say, create(r, "task", Some(rid), &fields, by, roster, dry), &[])
}

/// gen3 _preview: the exact row a write would append, and the file it would go to; nothing is written.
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

/// gen3 _force_of over override.ask: Ok(false) with no `--force`, Ok(true) for a force with a proved caller and a reason,
/// else the refusal (`--reason` alone is a misuse; a force with no reason is refused, as its receipt carries it). gen3's
/// `Force(by, reason)` goes on to the custody fence; gen5 has none to hand it to (FORCE_UNBOUND), so only the answer is kept.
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

/// gen3 _valid_old_step: the shape the old index's own leg required of one entry, plus an id this record can hold.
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

/// gen3 Follow.import_steps: the old `fleet step` index (`goal-steps.json`, schema 1) into this record, each entry
/// admitted as a filing door admits it, with the old index's two leniencies (a past due stands, a retired owner stands).
/// A missing file is a first run; an unreadable or malformed index is UNKNOWN and writes nothing; a record already present
/// is left alone. One departure, named: the prefixes this record may hold are `task` alone here, the narrowing gen3 takes
/// when `follow.ledger_seat_projects` or the route index does not read (gen5 binds neither to this door yet).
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
        // gen3 _import_refusal: the filing door's own admission, the due handed over as a future word of the same
        // instant (its SHAPE checked, never its freshness) and every owner known for that one call.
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

/// gen3 cmd_step's import answer: the counts, then each id; UNKNOWN exits 3.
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

/// gen3 _list: every record of a kind (None: every kind), oldest first.
fn list(r: &Record, mut say: Say, kind: Option<&str>, include_closed: bool, as_json: bool) -> Say {
    let rows: Vec<&Row> = r
        .items(include_closed)
        .into_iter()
        .filter(|rec| kind.is_none_or(|k| s(rec, "kind") == k))
        .collect();
    if as_json {
        say.out(&encode(&rows));
        return say;
    }
    if rows.is_empty() {
        say.out(&format!("no {}{} records. {}", if include_closed { "" } else { "open " }, kind.unwrap_or("follow-through"), verbs::FIRST_RECORD));
        return say;
    }
    let now = crate::clock::now();
    for rec in rows {
        let d = verbs::deadline(r, rec).map_or("-".into(), |(at, what)| {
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

/// Append `row` as event `ev` against the row it replaces (gen3 _append): stamped, then written under the lock, or
/// returned as it would be written when `dry`.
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

/// gen3 Follow.create: a new goal (its id minted) or a task row under the id a step names.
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
    let current = r.get(rid).cloned();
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
        // gen3 _carried_tag: a tag the row already held carries onto its new record, never one a caller supplied.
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

/// gen3 Follow.revise over _revised: a new step, owner or clock is the owner's act, so it clears a latch and makes the
/// record active. The same ask again is no act.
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
    let Some(rec) = r.get(rid).cloned() else {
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
    let new = revised(r, &rec, fields, by, roster, now(), force, notes)?;
    if force {
        let to = s(&new, "owner").to_owned();
        let old = s(&rec, "owner").trim().to_owned();
        if old.is_empty() || old.to_lowercase() == to.to_lowercase() {
            return Err(Stop::No(format!("{rid} has no other holder to force it from; move it without --force")));
        }
        return Err(Stop::No(FORCE_UNBOUND.into()));
    }
    let note = revise_note(&rec, &new, fields);
    append(r, new, "revise", by, note, Some(rec), dry)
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

/// gen3 Follow.holder: the seat that holds `owner`'s rows now, the name it was renamed to, else `owner`. The rename is
/// gen3 rest.renamed_to's lineage read (`<root>/.state/actors.json`, fleetd_seats::record::lineage_name) whose name is a
/// seat the roster knows; the chat roster's live alias window (duty 9) is not read here. A lineage that does not read
/// renames nothing.
fn holder(r: &Record, roster: &dyn Roster, owner: &str) -> String {
    if owner.is_empty() || roster.known(owner) == Some(true) {
        return owner.to_owned();
    }
    fleetd_seats::record::lineage_name(r.root(), owner)
        .filter(|name| roster.known(name) == Some(true))
        .unwrap_or_else(|| owner.to_owned())
}

/// gen3 Follow._revised: the row a revise of `rec` would append, built with no write (`fab task update`'s clock leg
/// reads it too). Stop::Same is an ask that already holds. `forced` skips the take refusal (the override door's way past it).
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
    let mut new = rec.clone();
    let text_of = |k: &str| verbs::flag(fields, k).map(field);
    if let Some(title) = text_of("title") {
        new.insert("title".into(), Value::from(title));
    }
    if let Some(next) = text_of("next") {
        new.insert("next".into(), Value::from(next));
    }
    if let Some(to) = text_of("owner") {
        owner_error(roster, &to)?;
        // A forced move skips the take refusal: the override door is the way past it (gen3 _revised).
        if let Some(why) = take_refusal(rec, &to, by, notes).filter(|_| !forced) {
            return Err(Stop::No(format!(
                "{why} (--force --reason TEXT moves it anyway)"
            )));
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
        .take(verbs::CRITERIA_MAX)
        .collect();
    if !criteria.is_empty() {
        new.insert("criteria".into(), Value::Array(criteria));
    }
    if let Some(p) = verbs::flag(fields, "priority") {
        if !r.settings.priorities.iter().any(|rank| rank == p) {
            return Err(Stop::No(format!(
                "--priority is one of {}",
                r.settings.priorities.join(", ")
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
        let clock: Map<String, Value> = ["due", "recheck"]
            .into_iter()
            .filter_map(|k| fields.get(k).map(|v| (k.into(), v.clone())))
            .collect();
        let (due, recheck) = verbs::clock_of(r, &clock, now)?;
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

/// Python's `==` on decoded JSON, which a revise to what holds is read by: an int and a float of one value are equal (a
/// due gen3 wrote as 1796000000.0 is the stamp 1796000000 an update names).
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

/// gen3 _owner_error: the owner a write names is a seat, or the word unowned.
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

/// gen3 _take_refusal: why `by` may not move the row's owner to `to`, or None. A dispatch reserving the row holds
/// it; a goal has no task child census, so its take is refused while its owner stands; a task's census is unbuilt, which
/// gen3 reads as a reader that did not read, so the take is allowed and the note says so.
fn take_refusal(rec: &Row, to: &str, by: &str, notes: &mut Vec<String>) -> Option<String> {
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
    notes.push(format!(
        "{rid} custody NOT CHECKED for {holder}: the custody reader did not read ({NO_CENSUS}); the take is allowed, a broken reading never refuses. Re-read with `fab capacity` and `fleet q lanes`; not counted: fleet 0.1 has no friction ledger yet."
    ));
    None
}

/// gen3 Follow.slowed: one line of what slowed the record; an open record goes active.
fn slowed(r: &mut Record, rid: &str, words: &str, by: &str) -> Result<Row, Stop> {
    let Some(rec) = r.get(rid).cloned() else {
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

/// gen3 Follow.close with the guards `fab task close` applies: a done row's open sub-tasks and its owed check.
pub(crate) fn close(
    r: &mut Record,
    rid: &str,
    state: &str,
    words: &str,
    by: &str,
    dry: bool,
    open_children_stay: bool,
) -> Result<Row, Stop> {
    let rec = r.get(rid).cloned();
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
        qa = r.settings.qa_label.clone();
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
        });
    }
    new.insert("state".into(), Value::from(state));
    new.insert(
        "closed".into(),
        json!({"why": words, "by": by, "at": now()}),
    );
    if !children.is_empty() {
        new.insert("open_children_at_close".into(), json!(children));
    }
    append(r, new, state, by, Value::from(words), Some(rec), dry)
}

/// gen3 Follow.observe_goal (d786b1ff, with 6f860a76's commit proof): an independent seat's witness that a held legacy goal
/// works, written on the goal's own row. It clears the QA hold a land-citing close left (qa_close and the QA label), binds
/// to the land the row carries now, and with `close` also closes it. Refused: a task or criteria goal; a goal that owes no
/// observation; the goal's owner, author, close claimant or land owner (or the seat any of them was renamed to); evidence
/// that is the close reason or names nothing checkable; a cited commit (gen5 has no commit-proof door, so every close
/// door refuses one rather than take it on an independent seat's word); and `--close` over open sub-tasks.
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
        .get(rid)
        .filter(|rec| s(rec, "kind") == "goal" && !truthy(rec.get("criteria_goal")))
        .cloned()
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
            "{rid} does not owe a QA observation; use fab goal done to request a close"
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
    let qa = r.settings.qa_label.clone();
    let mut new = rec.clone();
    new.insert(
        "observed".into(),
        json!({"evidence": evidence, "by": by, "ts": now, "owner": land.get("owner"), "land": land.get("land"), "sha": land.get("sha")}),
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
        new.insert("closed".into(), json!({"why": evidence, "by": by, "at": now}));
        new.remove("closed_unverified");
    }
    append(r, new, "observed", by, Value::from(evidence), Some(rec), false)
}

/// gen3 Follow._check: the check a goal's rounds run and the bar they are judged by, or None when no check word was given.
/// On a revise, `current` is the check the record holds, and a field not given keeps its value.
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
    // gen3 _check (edc4cd292f, goal/11 12-07): a runner that ships the check's checkout, given none, ran `fab run --repo ''`
    // from fleetd's own directory; fab sent nothing and exited 1, so every round read RED.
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

/// gen3 `ownerops.fab_hosts` + `Follow._check`: when `console.fabd_client_root` is configured, ask `fab nodes --json`
/// whether `host` is a node fabd places on. An unbound or unreachable fabd answers UNKNOWN (never refuses work),
/// matching gen3 `ownerops.py:113-114`; a definite answer excluding `host` refuses at the door.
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
    let timeout_s = vals
        .get("console.fabd_timeout_s")
        .and_then(Value::as_f64)
        .unwrap_or(2.0)
        .clamp(0.1, 30.0);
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

/// gen3 BAR: `<=N` or `>=N` as {op, value}.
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

/// gen3 NODE_NAME: a letter or digit, then up to 63 of letters, digits, '.', '_', '-'.
fn node_name(h: &str) -> bool {
    h.starts_with(|c: char| c.is_ascii_alphanumeric())
        && h.len() <= 64
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn is_duration_non_ascii_does_not_panic() {
        assert!(!is_duration("é"));
        assert!(!is_duration("5é"));
        assert!(is_duration("15m"));
    }

    #[test]
    fn list_out_of_range_deadline_epoch_does_not_panic() {
        let dir = std::env::temp_dir().join(format!("g5-goals-iso-oob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = json!({
            "id": "goal/1",
            "kind": "goal",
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
        let say = list(&rec, Say::default(), Some("goal"), false, false);
        assert_eq!(say.code, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
