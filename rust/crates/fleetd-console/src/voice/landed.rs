//! What landed, told as what was done and not as names of lanes.

use super::asked_time::{asked_time, AskedTime};
use super::call_record::now_epoch_ms;
use super::lookups::{ready_empty, ready_failure, READY, VoiceLookups};
use super::projects::{discover_projects, resolve_project_name, same_project, spoken_project_name, ProjectInfo};
use super::text::{clip_chars, single_line};
use fleetd_chat::store::ChatStore;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The newest landings of a span whose subjects are read to choose what is told.
const WEIGHED: usize = 1000;

/// What a landing does, to be heard: no lane name, no task number, nothing in brackets.
fn spoken_what(raw: &str) -> String {
    let (mut depth, mut out) = (0_usize, String::new());
    for c in raw.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let words: Vec<&str> = out.split_whitespace().filter(|w| !w.contains("lane/") && !w.starts_with("task/")).collect();
    let all = words.join(" ");
    // Its first sentence; of a long one the part up to a comma, else whole words.
    let first = all.split(". ").next().and_then(|s| s.split("; ").next()).unwrap_or_default();
    let mut said = String::new();
    for word in first.split(' ') {
        if said.len() + word.len() > 90 {
            said.truncate(said.rfind(", ").unwrap_or(said.len()));
            break;
        }
        said.push_str(word);
        said.push(' ');
    }
    said.trim_end_matches([' ', '.', ',', ':', ';']).to_owned()
}

/// The tasks he asked for, each with the gist of what he asked (`.state/his-asks.jsonl`; a later row of an ask wins).
pub(crate) fn his_asked(global: &Path) -> BTreeMap<String, String> {
    // fail-open-allow: with no record of his asks, the priority of a task alone says what is major
    let text = std::fs::read_to_string(global.join(crate::his_asks::FILE)).unwrap_or_default();
    let record = fleetd_infra::ownerwords::record_path(global, None, None);
    let Ok(gone) = fleetd_chat::owner_words_withdrawn(&record) else { return BTreeMap::new() };
    let rows: BTreeMap<String, Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|row| Some((row.get("id")?.as_str()?.to_owned(), row)))
        .collect();
    rows.values()
        .filter(|row| !crate::his_asks::withdrawn_row(row, &gone))
        .filter(|row| row.get("same").and_then(Value::as_str).unwrap_or("").is_empty())
        .filter_map(|row| Some((row.get("task")?.as_str()?.to_owned(), row.get("gist").and_then(Value::as_str).unwrap_or("").to_owned())))
        .collect()
}

/// A lane's name as words: no `lane/`, no numbers.
fn lane_words(branch: &str) -> String {
    let name = branch.rsplit('/').next().unwrap_or(branch);
    let words: Vec<&str> = name.split(['-', '_', '~']).filter(|w| *w != "task" && !w.chars().all(|c| c.is_ascii_digit())).collect();
    words.join(" ")
}

/// The task a lane or a subject names: `task/7`, `task-7`.
fn named_task(text: &str) -> Option<String> {
    ["task/", "task-"].iter().find_map(|head| {
        let number: String = text.split_once(head)?.1.chars().take_while(char::is_ascii_digit).collect();
        (!number.is_empty()).then(|| format!("task/{number}"))
    })
}

/// A thing that landed, to be heard.
struct Thing {
    at: u64,
    project: String,
    what: String,
    /// Whether its task has ended; None with no task.
    ended: Option<bool>,
}

/// What stands before a thing: "Finished: " or "Work went on at: " where a group begins.
fn group_head(before: Option<bool>, ended: Option<bool>) -> &'static str {
    match ended {
        _ if before == ended => "",
        Some(true) => "Finished: ",
        Some(false) => "Work went on at: ",
        None => "",
    }
}

/// A landing that changed only notes, by the paths on its record; where they are none or cut, by its subject.
fn only_notes(paths: &fleetd_land::kinds::Names, subject: &str) -> bool {
    if (1..8).contains(&paths.len()) {
        paths.iter().all(|p| p.ends_with(".md") || p.split('/').any(|d| matches!(d, "docs" | "journal" | "results")))
    } else {
        subject.starts_with("docs")
    }
}

