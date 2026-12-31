//! `fleet land where SHA|LANE...`: whether a change is on main and live, one line each. Reads only.

use super::kept_main;
use fleetd_infra::duty::CliAnswer;
use fleetd_land::{desk::{self, branch_of, log_of, store_of, DIR}, heads, kinds::{ChangeId, Landed}, log::{Entry, Event}, seams::Time};
use fleetd_release::release_follower;
use fleetd_tasks::{fabd_follows, live_estate_root, live_release_commit};
use std::{collections::BTreeMap, path::Path, sync::mpsc, time::{Duration, Instant}};

/// What one ask may take in all: the client waits 30 s.
const ASK: Duration = Duration::from_secs(8);

const USAGE: &str = "usage: fleet land where SHA|LANE [SHA|LANE...]\nOne line each: landed as what and when, on main or taken out by what, live since when in which version, on trial since when in which version, or waiting, the tests behind it. Exit 0 all on main, 3 one not yet, 4 one taken out. Reads only, from any folder.";

/// After "handed in, not landed", what the log and the engine say of that very ask, in the order the brief names:
/// (1) a refusal of it — a `Refused` row after the ask — then ", refused: " and the refusal's first line; the last ask
///   of this tip is the newest row whose tip is `full`, so the first row after it is the answer to this very ask;
/// (2) else what the engine says it stands at, the words `fleet land heads` gives, from the one source, "waits up to ...";
/// (3) neither: nothing new, and today's words stand.
fn stands_at(home: &Path, name: &str, rows: &[Entry], full: &str) -> String {
    // The last ask of this very tip: its change and asked_at_ms are what a refusal of it must carry.
    let Some(Event::Asked(c)) = rows.iter().rev().find_map(|e| match &e.event { Event::Asked(c) if c.tip.as_str() == full => Some(&e.event), _ => None }) else { return String::new() };
    let log = log_of(home, name);
    // (1) A refusal of this very ask: the first `Refused` row after the last ask of this tip that carries THIS change's
    // id, read from the rows this function already has. Another change's refusal (a later lane's) stands after the ask
    // but is not this one's answer. A re-enter of the lane is a newer question about a different tip, so the scan stops
    // at the next ask of THIS change: the old ask's refusal window closes there.
    let last_ask = rows.iter().rposition(|e| matches!(&e.event, Event::Asked(c) if c.tip.as_str() == full));
    if let Some(ask) = last_ask {
        let seq = rows[ask].seq;
        // Scan forward from this tip's ask, but STOP at the next ask of THIS change: a re-enter of the lane is a
        // newer question about a different tip, and the old ask's refusal window closes there. A refusal of another
        // change, or of this change before the re-enter, is this ask's answer; one after the re-enter is the new tip's.
        let mut found = None;
        for e in rows.iter().filter(|e| e.seq > seq) {
            match &e.event {
                Event::Asked(c2) if c2.id == c.id => break,
                Event::Refused { change, why, .. } if change == &c.id => { found = Some(why.clone()); break; }
                _ => {}
            }
        }
        if let Some(why) = found {
            return format!(", refused: {}", fleetd_land::engine::describe_refusal(&why).lines().next().unwrap_or_default());
        }
    }
    // (2) What the engine says it stands at: the words heads gives, from the same source.
    desk::waits_word(&desk::waits_on(&log), &c.id.0, fleetd_land::seams::Wall.now_ms()).map_or(String::new(), |w| format!(" {w}"))
}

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
        let handed = kept_main::find(home, word);
        let found = logs.iter().find_map(|(_, name)| {
            let rows = read.entry(name).or_insert_with(|| heads::landings_shared(&log_of(home, name)).unwrap_or_else(|e| {
                unread = format!("; not read: {}", e.0);
                std::sync::Arc::default()
            }));
            // A lane that was handed to people last is on main by their hand, and no log of ours says so.
            let ours = |h: &kept_main::Handed| !rows.iter().rev().take_while(|e| e.at_ms > h.at_ms).any(|e| match &e.event {
                Event::Asked(c) => c.tip == h.tip || branch_of(&c.id) == h.branch,
                Event::Landed(l) => branch_of(&l.change) == h.branch,
                _ => false,
            });
            match &handed {
                Some((of, h)) if of == name && ours(h) => Some(kept_main::say_where(h)),
                _ => one(home, name, rows, word, until),
            }
        });
        // A project where nothing landed yet has no log at all.
        let found = found.or_else(|| handed.as_ref().map(|(_, h)| kept_main::say_where(h)));
        let (code, line) = found.unwrap_or_else(|| (3, format!("not on main: no landing knows a commit or lane of this name{unread}")));
        lines.push(format!("{word}: {line}"));
        rc = rc.max(code);
    }
    CliAnswer::out(rc, lines)
}

