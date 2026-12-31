//! `fleet-land`'s command line: the usage words and the dispatch of each verb.

use super::next;
use fleetd_land::desk;
use fleetd_land::engine;
use fleetd_land::kinds::Fault;
use fleetd_land::heads;
use fleetd_land::words;
use std::path::Path;
use std::path::PathBuf;
use super::stand::*;

pub(super) const USAGE: &str = "usage: fleet-land [--home DIR] run|stop|heads|round PROJECT
       fleet-land [--home DIR] enter PROJECT [DIR]
       fleet-land [--home DIR] undo PROJECT CHANGE|SHA [--read-first] WHY... [--preview]
       fleet-land [--home DIR] giveup PROJECT LANE WHY...
       fleet-land [--home DIR] read PROJECT SHA [WHY...] [--area FOLDER] [--hand]
       fleet-land [--home DIR] judge PROJECT CHANGE|SHA right|wrong WHY...
       fleet-land merge REPO.json TIP
       fleet-land --version
       fleet-land [--home DIR] unread PROJECT [--line | next | clean CHANGE | fix CHANGE COMMIT WHY...]
fleet land enter, undo, read and unread prove the key of the one who asks: use them. The same words here are the way out while the front is down; they carry the name of this shell, which nothing proves, and the log says so.
run stands in the foreground and lands what enter hands it, tests behind it and takes red changes out; ctrl-c or stop ends it. It needs no file: the project is its row of land.next.projects, else what fleet projects add wrote. What differs from that or from the numbers it prints stands in _global/land/PROJECT.json under the fleet home, or under DIR for a private copy.
judge says whether the change that a red test found was the right one: so many right ones in a row, and red tests take changes out by themselves; a wrong one ends that.
unread lists what is on main owed a reading: the first rank to zero, and a sample of the day's other landings; next gives you one and keeps it for you a while; clean and fix say what you saw. A finding is a commit of your own.";

pub fn cli(args: &[String]) -> i32 {
    let mut words: Vec<&str> = args.iter().map(String::as_str).collect();
    let named = if words.first() == Some(&"--home") { words.drain(..2.min(words.len())).nth(1).map(PathBuf::from) } else { None };
    let home = || named.clone().map_or_else(home, Ok);
    let got = match words.as_slice() {
        ["run", name] => home().and_then(|h| run(&h, name)).map(|()| Said { done: true, lines: vec!["ended".into()] }),
        ["enter", name] => home().and_then(|h| enter(&h, name, Path::new("."))),
        ["enter", name, dir] => home().and_then(|h| enter(&h, name, Path::new(dir))),
        ["undo", name, "--withdraw", change] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Withdraw { project: (*name).into(), name: (*change).into(), by: seat(&h) }), PATIENCE)),
        ["giveup", name, lane, why @ ..] if reason(why).is_some() => home().and_then(|h| {
            let ask = Asks::GiveUp { project: (*name).into(), lane: (*lane).into(), by: seat(&h), why: reason(why).unwrap_or_default(), is_lead: false };
            order(&h, name, &Paper::Hand(ask), PATIENCE)
        }),
        ["undo", name, said @ ..] => match plain_undo(said).as_ref().and_then(|(words, preview, rf)| Some((words.split_first()?, *preview, *rf))) {
            Some(((change, _), true, false)) => home().and_then(|h| preview(&h, &kept(&h, name)?.project, change)).map(|lines| Said { done: true, lines }),
            Some(((change, why), false, read_first)) if !why.is_empty() => home().and_then(|h| {
                let ask = Asks::undo(desk::Undo { project: (*name).into(), name: (*change).into(), by: seat(&h), why: why.join(" "), owner: false, asker: false }, read_first);
                order(&h, name, &Paper::Hand(ask), PATIENCE)
            }),
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        },
        ["read", name, tip] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Read { project: (*name).into(), tip: (*tip).into(), by: seat(&h), said: None, why: None }), PATIENCE)),
        ["read", name, tip, "--hand"] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Hand { project: (*name).into(), tip: (*tip).into(), by: seat(&h) }), PATIENCE)),
        ["judge", name, change, word @ ("right" | "wrong"), why @ ..] if reason(why).is_some() => home().and_then(|h| {
            let ask = Asks::Judge { project: (*name).into(), name: (*change).into(), by: seat(&h), right: *word == "right", why: reason(why).unwrap_or_default() };
            order(&h, name, &Paper::Hand(ask), PATIENCE)
        }),
        ["read", name, commit, "--area", area] => home().and_then(|h| {
            let ask = Asks::Reread { project: (*name).into(), area: (*area).into(), commit: (*commit).into(), by: seat(&h) };
            order(&h, name, &Paper::Hand(ask), PATIENCE)
        }),
        ["read", name, tip, why @ ..] if !why.iter().any(|word| word.starts_with("--")) => home().and_then(|h| {
            let why = why.join(" ");
            let why = why.chars().any(char::is_alphanumeric).then_some(why);
            order(&h, name, &Paper::Hand(Asks::Read { project: (*name).into(), tip: (*tip).into(), by: seat(&h), said: None, why }), PATIENCE)
        }),
        ["stop", name] => home().and_then(|h| stop(&h, name)),
        ["round", name] => home().and_then(|h| order(&h, name, &Paper::Hand(Asks::Round { project: (*name).into(), by: seat(&h) }), PATIENCE)),
        ["--version"] => Ok(Said { done: true, lines: vec![format!("fleet-land {}", engine::built_from())] }),
        // A rehearsal: it moves nothing.
        ["merge", repo, tip] => fleetd_land::enter_merge::say(Path::new(repo), tip).map(|lines| Said { done: true, lines }),
        ["heads", name] => home().and_then(|h| next::page(&settings(&h), &heads::of(&h.join(desk::DIR), name))).map(|lines| Said { done: true, lines }),
        ["unread", name, rest @ ..] => home().and_then(|h| unread(&h, name, &seat(&h), rest, &|ask| order(&h, name, &Paper::Hand(ask), PATIENCE))),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match got {
        Ok(said) => {
            said.lines.iter().for_each(|l| println!("{l}"));
            i32::from(!said.done)
        }
        Err(Fault(why)) => {
            eprintln!("fleet-land: {why}");
            words::exit_code(&why)
        }
    }
}