/// Up to three of `lands` (newest first) as what they do: the title of the task a landing names (else what he asked for), else the subject of its commit.
fn things_landed(store: &ChatStore, lookups: &VoiceLookups, projects: &BTreeMap<String, ProjectInfo>, logs: &[String], lands: &[(u64, &str, &std::sync::Arc<fleetd_land::lands::Land>)], newest: bool) -> Vec<Thing> {
    let lands: Vec<_> = lands.iter().filter(|(.., l)| l.out.is_none()).take(WEIGHED).collect();
    let asked: Vec<_> = lands.iter().map(|(_, project, l)| (*project, &***l)).collect();
    let subjects = crate::veto::first_lines(store.fleet_global(), &asked);
    let lands: Vec<_> = lands.into_iter().map(|(at, project, l)| {
        let subject = subjects.get(crate::veto::tip_of(l)).map_or("", String::as_str);
        (at, project, subject, named_task(&l.branch).or_else(|| named_task(subject)), l)
    }).collect();
    let ids: Vec<String> = lands.iter().filter_map(|l| l.3.clone()).collect();
    let tasks = lookups.named.as_ref().and_then(|read| read(&ids).ok()).unwrap_or_default();
    let tasks: BTreeMap<&str, &Value> = tasks.iter().filter_map(|t| Some((t.get("id")?.as_str()?, t))).collect();
    let his = his_asked(store.fleet_global());
    let mut weighed: Vec<(u8, Thing)> = Vec::new();
    for (at, project, subject, id, land) in lands {
        let lower = subject.to_ascii_lowercase();
        if lower.starts_with("take out ") || lower.starts_with("revert") {
            continue;
        }
        let task = id.as_deref().and_then(|id| tasks.get(id).copied());
        let gist = id.as_deref().and_then(|id| his.get(id));
        // A dropped task is neither finished nor work that goes on; notes name no task.
        let row = task.and_then(Value::as_object);
        let done = row.is_some_and(|r| fleetd_tasks::record::state_word(r) == Some("done") || matches!(fleetd_tasks::record::s(r, "status"), "done" | "completed"));
        if (!done && row.is_some_and(fleetd_tasks::record::closed)) || (id.is_some() && only_notes(&land.paths, &lower)) {
            continue;
        }
        let title = task.and_then(|t| t.get("title")?.as_str()).map(spoken_what).filter(|t| !t.is_empty());
        let title = title.or_else(|| gist.map(|g| spoken_what(g)).filter(|g| !g.is_empty()));
        // A merge or a landing's own commit says nothing of what changed: the lane's name does.
        let unsaid = lower.starts_with("merge ") || lower.starts_with("land ");
        let (weight, what) = match title {
            Some(title) => match task.and_then(|t| t.get("priority")?.as_str()) {
                _ if gist.is_some() => (6, title),
                Some("P0") => (5, title),
                Some("P1") => (4, title),
                _ => (3, title),
            },
            None if unsaid => (1, lane_words(&land.branch)),
            None => {
                let clean_up = ["test", "chore", "docs", "refactor", "ci", "build", "style", "ledger"];
                let kind = lower.split(['(', ':', '!']).next().unwrap_or("");
                (u8::from(!clean_up.contains(&kind)), spoken_what(&crate::veto::plain_subject(subject)))
            }
        };
        if !what.is_empty() && !weighed.iter().any(|w| w.1.what == what) {
            let own = task.and_then(|t| t.get("project")?.as_str()).filter(|p| !p.is_empty());
            let own = own.map(|p| logs.iter().find(|log| same_project(projects, p, log)).map_or(p, String::as_str));
            let ended = (weight > 2).then_some(done);
            weighed.push((weight, Thing { at: *at, project: own.unwrap_or(project).to_owned(), what, ended }));
        }
    }
    if newest {
        return weighed.into_iter().map(|w| w.1).max_by_key(|t| t.at).into_iter().collect();
    }
    // Of one group, the major ones first and other projects before a second of one.
    let pick = |mut group: Vec<(u8, Thing)>, room: usize| -> Vec<Thing> {
        let least = match group.iter().map(|w| w.0).max() {
            Some(4..) => 4,
            Some(3) => 3,
            _ => 0,
        };
        group.retain(|w| w.0 >= least);
        group.sort_by_key(|(weight, thing)| std::cmp::Reverse((*weight, thing.at)));
        let mut seen = BTreeSet::new();
        let (mut told, rest): (Vec<_>, Vec<_>) = group.into_iter().partition(|(weight, t)| *weight > 0 && seen.insert(spoken_project_name(&t.project)));
        told.truncate(room);
        told.extend(rest.into_iter().take(room - told.len()));
        told.into_iter().map(|w| w.1).collect()
    };
    let (done, mut open): (Vec<_>, Vec<_>) = weighed.into_iter().partition(|w| w.1.ended == Some(true));
    // With a task to tell, a bare commit is none; with two finished, an open one only if he asked for it.
    if !done.is_empty() || open.iter().any(|w| w.1.ended.is_some()) {
        open.retain(|w| w.1.ended.is_some() && (done.len() < 2 || w.0 == 6));
    }
    let mut told = pick(done, 3 - usize::from(open.iter().any(|w| w.0 == 6)));
    let room = 3 - told.len();
    told.extend(pick(open, room));
    told
}

