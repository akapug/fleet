//! Counted from the landing log ([`crate::engine_lands::read`], which resumes at its cursor) and the release record
//! (the running version, and [`fleetd_infra::release_flips`] for when versions started). Each project is cut by
//! itself; a page of several projects adds the cuts.

use crate::engine_lands::{self, Project};
use fleetd_infra::filecache::FileStamp;
use fleetd_land::{lands::Land, off};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};

const DAY_MS: u64 = 86_400_000;
/// How many of a line's changes a press lists.
const NEWEST: usize = 5;

/// The switches the page speaks of: the number's name in [`off::NUMBERS`], the line it belongs to, and what it does in
/// plain words. `rooms.follow` (how many check rooms are asked at once) is left out: no reader could care.
const SWITCHES: [(&str, &str, &str); 6] = [
    ("door.together", "checked", "Changes that wait are checked together, one type check for all of them"),
    ("door.checks_at_once", "checked", "Only so many type checks run at once, and the rest take their turn"),
    ("rooms.prewarm", "checked", "Idle check rooms are made ready ahead of time"),
    ("rooms.idle_ms", "checked", "A check room with nothing to do is closed, to free its machine"),
    ("behind.apart_ms", "tests", "Full test rounds on main are kept some time apart"),
    ("behind.whole_ms", "tests", "A passed test is left alone for a while when its own code did not change"),
];

/// Which of [`SWITCHES`] one project has on: its settings file, read once per stamp. None: it has no file.
fn switches(global: &Path, project: &str) -> Option<Vec<&'static str>> {
    type Held = BTreeMap<std::path::PathBuf, (FileStamp, Vec<&'static str>)>;
    static HELD: OnceLock<Mutex<Held>> = OnceLock::new();
    let path = global.join(fleetd_land::lands::FOLDER).join(format!("{project}.json"));
    let stamp = FileStamp::of_file(&path)?;
    let mut held = HELD.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, on)) = held.get(&path).filter(|(s, _)| *s == stamp) {
        return Some(on.clone());
    }
    let doc: Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&path).ok()?).ok()?; // fail-open-allow: an unread file shows no switch, never "off"
    let off = off::off_numbers(&doc);
    let on: Vec<&'static str> = SWITCHES.iter().map(|s| s.0).filter(|name| off.iter().all(|n| n.name != *name)).collect();
    held.insert(path, (stamp, on.clone()));
    Some(on)
}

/// One line's changes of one project, each with the time it counts from: how many, how long the oldest has stood, and
/// the newest few with their titles.
fn line(global: &Path, project: &str, now_ms: u64, mut rows: Vec<(u64, &str, &str)>) -> Value {
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    let age = |at: u64| now_ms.saturating_sub(at) / 1000;
    let newest = &rows[..rows.len().min(NEWEST)];
    let shas: Vec<&str> = newest.iter().map(|r| r.2).collect();
    let titles = match crate::veto::project_repo(global, project) {
        Some(repo) => crate::estate_readers::titles(&repo, &shas),
        None => vec![None; shas.len()],
    };
    json!({
        "n": rows.len(),
        "oldest_s": rows.last().map(|r| age(r.0)),
        "newest": newest.iter().zip(titles).map(|(r, title)| json!({"age_s": age(r.0), "lane": r.1, "title": title})).collect::<Vec<_>>(),
    })
}

/// A landing as a row of a line, counting from `at`.
fn row(l: &Land, at: u64) -> (u64, &str, &str) {
    (at, l.branch.as_str(), l.commit.as_str())
}

/// The changes of `landed` that were not taken out again, each counting from when it got there.
fn still_on_main(landed: &[Land]) -> Vec<(u64, &str, &str)> {
    landed.iter().filter(|l| l.out.is_none()).map(|l| row(l, l.at_ms)).collect()
}

