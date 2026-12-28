//! `fleet land where SHA|LANE...`: whether a change is on main and live, one line each. Reads only.

use fleetd_infra::duty::CliAnswer;
use fleetd_land::{desk::{branch_of, log_of, store_of, DIR}, heads, kinds::Landed, log::{Entry, Event}};
use fleetd_tasks::{fabd_follows, live_estate_root, live_release_commit};
use std::{collections::BTreeMap, path::Path, sync::mpsc, time::{Duration, Instant}};

/// What one ask may take in all: the client waits 30 s.
const ASK: Duration = Duration::from_secs(8);

const USAGE: &str = "usage: fleet land where SHA|LANE [SHA|LANE...]\nOne line each: landed as what and when, on main or taken out by what, live since when or in no version yet, the tests behind it. Exit 0 all on main, 3 one not yet, 4 one taken out. Reads only, from any folder.";

pub(super) fn say(home: &Path, asked: &[String]) -> CliAnswer {
    if asked.is_empty() || asked.iter().any(|w| w.starts_with('-')) {
        return CliAnswer::out(2 * i32::from(!fleetd_infra::argv::asks_help(asked)), vec![USAGE.into()]);
    }
    // The biggest log first: it is the one most asks are about.
    let mut logs: Vec<(u64, String)> = std::fs::read_dir(home.join(DIR)).into_iter().flatten().flatten().filter_map(|f| {
        let name = f.file_name().into_string().ok()?.strip_suffix(".jsonl").filter(|n| !n.contains('.'))?.to_owned();
        Some((f.metadata().ok()?.len(), name))
    }).collect();
    logs.sort_by(|a, b| b.cmp(a));
    let (mut lines, mut rc, until) = (Vec::new(), 0, Instant::now() + ASK);
    let (mut read, mut unread) = (BTreeMap::new(), String::new());
    for word in asked {
        let found = logs.iter().find_map(|(_, name)| {
            let rows = read.entry(name).or_insert_with(|| heads::landings(&log_of(home, name)).unwrap_or_else(|e| {
                unread = format!("; not read: {}", e.0);
                Vec::new()
            }));
            one(home, name, rows, word, until)
        });
        let (code, line) = found.unwrap_or_else(|| (3, format!("not on main: no landing knows a commit or lane of this name{unread}")));
        lines.push(format!("{word}: {line}"));
        rc = rc.max(code);
    }
    CliAnswer::out(rc, lines)
}

