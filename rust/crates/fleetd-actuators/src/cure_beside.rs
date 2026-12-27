//! The tests that the change behind a red brought or edited.

use crate::fire_cure::{git, text_at, LandRed};
use std::collections::BTreeSet;
use std::path::Path;

/// So many of them run beside a red, and so many changes are asked where none is named yet.
const TESTS: usize = 24;
const CHANGES: &str = "3";

/// Their ids, as the landing engine writes them. The change is the one that is named; before a name it is the newest since the last
/// green that touch a file of the patch.
pub(crate) fn own_tests(repo: &Path, red: &LandRed, patch: &str) -> Vec<String> {
    let changes = if red.guilty.is_empty() {
        let files: Vec<&str> = patch.lines().filter_map(|l| l.strip_prefix("diff --git a/")?.split_once(" b/")).map(|(_, b)| b).collect();
        let range = format!("{}..{}", red.base, red.tip);
        // fail-open-allow: what no change is read of has no test of its own to run; the reds run all the same
        git(repo, &[&["log", "--first-parent", "--format=%H", "-n", CHANGES, &range, "--"][..], &files].concat(), &[]).unwrap_or_default()
    } else {
        red.guilty.clone()
    };
    let mut ids = BTreeSet::new();
    for change in changes.lines() {
        let Ok(diff) = git(repo, &["diff", "-U0", "--no-renames", "--no-ext-diff", &format!("{change}^"), change, "--", "rust/crates"], &[]) else { continue };
        for (path, lines) in edited(&diff) {
            let Some(text) = text_at(repo, change, path) else { continue };
            let touched = tests_in(&text).into_iter().filter(|t| lines.iter().any(|(from, to)| *from <= t.to && t.from <= *to));
            // One that is gone or has another name where the proof runs says nothing there.
            let now = text_at(repo, &red.tip, path).unwrap_or_default(); // fail-open-allow: a file that is gone has no test
            let names: Vec<String> = touched.map(|t| t.name).filter(|n| tests_in(&now).iter().any(|t| t.name == *n)).collect();
            if !names.is_empty() {
                if let Some(of) = program(repo, &red.tip, path) {
                    ids.extend(names.iter().map(|n| format!("{of}{n}")));
                }
            }
        }
    }
    ids.into_iter().filter(|id| !red.ids.contains(id)).take(TESTS).collect()
}

/// Each file of a diff with the lines it has new, from and to.
fn edited(diff: &str) -> Vec<(&str, Vec<(usize, usize)>)> {
    let mut all: Vec<(&str, Vec<(usize, usize)>)> = Vec::new();
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            all.push((path, Vec::new()));
        } else if let Some((_, new)) = line.strip_prefix("@@ -").and_then(|l| l.split_once(" +")) {
            let at = new.split(' ').next().unwrap_or_default();
            let (from, many) = at.split_once(',').unwrap_or((at, "1"));
            if let (Some((_, lines)), Ok(from), Ok(many)) = (all.last_mut(), from.parse::<usize>(), many.parse::<usize>()) {
                lines.push((from, from + many.max(1) - 1));
            }
        }
    }
    all.retain(|(path, _)| path.ends_with(".rs"));
    all
}

struct Test {
    /// With the modules around it in its own file.
    name: String,
    from: usize,
    to: usize,
}

fn tests_in(text: &str) -> Vec<Test> {
    let lines: Vec<&str> = text.lines().collect();
    let edge = |l: &str| l.len() - l.trim_start().len();
    let mut all = Vec::new();
    for (k, _) in lines.iter().enumerate().filter(|(_, l)| l.trim_start().starts_with("#[") && (l.contains("#[test]") || l.contains("::test]") || l.contains("::test("))) {
        let Some(at) = (k..lines.len().min(k + 12)).find(|&n| lines[n].contains("fn ")) else { continue };
        if lines[k..at].iter().any(|l| l.contains("#[ignore")) {
            continue;
        }
        let name: String = lines[at].split_once("fn ").map_or("", |(_, l)| l).chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
        let end = format!("{}}}", &lines[at][..edge(lines[at])]);
        let to = (at..lines.len()).find(|&n| lines[n].trim_end() == end || (n == at && lines[n].trim_end().ends_with('}'))).unwrap_or(at);
        let (mut mods, mut inner) = (vec![name], edge(lines[at]));
        for l in lines[..k].iter().rev().filter(|l| !l.trim().is_empty()) {
            if edge(l) < inner {
                inner = edge(l);
                let bare = l.trim().trim_start_matches("pub(crate) ").trim_start_matches("pub ");
                mods.extend(bare.strip_prefix("mod ").and_then(|m| m.strip_suffix('{')).map(|m| m.trim().to_owned()));
            }
        }
        mods.reverse();
        all.push(Test { name: mods.join("::"), from: k + 1, to: to + 1 });
    }
    all
}

/// "PROGRAM:FILE::" and the modules of this file in that program. None: no program of tests holds it.
fn program(repo: &Path, tip: &str, path: &str) -> Option<String> {
    let (part, rest) = path.strip_prefix("rust/crates/")?.split_once('/')?;
    let modules = |rest: &str| rest.strip_suffix(".rs").map(|r| r.strip_suffix("/mod").unwrap_or(r).replace('/', "::"));
    if let Some(rest) = rest.strip_prefix("src/") {
        if rest == "main.rs" || rest.starts_with("bin/") || text_at(repo, tip, &format!("rust/crates/{part}/src/lib.rs")).is_none() {
            return None;
        }
        let inner = if rest == "lib.rs" { String::new() } else { modules(rest)? + "::" };
        return Some(format!("{}:src/lib.rs::{inner}", part.replace('-', "_")));
    }
    let modules = modules(rest.strip_prefix("tests/")?)?;
    let root = modules.split("::").next().unwrap_or_default();
    let folder = format!("rust/crates/{part}/tests/");
    let held = |file: &str| text_at(repo, tip, file).is_some_and(|t| t.lines().any(|l| l.trim().trim_start_matches("pub ") == format!("mod {root};")));
    let files = git(repo, &["ls-tree", "--name-only", tip, &folder], &[]).ok()?; // fail-open-allow: a folder that does not read names no program
    let file = files.lines().filter(|f| f.ends_with(".rs")).find(|f| held(f));
    let named = |file: &str| file.rsplit('/').next().and_then(|f| f.strip_suffix(".rs")).map(str::to_owned);
    match file {
        Some(file) => Some(format!("{}:{file}::{modules}::", named(file)?)),
        None if modules == root => Some(format!("{root}:{path}::")),
        None => None,
    }
}

/// The tests a run says are red: by the runner's list at its end, for on its own line a test's name may stand apart from its answer.
pub(crate) fn failed_in(log: &str) -> BTreeSet<&str> {
    let mut listed = false;
    log.lines().filter_map(|l| {
        listed = l == "failures:" || (listed && l.starts_with("    "));
        let name = if listed { l.strip_prefix("    ") } else { l.strip_prefix("test ").and_then(|l| l.strip_suffix(" ... FAILED")) }?;
        Some(name.trim_end_matches(" - should panic"))
    }).collect()
}

/// The name behind an id's file.
pub(crate) fn name_of(id: &str) -> &str {
    id.split_once("::").map_or(id, |(_, name)| name)
}