/// One project's cut of the way.
fn cut(global: &Path, project: &Project, now_ms: u64) -> Value {
    let name = project.name.as_str();
    let landed = &project.said.landed;
    let line = |rows| line(global, name, now_ms, rows);
    let day = now_ms.saturating_sub(DAY_MS);
    let mut cut = json!({
        "project": name,
        "switches": switches(global, name),
        "checked": line(project.said.waits.iter().map(|(branch, tip, at)| (*at, branch.as_str(), tip.as_str())).collect()),
        "out": line(landed.iter().filter(|l| l.out.is_some() && l.out_at_ms >= day).map(|l| row(l, l.out_at_ms)).collect()),
        "unread": line(landed.iter().filter(|l| l.out.is_none() && l.at_ms >= day && l.clean_read_at_ms.is_none()).map(|l| row(l, l.at_ms)).collect()),
    });
    let Some(live) = crate::veto::read_live_release(global, name) else { return cut };
    let place = |sha: &str| landed.iter().rposition(|l| l.commit.as_str().starts_with(sha) || sha.starts_with(l.commit.as_str()));
    let Some(now_at) = place(&live.commit) else {
        cut["main_why"] = json!("the running version is not among the changes on record");
        cut["live_why"] = cut["main_why"].clone();
        return cut;
    };
    // The follower's record of the versions that started here; it stands beside the folder the running one lies in.
    let estate = crate::console_follow::live_release_dir(&global.join("artifacts/fleet")).and_then(|dir| Some(dir.parent()?.parent()?.to_owned()));
    let flips = match estate.map(|estate| fleetd_infra::release_flips::read(&estate.join(fleetd_infra::release_flips::STATE))) {
        Some(Ok(flips)) => flips,
        // No record of the versions: the Live line says so in words.
        _ => Vec::new(),
    };
    let same = |a: &str| a.starts_with(&live.commit) || live.commit.starts_with(a);
    cut["since"] = json!(flips.iter().rev().find(|f| same(&f.commit)).map(|f| f.at as i64).or(live.flipped_at_s));
    cut["main"] = line(still_on_main(&landed[now_at + 1..]));
    // What came with it: after the newest earlier version that the log holds, up to the running one.
    match flips.iter().rev().filter(|f| !same(&f.commit)).find_map(|f| place(&f.commit).filter(|at| *at < now_at)) {
        Some(before) => cut["live"] = line(still_on_main(&landed[before + 1..=now_at])),
        None => cut["live_why"] = json!("there is no record of the version before this one"),
    }
    cut
}

/// The way of every project that has a landing log, as the page holds it. A log that does not read answers with its
/// words and no number.
pub(crate) fn read(global: &Path, now_s: i64) -> Value {
    let now_ms = u64::try_from(now_s).unwrap_or(0) * 1000;
    match engine_lands::read(global) {
        Ok(projects) => json!({"projects": projects.iter().map(|p| cut(global, p, now_ms)).collect::<Vec<_>>()}),
        Err((_, why)) => json!({"why": why}),
    }
}

/// One line over the chosen projects: their counts added, the longest wait, and the newest of all of them.
#[derive(Default)]
struct Sum<'a> {
    of: usize,
    n: u64,
    oldest_s: Option<u64>,
    newest: Vec<&'a Value>,
}

fn sum<'a>(cuts: &[&'a Value], key: &str) -> Sum<'a> {
    let mut sum = Sum::default();
    for line in cuts.iter().filter_map(|c| c.get(key).filter(|l| !l.is_null())) {
        sum.of += 1;
        sum.n += line["n"].as_u64().unwrap_or(0);
        sum.oldest_s = sum.oldest_s.max(line["oldest_s"].as_u64());
        sum.newest.extend(line["newest"].as_array().into_iter().flatten());
    }
    sum.newest.sort_by_key(|r| r["age_s"].as_u64());
    sum.newest.truncate(NEWEST);
    sum
}

fn ago(seconds: u64) -> String {
    crate::render::ago_words(seconds)
}