/// The exit code and line for `word` in one project's log; None: this project does not know it.
fn one(home: &Path, name: &str, rows: &[Entry], word: &str, until: Instant) -> Option<(i32, String)> {
    let store = store_of(home, name);
    let bound = Duration::from_secs(10);
    let ask = |args: &[&str]| super::git::run(&store, args, bound, &[]);
    let under = |a: &str, b: &str| super::git::ancestor(&store, a, b, bound, &[]);
    let under_real = |a: &str, b: &str| super::git::ancestor(&store, a, b, bound, &[("GIT_NO_REPLACE_OBJECTS", "1")]);
    // A word with its number means that one hand-in; without one, the branch.
    let lane = |id: &ChangeId| {
        let id = if word.contains('~') { id.0.as_str() } else { branch_of(id) };
        id == word || id.ends_with(&format!("/{word}"))
    };
    let hex = word.len() >= 7 && word.bytes().all(|b| b.is_ascii_hexdigit());
    // A lane stands for the newest commit it handed in or landed.
    let tip = if hex { word.to_owned() } else { rows.iter().rev().find_map(|e| match &e.event {
        Event::Asked(c) if lane(&c.id) => Some(c.tip.as_str().to_owned()),
        Event::Landed(l) if l.undoes.is_none() && lane(&l.change) => Some(l.place.commit.as_str().to_owned()),
        _ => None,
    })? };
    let seen = ask(&["rev-parse", "--verify", "--quiet", &format!("{tip}^{{commit}}")]);
    let full = seen.out.trim();
    if !seen.ok() { return None; }
    let landings: Vec<(usize, u64, &Landed)> = rows.iter().enumerate().filter_map(|(at, e)| match &e.event { Event::Landed(l) => Some((at, e.at_ms, l)), _ => None }).collect();
    let newest = landings.last()?.2.place.commit.as_str();
    let trunk = "refs/remotes/origin/main";
    // A copy that has not fetched its own landing yet: the newest landing is main then.
    let unknown = |ran: super::git::Ran| Some((3, format!("UNKNOWN: ancestry did not read: {}", ran.said(256))));
    let main = match under(newest, trunk) {
        Ok(true) => trunk,
        Ok(false) => newest,
        Err(_) if ask(&["rev-parse", "--verify", "--quiet", trunk]).code == 1 => newest,
        Err(ran) => return unknown(ran),
    };
    let on_main = match under(full, main) { Ok(held) => held, Err(ran) => return unknown(ran) };
    // Handed in when main had all of it already: the engine names the landing that brought it, and that one answers.
    let through = rows.iter().rev().find_map(|e| match &e.event { Event::Asked(c) if c.tip.as_str() == full => Some(c.through.as_ref()), _ => None }).flatten();
    let landing = if let Some(found) = through.and_then(|t| landings.iter().rev().find(|(.., l)| l.place.commit == t.commit)) {
        found
    } else if on_main {
        let after = ask(&["rev-list", "--topo-order", "--reverse", "--ancestry-path", &format!("{full}..{main}")]).out;
        let brought = std::iter::once(full).chain(after.lines()).find_map(|c| landings.iter().find(|(.., l)| l.place.commit.as_str() == c));
        // One whose parent has the commit already did not bring it: the commit is older than this log.
        let earlier = || Some((0, "on main, landed before the landing log begins".into()));
        let Some(found) = brought else { return earlier() };
        if found.2.place.commit.as_str() != full {
            match under(full, found.2.place.parent.as_str()) {
                Ok(true) => return earlier(),
                Ok(false) => {}
                Err(ran) => return unknown(ran),
            }
        }
        let real = match under_real(full, main) { Ok(held) => held, Err(ran) => return unknown(ran) };
        if !real {
            if let Some(c) = rows[..found.0].iter().rev().find_map(|e| match &e.event {
                Event::Asked(c) if c.tip.as_str() == full => Some(c),
                _ => None,
            }) {
                let l = found.2;
                if l.change != c.id || l.asked_at_ms != c.asked_at_ms {
                    return Some((3, format!("not on main: handed in, not landed{}", stands_at(home, name, rows, full))));
                }
            }
        }
        found
    } else {
        let last_ask = rows.iter().rposition(|e| matches!(&e.event, Event::Asked(c) if c.tip.as_str() == full));
        let Some(found) = last_ask.and_then(|ask| match &rows[ask].event {
            Event::Asked(c) => landings.iter().rev().find(|(pos, .., l)| *pos > ask && l.change == c.id && l.asked_at_ms == c.asked_at_ms),
            _ => None,
        }) else {
            return Some((3, format!("not on main: {}", if last_ask.is_some() { format!("handed in, not landed{}", stands_at(home, name, rows, full)) } else { "never handed in".into() })));
        };
        found
    };
    let &(at, at_ms, l) = landing;
    let commit = l.place.commit.as_str();
    let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let ago = |s: u64| match now_s.saturating_sub(s) / 60 { m if m < 120 => format!("{m} min ago"), m => format!("{} h ago", m / 60) };
    let zone = fleetd_infra::time::Zone::local();
    let clock = |s: u64| format!("{} {}", zone.clock_12h(s as i64), zone.abbr_at(s as i64));
    let landed = format!("landed as {} ({}) {}", &commit[..12], l.change.0, ago(at_ms / 1000));
    let global = home.join("_global");
    let version = live_release_commit(&global);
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
    let back = match newest {
        Some(true) => after.iter().rev().find_map(|e| match &e.event {
            Event::Landed(l2) if l2.change == l.change && l2.undoes.is_none() => Some((l2.place.commit.as_str(), l2, e.at_ms)),
            _ => None,
        }),
        _ => None,
    };
    let (run_commit, run_landed) = match back {
        Some((c, l2, at_ms2)) => (c, format!("landed again as {} ({}) {}", &c[..12], l2.change.0, ago(at_ms2 / 1000))),
        None => (commit, landed.clone()),
    };
    // None: this project has no versions here.
    let live = version.as_deref().and_then(|v| match under(run_commit, v) {
        Ok(true) => {
            let since = live_estate_root(&global).and_then(|root| {
                let state: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("follow-state.json")).ok()?).ok()?; // fail-open-allow: with no record it is said as live, without a time
                state["landed_to_live"][run_commit][1].as_f64()
            });
            let said = since.map_or_else(|| format!("live in {}", &v[..12]), |s| format!("live since {} in {}", clock(s as u64), &v[..12]));
            Some((true, fabd_follows(&global, &store, run_commit).map_or(said.clone(), |fabd| format!("{said}, {fabd}"))))
        }
        Ok(false) => {
            // The follower holds one release on trial (`release_follower::on_trial`): the front runs `to` since `at`, and
            // live moves to it when it passed. A commit that release holds is on trial, not in no version yet; one it does
            // not hold stays a no. A record that stands but does not read, or an ancestry git will not answer, says UNKNOWN
            // rather than a no. No record at all, and the `null` a finished flip leaves, are the ordinary state: a no.
            let root = live_estate_root(&global);
            let held = root.as_deref().and_then(release_follower::on_trial);
            let unread = match root.as_deref().map(|r| r.join("follow-activation.json")) {
                Some(path) => match fleetd_infra::fs::read_regular(&path) {
                    Ok(raw) => !serde_json::from_slice::<serde_json::Value>(&raw).is_ok_and(|v| v.is_object() || v.is_null()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(_) => true,
                },
                None => false,
            };
            let said = match held {
                Some((_, to, at)) => match under(run_commit, &to) {
                    // `to` is read from a record on disk, so a short one is said as it stands, never sliced past its end.
                    Ok(true) => format!("on trial since {} in {}", clock(at), to.get(..12).unwrap_or(&to)),
                    Ok(false) => "waiting: in no version yet".into(),
                    // The trial is not a newer version than one that runs: two releases hold it, and which says so is not read here.
                    _ => "on trial: UNKNOWN".into(),
                },
                None if unread => "on trial: UNKNOWN".into(),
                _ => "waiting: in no version yet".into(),
            };
            Some((false, said))
        }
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
        let has = live.is_some_and(|(has, _)| has) && version.is_some_and(|v| matches!(under(by.as_str(), &v), Ok(false)));
        let still = if has { "; the live version still has it" } else { "" };
        return Some((4, format!("taken out of main by {} {} ({because}); it was {landed}{still}", &by.as_str()[..12], ago(out_ms / 1000))));
    }
    let taken_back = match back {
        Some((c, _, at_ms2)) => after.iter().rev().find_map(|e| match &e.event {
            Event::TakenOut { change, commit, .. } if *change == l.change => {
                // The take-out's own commit and wall clock, then the landing that brought it back: both named, in the
                // brief's words. The take-out's commit (`commit`) is the undo that took it out; the landing's commit
                // (`c`) is the one that put it back on main.
                Some(format!("taken out by {} {}, on main again as {} {}", &commit.as_str()[..12], clock(e.at_ms / 1000), &c[..12], clock(at_ms2 / 1000)))
            }
            _ => None,
        }),
        None => None,
    };
    let engine = back.map(|(_, l2, _)| engine_holds(&global, &store, &l2.touched.paths, run_commit, bound)).flatten()
        .or_else(|| engine_holds(&global, &store, &l.touched.paths, run_commit, bound));
    let engine = engine.map_or_else(String::new, |s| format!(", {s}"));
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
    // A change taken out and landed again says both, in the brief's words: the take-out, then "on main again as <sha>
    // <clock>", then the live or waiting words. One never taken out says the landing alone, as today.
    let head = match taken_back {
        Some(said) => format!("{said}{live}{engine}"),
        None => format!("{run_landed}, on main{live}{engine}"),
    };
    Some((0, format!("{head}; tests behind it: {tests}")))
}