/// The exit code and line for `word` in one project's log; None: this project does not know it.
fn one(home: &Path, name: &str, rows: &[Entry], word: &str, until: Instant) -> Option<(i32, String)> {
    let store = store_of(home, name);
    let ask = |args: &[&str]| super::git::run(&store, args, Duration::from_secs(10), &[]);
    let under = |a: &str, b: &str| ask(&["merge-base", "--is-ancestor", a, b]).code;
    let lane = |id: &str| id == word || id.ends_with(&format!("/{word}"));
    let hex = word.len() >= 7 && word.bytes().all(|b| b.is_ascii_hexdigit());
    // A lane stands for the newest commit it handed in or landed.
    let tip = if hex { word.to_owned() } else { rows.iter().rev().find_map(|e| match &e.event {
        Event::Asked(c) if lane(branch_of(&c.id)) => Some(c.tip.as_str().to_owned()),
        Event::Landed(l) if l.undoes.is_none() && lane(branch_of(&l.change)) => Some(l.place.commit.as_str().to_owned()),
        _ => None,
    })? };
    let seen = ask(&["rev-parse", "--verify", "--quiet", &format!("{tip}^{{commit}}")]);
    let full = seen.out.trim();
    if !seen.ok() { return None; }
    let landings: Vec<(usize, u64, &Landed)> = rows.iter().enumerate().filter_map(|(at, e)| match &e.event { Event::Landed(l) => Some((at, e.at_ms, l)), _ => None }).collect();
    let newest = landings.last()?.2.place.commit.as_str();
    let trunk = "refs/remotes/origin/main";
    // A copy that has not fetched its own landing yet: the newest landing is main then.
    let main = if under(newest, trunk) == 0 { trunk } else { newest };
    let landing = if under(full, main) == 0 {
        let after = ask(&["rev-list", "--topo-order", "--reverse", "--ancestry-path", &format!("{full}..{main}")]).out;
        let brought = std::iter::once(full).chain(after.lines()).find_map(|c| landings.iter().find(|(.., l)| l.place.commit.as_str() == c));
        // One whose parent has the commit already did not bring it: the commit is older than this log.
        let Some(found) = brought.filter(|(.., l)| l.place.commit.as_str() == full || under(full, l.place.parent.as_str()) != 0) else {
            return Some((0, "on main, landed before the landing log begins".into()));
        };
        found
    } else {
        // A project that squashes: the handed-in commit is not on main, its change is.
        let id = rows.iter().rev().find_map(|e| match &e.event { Event::Asked(c) if c.tip.as_str() == full => Some(&c.id), _ => None });
        let Some(found) = id.and_then(|id| landings.iter().rev().find(|(.., l)| l.change == *id)) else {
            return Some((3, format!("not on main: {}", if id.is_some() { "handed in, not landed" } else { "never handed in" })));
        };
        found
    };
    let &(at, at_ms, l) = landing;
    let commit = l.place.commit.as_str();
    let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let ago = |s: u64| match now_s.saturating_sub(s) / 60 { m if m < 120 => format!("{m} min ago"), m => format!("{} h ago", m / 60) };
    let landed = format!("landed as {} ({}) {}", &commit[..12], l.change.0, ago(at_ms / 1000));
    let global = home.join("_global");
    let version = live_release_commit(&global);
    // None: this project has no versions here.
    let live = version.as_deref().and_then(|v| match under(commit, v) {
        0 => {
            let since = live_estate_root(&global).and_then(|root| {
                let state: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("follow-state.json")).ok()?).ok()?; // fail-open-allow: with no record it is said as live, without a time
                state["landed_to_live"][commit][1].as_f64()
            });
            let said = since.map_or_else(|| "live".into(), |s| format!("live since {}", ago(s as u64)));
            Some((true, fabd_follows(&global, &store, commit).map_or(said.clone(), |fabd| format!("{said}, {fabd}"))))
        }
        1 => Some((false, "in no version yet".into())),
        _ => None,
    });
    // The newest row for the change after this landing decides, as the engine's own follow reads it (fleetd-land bad.rs
    // `goes`): a landing after a take-out brings the change back, and a take-out after a landing takes it out. Scan after
    // the landing at `at`, not from it: the landing itself is not a row that brings the change back. An undo-landing
    // (undoes) is the take-out's own row, not a landing that brings it back, so it does not decide.
    let after = rows.get(at + 1..).unwrap_or_default();
    let newest = after.iter().rev().find_map(|e| match &e.event {
        Event::Landed(l2) if l2.change == l.change && l2.undoes.is_none() => Some(true),
        Event::TakenOut { change, .. } if *change == l.change && l.undoes.is_none() => Some(false),
        _ => None,
    });
    let out = match newest {
        Some(false) => after.iter().rev().find_map(|e| match &e.event {
            Event::TakenOut { change, commit, because, .. } if *change == l.change && l.undoes.is_none() => Some((commit, because, e.at_ms)),
            _ => None,
        }),
        _ => None,
    };
    if let Some((by, because, out_ms)) = out {
        let has = live.is_some_and(|(has, _)| has) && version.is_some_and(|v| under(by.as_str(), &v) == 1);
        let still = if has { "; the live version still has it" } else { "" };
        return Some((4, format!("taken out of main by {} {} ({because}); it was {landed}{still}", &by.as_str()[..12], ago(out_ms / 1000))));
    }
    let (send, got) = mpsc::channel();
    let log = log_of(home, name);
    let since: Vec<_> = rows[at..].iter().filter_map(|e| match &e.event { Event::Landed(l) => Some(l.place.commit.clone()), _ => None }).collect();
    // The first fold after a new version may outlast the client: it goes on by itself, and the next ask finds it done.
    std::thread::spawn(move || send.send(heads::behind(&log, &since)));
    let tests = match got.recv_timeout(until.saturating_duration_since(Instant::now())) {
        Ok(Ok((reds, judged))) => {
            let mine: Vec<String> = reds.iter().filter(|r| r.suspects.contains(&l.change)).map(|r| r.test.to_string()).collect();
            match (mine.is_empty(), judged, reds.len()) {
                (false, ..) => format!("red: {}", mine.join(", ")),
                (_, false, _) => "running".into(),
                (_, _, 0) => "green so far".into(),
                (_, _, n) => format!("no red is laid to it ({n} red on main)"),
            }
        }
        Ok(Err(e)) => format!("not read: {}", e.0),
        Err(_) => "not read yet, ask again in a minute".into(),
    };
    let live = live.map_or_else(String::new, |(_, said)| format!(", {said}"));
    Some((0, format!("{landed}, on main{live}; tests behind it: {tests}")))
}