/// The newest changes of one line. A visitor who is not signed in sees their ages, no titles and no lane names.
fn listed(sum: &Sum<'_>, withheld: bool) -> String {
    let mut out = String::new();
    for r in &sum.newest {
        let title = r["title"].as_str().or_else(|| r["lane"].as_str()).filter(|_| !withheld).unwrap_or("a change");
        let _ = write!(out, r#"<li>{} <span class="pill">{}</span></li>"#, crate::render::esc(title), ago(r["age_s"].as_u64().unwrap_or(0)));
    }
    let more = sum.n.saturating_sub(sum.newest.len() as u64);
    if more > 0 {
        let _ = write!(out, "<li>and {more} more</li>");
    }
    if out.is_empty() { r#"<p class="sub">No change.</p>"#.to_owned() } else { format!(r#"<ul class="lines">{out}</ul>"#) }
}

/// What is switched on in the way at one line, over the projects that have a settings file.
fn switched(cuts: &[&Value], place: &str) -> String {
    let files: Vec<&Vec<Value>> = cuts.iter().filter_map(|c| c["switches"].as_array()).collect();
    let mut out = String::new();
    for (name, _, words) in SWITCHES.iter().filter(|s| s.1 == place && !files.is_empty()) {
        let on = files.iter().filter(|f| f.iter().any(|v| v == name)).count();
        let state = match on {
            0 => "off".to_owned(),
            _ if on == files.len() => "on".to_owned(),
            _ => format!("on in {on} of {} projects", files.len()),
        };
        let _ = write!(out, r#"<li>{words}: <b>{state}</b> <small class="lbl">{name}</small></li>"#);
    }
    if out.is_empty() { out } else { format!(r#"<ul class="lines">{out}</ul>"#) }
}

/// Green or red now over the chosen projects, from the reading of `fleet q main` that the page holds, and which are red.
fn tests_behind(facts: &Map<String, Value>, names: &BTreeSet<&str>) -> (&'static str, String) {
    let every = facts.get("land_readings").and_then(Value::as_array).into_iter().flatten().find_map(|r| r["main"]["every"].as_array());
    let mine: Vec<&Value> = every.into_iter().flatten().filter(|m| names.is_empty() || m["project"].as_str().is_some_and(|p| names.contains(p))).collect();
    let red: String = mine
        .iter()
        .filter(|m| m["state"] == "red")
        .map(|m| format!("<li>{}: red</li>", crate::render::esc(m["project"].as_str().unwrap_or("a project"))))
        .collect();
    let said = if !red.is_empty() {
        "red now"
    } else if !mine.is_empty() && mine.iter().all(|m| m["state"] == "green") {
        "green now"
    } else {
        "not known"
    };
    (said, if red.is_empty() { red } else { format!(r#"<ul class="lines">{red}</ul>"#) })
}

fn item(key: &str, name: &str, count: &str, beside: &str, open: &str) -> String {
    format!(r#"<details class="way-item" data-way="{key}"><summary><span>{name}</span> <b>{count}</b> <small class="lbl">{beside}</small></summary>{open}</details>"#)
}

/// The top of Landed: three places left to right and three facts of the last day, one line each, for the chosen
/// project (`sel`, empty for every one). A press opens a line's newest changes and what is switched on there.
pub(crate) fn draw_facts(facts: &Map<String, Value>, rows: &[Value], sel: &str, withheld: bool) -> String {
    let Some(flow) = facts.get("flow") else {
        return r#"<p class="notice warn">Where a change is on its way: not read, and no reason was given.</p>"#.to_owned();
    };
    // The page names a project by its folder, the landing log by its own name; a listed row holds both.
    let mut names: BTreeSet<&str> = rows
        .iter()
        .filter(|r| !sel.is_empty() && (r["project"] == sel || r["repo"] == sel))
        .filter_map(|r| r["land_project"].as_str())
        .collect();
    if !sel.is_empty() {
        names.insert(sel);
    }
    let cuts: Vec<&Value> = flow["projects"].as_array().into_iter().flatten().filter(|c| names.is_empty() || c["project"].as_str().is_some_and(|p| names.contains(p))).collect();
    let unread = flow["why"].as_str();
    let now = fleetd_infra::time::now_epoch();
    let mut out = Vec::new();
    for (key, name) in [("checked", "Being checked"), ("main", "On main, not live yet"), ("live", "Live"), ("out", "Taken out again"), ("unread", "Not yet read by another family")] {
        let sum = sum(&cuts, key);
        let why = unread.map(str::to_owned).or_else(|| cuts.is_empty().then(|| "there is no landing log of this project".to_owned())).or_else(|| {
            let said = cuts.iter().find_map(|c| c[format!("{key}_why")].as_str());
            (sum.of == 0).then(|| said.unwrap_or("no running version is recorded here").to_owned())
        });
        let beside = match key {
            _ if why.is_some() => "not counted".to_owned(),
            "checked" | "main" => sum.oldest_s.filter(|_| sum.n > 0).map_or_else(String::new, |s| format!("oldest {}", ago(s))),
            "live" => cuts.iter().find_map(|c| c["since"].as_i64()).map_or_else(String::new, |at| format!("went live {}", crate::look_feed::stamp(at as f64, now, &fleetd_infra::time::Zone::local()))),
            _ => "last 24 h".to_owned(),
        };
        let mut open = match &why {
            Some(why) => format!(r#"<p class="sub">Not counted: {}.</p>"#, crate::render::esc(why)),
            None => listed(&sum, withheld),
        };
        // Some of the chosen projects add nothing to a place: it says how many.
        let silent = cuts.len().saturating_sub(sum.of);
        if why.is_none() && silent > 0 {
            let _ = write!(open, r#"<p class="sub">{silent} of {} projects record no version here and are not in this number.</p>"#, cuts.len());
        }
        open.push_str(&switched(&cuts, key));
        let count = if why.is_some() { "&mdash;".to_owned() } else { sum.n.to_string() };
        out.push(item(key, name, &count, &beside, &open));
    }
    let (said, red) = tests_behind(facts, &names);
    out.push(item("tests", "Tests behind main", said, "", &format!("{red}{}", switched(&cuts, "tests"))));
    let arrow = r#"<span class="way-arrow" aria-hidden="true">&rarr;</span>"#;
    format!(r#"<div class="way">{}<div class="way-facts">{}</div></div>"#, out[..3].join(arrow), out[3..].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A home of made-up rows: the log of one project, and the release record of the version that runs.
    struct Home(std::path::PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn now_s() -> i64 {
        i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("a clock").as_secs()).expect("seconds")
    }

    fn oid(c: char) -> String {
        c.to_string().repeat(40)
    }

    impl Home {
        fn new(tag: &str) -> Home {
            let dir = std::env::temp_dir().join(format!("land-flow-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("land")).unwrap();
            Home(dir)
        }

        fn put(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            // Replaced by a rename: the log's follower reads a new file from its start.
            std::fs::write(path.with_extension("new"), text).unwrap();
            std::fs::rename(path.with_extension("new"), path).unwrap();
        }

        /// `sha` runs, as the release record says it, after `before`.
        fn runs(&self, sha: char, before: char) {
            let release = format!("artifacts/fleet/releases/{}", oid(sha));
            self.put(&format!("{release}/artifact-manifest.json"), &json!({"commit": oid(sha)}).to_string());
            let link = self.0.join("artifacts/fleet/front");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(self.0.join(release), link).unwrap();
            let watch = |c: char, at: u64| json!({"sha": oid(c), "armed_at": at});
            self.put("artifacts/fleet/follow-state.json", &json!({"watch_ends": [watch(before, 100)], "watch": watch(sha, 200)}).to_string());
        }
    }

    fn rows(rows: &[Value]) -> String {
        rows.iter().enumerate().map(|(seq, event)| format!("{}\n", json!({"seq": seq + 1, "at_ms": (now_s() - 600) * 1000, "event": event}))).collect()
    }

    fn asked(project: &str, lane: &str, tip: char) -> Value {
        json!({"asked": {"id": format!("{lane}@1"), "project": project, "author": "s", "author_family": "codex",
            "tip": oid(tip), "base": oid('f'), "asked_at_ms": (now_s() - 600) * 1000}})
    }

    fn landed(lane: &str, merge: char) -> Value {
        json!({"landed": {"change": format!("{lane}@1"), "author": "s", "place": {"commit": oid(merge), "tree": oid('f'), "parent": oid('f')},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": (now_s() - 600) * 1000, "waited": []}})
    }

    /// The count of each place for the chosen project, and the lanes its newest rows name.
    fn way(home: &Path, sel: &str) -> (Vec<Option<u64>>, Vec<Vec<String>>) {
        let flow = read(home, now_s());
        let cuts: Vec<&Value> = flow["projects"].as_array().into_iter().flatten().filter(|c| sel.is_empty() || c["project"] == sel).collect();
        ["checked", "main", "live"]
            .iter()
            .map(|key| {
                let s = sum(&cuts, key);
                ((s.of > 0).then_some(s.n), s.newest.iter().map(|r| r["lane"].as_str().unwrap_or("").to_owned()).collect())
            })
            .unzip()
    }

    /// danger: reached-people: a change counted in two places, or in none, and the reader of the page says it is
    /// somewhere it is not. One change is walked from the hand-in to a version behind the running one.
    #[test]
    fn one_change_stands_in_one_place_through_its_whole_life() {
        let home = Home::new("life");
        // `a` ran before anything here; `b` is the change's own landing.
        let before = [asked("fleet", "lane/old", '1'), landed("lane/old", 'a'), asked("fleet", "lane/x", '2')];
        let at = |more: &[Value], runs: char, ran: char| {
            home.put("land/fleet.jsonl", &rows(&[&before[..], more].concat()));
            home.runs(runs, ran);
            let (_, lanes) = way(&home.0, "");
            lanes.iter().map(|l| l.iter().any(|name| name == "lane/x@1")).collect::<Vec<_>>()
        };
        assert_eq!(at(&[], 'a', '9'), [true, false, false], "handed in");
        assert_eq!(at(&[landed("lane/x", 'b')], 'a', '9'), [false, true, false], "on main, no version holds it yet");
        assert_eq!(at(&[landed("lane/x", 'b')], 'b', 'a'), [false, false, true], "the running version brought it");
        let later = [landed("lane/x", 'b'), asked("fleet", "lane/y", '3'), landed("lane/y", 'c')];
        assert_eq!(at(&later, 'c', 'b'), [false, false, false], "live since a version before: on the way no more");
        let gone = json!({"taken_out": {"change": "lane/x@1", "commit": oid('d'), "because": {"word": {"by": "ann", "why": "slow"}}}});
        assert_eq!(at(&[landed("lane/x", 'b'), gone], 'a', '9'), [false, false, false], "taken out");
        assert_eq!(read(&home.0, now_s())["projects"][0]["out"]["n"], 1, "and it is counted as taken out");
        // A log that does not read says so, never 0.
        home.put("land/broken.jsonl", "{not json}\n");
        let broken = read(&home.0, now_s());
        assert!(broken["why"].is_string() && broken["projects"].is_null(), "{broken}");
    }

    /// danger: reached-people: the console shows one merged list for every project, so a version cut from it counts
    /// another project's changes as his own. Each project is cut by itself and the cuts are added.
    #[test]
    fn the_version_and_live_cuts_are_cut_per_project_before_the_projects_are_mixed() {
        let home = Home::new("two");
        // zeta lands the same commit ids as fleet: a cut from a merged list would meet the running one twice.
        let mine = [landed("lane/a", 'a'), landed("lane/b", 'b'), landed("lane/c", 'c')];
        home.put("land/fleet.jsonl", &rows(&mine));
        home.put("land/zeta.jsonl", &rows(&[landed("lane/z1", 'a'), landed("lane/z2", 'b')]));
        home.runs('b', 'a');
        let (counts, lanes) = way(&home.0, "");
        assert_eq!(counts, [Some(0), Some(1), Some(1)], "{lanes:?}");
        assert_eq!(lanes[1..], [vec!["lane/c@1"], vec!["lane/b@1"]]);
        assert_eq!(way(&home.0, "zeta").0, [Some(0), None, None], "a project with no version record has no number, not 0");
    }
}