/// "3 had alpha" said as a sentence or two: the two busiest of more projects, all when he asks for counts.
fn spoken_by_project(by: &[(usize, String)], every: bool) -> String {
    let had: Vec<String> = by.iter().map(|(n, name)| format!("{name} had {n}")).collect();
    match had.as_slice() {
        [] | [_] => String::new(),
        [first, second] => format!(" {} and {second}.", capitalized(first)),
        [first @ .., last] if every => format!(" {} and {last}.", capitalized(&first.join(", "))),
        _ => format!(" The busiest were {} with {} and {} with {}.", by[0].1, by[0].0, by[1].1, by[1].0),
    }
}

fn capitalized(text: &str) -> String {
    let mut said = text.to_owned();
    if let Some(first) = said.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    said
}

/// The answer to "what landed" or a status over a span, said by code: what was done, then how many, with the span he asked about.
pub(crate) fn landed_answer(store: &ChatStore, lookups: &VoiceLookups, lead_seat: &str, asked: &str) -> Option<String> {
    let (ok, text, _) = look_landed(store, lookups, lead_seat, "all", &asked_time(store, asked, asked), true);
    (ok && !text.starts_with(READY)).then_some(text)
}

/// `spoken`: the answer as he hears it, else the lines the model tells it from.
pub(crate) fn look_landed(store: &ChatStore, lookups: &VoiceLookups, lead_seat: &str, raw_project: &str, time: &AskedTime, spoken: bool) -> (bool, String, String) {
    let projects_map = discover_projects(store, lead_seat);
    let target = match resolve_project_name(&projects_map, raw_project) {
        Ok(p) => p,
        Err(why) => return (false, ready_empty(&why), "lands".into()),
    };
    let all = match crate::engine_lands::read(store.fleet_global()) {
        Ok(all) => all,
        Err((_, why)) => {
            return (
                false,
                ready_failure(&format!("the landings ({})", clip_chars(&single_line(&why), 80))),
                "lands".into(),
            );
        }
    };
    let now_ms = now_epoch_ms();
    let logs: Vec<String> = all.iter().map(|p| p.name.clone()).collect();
    let filtered: Vec<_> = all
        .into_iter()
        .filter(|p| target.as_deref().is_none_or(|t| same_project(&projects_map, t, &p.name)))
        .collect();
    if filtered.is_empty() {
        // No log is no zero: a project that lands another way has none here.
        let what = target.as_deref().map(spoken_project_name).unwrap_or_else(|| "any project".to_owned());
        return (true, ready_empty(&format!("I have no landing log for {what}, so I cannot say what landed there.")), "lands".into());
    }
    // Who landed how much since then, the busiest first.
    let by_since = |since: u64| -> (usize, Vec<(usize, String)>) {
        let mut by: Vec<(usize, &str)> = filtered
            .iter()
            .map(|p| (p.said.landed.iter().filter(|l| l.at_ms >= since).count(), p.name.as_str()))
            .filter(|(n, _)| *n > 0)
            .collect();
        by.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        (by.iter().map(|(n, _)| *n).sum(), by.into_iter().map(|(n, name)| (n, spoken_project_name(name))).collect())
    };
    let count_since = |since: u64| -> String {
        let (total, by) = by_since(since);
        if total == 0 {
            return "0".to_owned();
        }
        let each: Vec<String> = by.iter().take(if time.every_project { by.len() } else { 2 }).map(|(n, name)| format!("{name} {n}")).collect();
        format!("{total} ({})", each.join(", "))
    };
    let mut newest: Vec<_> = filtered
        .iter()
        .flat_map(|p| p.said.landed.iter().map(move |l| (l.at_ms, p.name.as_str(), l)))
        .collect();
    newest.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
    let hours_ago = |hours: u64| now_ms.saturating_sub(hours * 3_600_000);
    // "when": the span as it is said after "landed".
    let (since, when) = match time.hours {
        Some(hours) => (hours_ago(hours.unsigned_abs()), format!("in {}", time.span)),
        // "today", "since 9 PM": of exactly that time. "right now" names none.
        None if time.named && time.span != "the last hours" => {
            let span = match time.span.as_ref() {
                "last night" => "since last night".to_owned(),
                "any day" => "in all".to_owned(),
                span if span.starts_with("the ") => format!("in {span}"),
                span => span.to_owned(),
            };
            (time.since.unsigned_abs() * 1000, span)
        }
        None => (hours_ago(24), "in the last 24 hours".to_owned()),
    };
    let unnamed = time.hours.is_none() && (!time.named || time.span == "the last hours");
    let counts = if unnamed {
        format!("Landed in the last hour: {}; in the last 24 hours: {}", count_since(hours_ago(1)), count_since(since))
    } else {
        format!("Landed {when}: {}", count_since(since))
    };
    // What was done comes before how much, and the voice says them in this order.
    let within = newest.partition_point(|(at, ..)| *at >= since);
    let things = things_landed(store, lookups, &projects_map, &logs, &newest[..within], false);
    // Nothing in the span: the last thing before it, with its day, so that it is not told as news.
    let before = if within == 0 { things_landed(store, lookups, &projects_map, &logs, &newest, false).into_iter().next() } else { None };
    let at_s = |at: u64| i64::try_from(at / 1000).unwrap_or_default();
    let latest = time.newest.then(|| things_landed(store, lookups, &projects_map, &logs, &newest, true).pop()).flatten();
    if let Some(t) = latest {
        let (when, project) = (time.told(at_s(t.at)), spoken_project_name(&t.project));
        let said = format!("The newest landing was on {when}: {}, in {project}.", t.what);
        return (true, if spoken { said } else { format!("{said} Say that one, with its time.\n{counts}") }, "lands".into());
    }
    if spoken {
        let one = |head: &str, t: &Thing| format!("{head}{}, in {}.", capitalized(&t.what), spoken_project_name(&t.project));
        let mut last = None;
        let mut said: Vec<String> = things.iter().map(|t| one(group_head(std::mem::replace(&mut last, t.ended), t.ended), t)).collect();
        let (total, by) = by_since(since);
        said.push(if total == 0 {
            format!("Nothing landed {when}.")
        } else {
            let head = capitalized(&when);
            let last_hour = if unnamed { by_since(hours_ago(1)).0 } else { 0 };
            let recent = if last_hour > 0 { format!(", {last_hour} of them in the last hour") } else { String::new() };
            let plural = if total == 1 { "" } else { "s" };
            format!("{head} {total} thing{plural} landed{recent}.{}", spoken_by_project(&by, time.every_project))
        });
        if let Some(t) = before {
            said.push(format!("The last one before that was on {}. {}", time.told(at_s(t.at)), one(group_head(None, t.ended), &t)));
        }
        return (true, said.join(" "), "lands".into());
    }
    let mut out = Vec::new();
    if !things.is_empty() {
        let mut last = None;
        let each: Vec<String> = things
            .iter()
            .map(|t| format!("{}{} ({})", group_head(std::mem::replace(&mut last, t.ended), t.ended), t.what, spoken_project_name(&t.project)))
            .collect();
        out.push(format!("Landed, the weightiest first, not by time: {}", each.join("; ")));
    }
    out.push(counts);
    if let Some(t) = before {
        out.push(format!("The last before that: {}{}{} ({})", time.before_row(Some(at_s(t.at))), group_head(None, t.ended), t.what, spoken_project_name(&t.project)));
    }
    (true, out.join("\n"), "lands".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::lookups::run_lookups_parallel;
    use crate::voice::parser::{LookCmd, LookKind};
    use serde_json::json;
    use std::sync::Arc;

    // danger: reached-people: the counts of a day were told to him as those of the twelve hours he asked about
    #[test]
    fn a_count_carries_the_hours_he_asked_for() {
        let root = std::env::temp_dir().join(format!("voice-look-hours-{}-{}", std::process::id(), now_epoch_ms()));
        std::fs::create_dir_all(root.join("land")).unwrap();
        let rows: String = [2, 13, 30].iter().enumerate().map(|(seq, hours)| {
            let landed = json!({"change": format!("lane/{seq}"), "author": "seat-a", "place": {"commit": "a".repeat(40), "tree": "d".repeat(40), "parent": "e".repeat(40)},
                "touched": {"paths": [], "parts": [], "dangers": []}, "asked_at_ms": 1});
            format!("{}\n", json!({"seq": seq + 1, "at_ms": now_epoch_ms() - hours * 3_600_000, "event": {"landed": landed}}))
        }).collect();
        std::fs::write(root.join("land/alpha.jsonl"), rows).unwrap();
        let store = ChatStore::new(root.join("chat"), &root);
        let counts = |asked: &str| look_landed(&store, &VoiceLookups::default(), "", "all", &AskedTime::of(&store, asked), false).1;
        for (asked, said) in [("over the last twelve hours", "12 hours: 1 ("), ("the past 48 hours", "48 hours: 3 ("), ("the last forty-eight hours", "48 hours: 3 ("), ("in half a day", "12 hours: 1 ("), ("what landed", "24 hours: 2 (")] {
            let text = counts(asked);
            assert!(text.contains(&format!("in the last {said}")), "{asked}: {text}");
        }
        assert!(!counts("over the last twelve hours").contains("24 hours"));
        for (asked, arg, said) in [("and then", "all 12h", "Landed in the last 12 hours: 1 ("), ("and today", "all 48h", "Landed today: "), ("in the last 48h", "12h", "Landed in the last 48 hours: 3 (")] {
            let got = run_lookups_parallel(&store, &VoiceLookups::default(), "", &[LookCmd { kind: LookKind::Landed, arg: arg.into() }], asked);
            assert!(got[0].ok && got[0].text.lines().any(|l| l.starts_with(said)), "{asked} / {arg}: {}", got[0].text);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: a report over half a day opened with counts and lane names, and no word of what was done
    #[test]
    fn a_report_tells_what_landed_before_it_counts_and_names_no_lane() {
        let root = std::env::temp_dir().join(format!("voice-look-things-{}-{}", std::process::id(), now_epoch_ms()));
        let subjects = [
            ("alpha", vec![("lane/task-7-kettle", "fix: k (task/7)"), ("lane/teapot", "feat(tea): the teapot pours without dripping"), ("lane/sweep", "chore: sweep the shed"), ("lane/task-8-door", "fix: d (task/8)"), ("lane/task-9-log", "docs: j (task/9)")]),
            ("beta", vec![("lane/gate", "fix(gate): the garden gate shuts by itself"), ("lane/gone", "take out lane/gate: seat-b said so")]),
            ("gamma", vec![("lane/brush", "docs: a note on brushes"), ("lane/rake", "feat: the rake stays sharp|Merge branch 'main' into lane/rake"), ("lane/old-mill", "land lane/old-mill")]),
        ];
        for (project, lands) in &subjects {
            let repo = root.join("land").join(project);
            std::fs::create_dir_all(&repo).unwrap();
            let git = |args: &[&str]| {
                let out = std::process::Command::new("git").arg("-C").arg(&repo).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
                assert!(out.status.success(), "git {args:?}");
                String::from_utf8(out.stdout).unwrap().trim().to_owned()
            };
            git(&["init", "-q"]);
            let rows: String = lands.iter().enumerate().map(|(seq, (change, subject))| {
                subject.split('|').for_each(|s| drop(git(&["commit", "-q", "--allow-empty", "-m", s])));
                let landed = json!({"change": change, "author": "seat-a", "place": {"commit": git(&["rev-parse", "HEAD"]), "tree": "d".repeat(40), "parent": "e".repeat(40)},
                    "touched": {"paths": [], "parts": [], "dangers": []}, "asked_at_ms": 1});
                format!("{}\n", json!({"seq": seq + 1, "at_ms": now_epoch_ms() - (100 - seq as u64) * 60_000, "event": {"landed": landed}}))
            }).collect();
            std::fs::write(root.join(format!("land/{project}.jsonl")), rows).unwrap();
        }
        // The project its agents belong to is said by the name it lands under: they have one lead.
        let led = json!({"team": {"v": 1, "members": [{"role": "lead", "seat": "seat-l", "family": "claude"}]}});
        std::fs::write(root.join("registry.json"), json!({"projects": {"zeta-hands": {}, "gamma": {}}}).to_string()).unwrap();
        std::fs::write(root.join("registry-authored.json"), json!({"projects": {"zeta-hands": led, "gamma": led}}).to_string()).unwrap();
        let store = ChatStore::new(root.join("chat"), &root);
        let lookups = VoiceLookups {
            named: Some(Arc::new(|_| Ok(vec![
                json!({"id": "task/7", "state": "open", "priority": "P0", "title": "The kettle stops itself (seen twice)"}),
                json!({"id": "task/8", "state": "done", "priority": "P1", "project": "zeta-hands", "title": "The door latches"}),
                json!({"id": "task/9", "state": "done", "priority": "P0", "title": "The journal is written"}),
            ]))),
            ..VoiceLookups::default()
        };
        let ask = |asked: &str| run_lookups_parallel(&store, &lookups, "", &[LookCmd { kind: LookKind::Landed, arg: "all".into() }], asked)[0].text.clone();
        let text = ask("a status of all projects over the last twelve hours");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, [
            // Changes with no task are only counted beside a task. Ended first, in its task's project; an open task is work that goes on; notes name no task.
            "Landed, the weightiest first, not by time: Finished: The door latches (gamma); Work went on at: The kettle stops itself (alpha)",
            "Landed in the last 12 hours: 10 (alpha 5, gamma 3)",
        ]);
        let newest = || run_lookups_parallel(&store, &lookups, "", &[LookCmd { kind: LookKind::Landed, arg: "gamma".into() }], "what is the last thing that landed in gamma?")[0].text.clone();
        let (by_name, _) = (newest(), std::fs::write(root.join("land/gamma.jsonl"), std::fs::read_to_string(root.join("land/gamma.jsonl")).unwrap().lines().take(2).map(|l| format!("{l}\n")).collect::<String>()).unwrap());
        assert!(by_name.contains("old mill"), "a landing by a landing's own commit is its lane: {by_name}");
        let by_subject = newest();
        assert!(by_subject.contains("the rake stays sharp"), "a lane that ends in a merge of main is its own newest work: {by_subject}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