const ENGINE_PATHS: [&str; 2] = ["rust/crates/fleetd-land/", "rust/crates/fleetd-gates/src/land/"];

/// Whether the landing engine of its own sha runs a landed change that lies under the engine's own code.
///
/// `None` when the change touches none of the engine's paths, or when there is no program folder here (another computer, a
/// fresh install): no clause. Otherwise one clause after the live or waiting words, by `under(commit, sha)` — whether the
/// landing commit is an ancestor of the engine's sha, so the engine was built from code that already holds the change:
/// - true: "the landing engine runs it";
/// - false: "the landing engine does not run it yet (it runs <12 of engine_sha>)";
/// - an ancestry git will not answer, or a sha that is not 40 hex: "the landing engine: UNKNOWN".
///
/// The engine is a program of its own (`land-engine@NAME`, `_global/land/program/current/fleet-land`), built by hand from a
/// commit that stands in the file `sha` beside it. A release that holds the change is not the engine holding it. No process
/// per word: one ancestor question, in the landing's own store.
fn engine_holds(global: &Path, store: &Path, paths: &fleetd_land::kinds::Names, commit: &str, bound: Duration) -> Option<String> {
    let is_engine = paths.iter().any(|p| ENGINE_PATHS.iter().any(|pre| p.starts_with(pre)) && !p.contains("/tests/"));
    if !is_engine {
        return None;
    }
    // The engine of its own sha: `_global/land/program/current/sha`, a file of 40 lower hex digits. A file that is not there
    // (another computer, a fresh install) names no engine: no clause.
    let sha = match fleetd_infra::fs::read_regular(&global.join("land").join("program").join("current").join("sha")) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some("the landing engine: UNKNOWN".into()),
    };
    if !fleetd_infra::crypto::is_lower_hex(&sha, 40) {
        return Some("the landing engine: UNKNOWN".into());
    }
    // The engine runs the change when the change is an ancestor of the engine's sha: the engine was built from a commit
    // that already holds it. A sha older than the change, or on another line of descent, does not run it yet.
    match super::git::ancestor(store, commit, &sha, bound, &[]) {
        Ok(true) => Some("the landing engine runs it".into()),
        Ok(false) => Some(format!("the landing engine does not run it yet (it runs {})", &sha[..12])),
        Err(_) => Some("the landing engine: UNKNOWN".into()),
    }
}
