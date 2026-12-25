//! Used by the rail pre-push `push-land` rung (`commitguard/rail_push.rs`).

use super::git::{self, short, Repo};
use super::shared::{checkout_root, now, over, override_doc};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const UNREAD_OUT: &str = "way out: `git fetch origin main` so the trunk this push replaces is readable here, then push again";

struct PushLandSettings {
    held_refs: Vec<String>,
    walk_max: usize,
    range_merges_max: usize,
    clock_skew: i64,
    git_timeout: Duration,
}

impl PushLandSettings {
    fn read(fab_home: &Path) -> Self {
        let doc = override_doc(fab_home);
        let at = now();
        let int = |key: &str, min: i64, max: i64| over(&doc, key, at).and_then(Value::as_i64).filter(|n| (min..=max).contains(n));
        let held_refs = over(&doc, "land.held_refs", at)
            .and_then(Value::as_array)
            .filter(|refs| refs.iter().all(Value::is_string))
            .map(|refs| refs.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        PushLandSettings {
            held_refs,
            walk_max: int("land.git_walk_max", 1, 100_000_000).map_or(200_000, |n| n as usize),
            range_merges_max: int("land.range_merges_max", 1, 1_000_000)
                .map_or(crate::land::pushhook::RANGE_MERGES_MAX, |n| n as usize),
            clock_skew: int("land.git_clock_skew_s", 0, 31_536_000).unwrap_or(86_400),
            git_timeout: Duration::from_secs(int("land.git_read_timeout_s", 1, 3600).unwrap_or(120) as u64),
        }
    }
}

pub fn push_land_verdict(fab_home: &Path, where_: &Path, head: &str, base: &str, remote: &str) -> (Option<String>, Vec<String>) {
    let s = PushLandSettings::read(fab_home);
    let repo = Repo::new(&checkout_root(where_).unwrap_or_else(|| where_.to_owned()));
    let (held_refusal, notes) = held(fab_home, &s.held_refs, s.walk_max, s.clock_skew, &repo, head, base, remote);
    if held_refusal.is_some() {
        return (held_refusal, notes);
    }
    let detail = push_land_losses(&repo, where_, head, base, s.walk_max, s.range_merges_max, s.clock_skew, s.git_timeout).err();
    (detail, notes)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn held(
    fab_home: &Path,
    held_refs: &[String],
    walk_max: usize,
    clock_skew: i64,
    repo: &Repo,
    tip: &str,
    trunk: &str,
    remote: &str,
) -> (Option<String>, Vec<String>) {
    let mut notes = Vec::new();
    for name in held_refs {
        let candidates = if name.starts_with("refs/") || remote.is_empty() || remote.contains(['/', ':']) {
            vec![name.clone()]
        } else {
            vec![format!("refs/remotes/{remote}/{name}"), name.clone()]
        };
        let mut found = None;
        let mut said = String::new();
        for candidate in &candidates {
            match repo.resolve_commit(candidate) {
                Ok(Some(oid)) => {
                    found = Some(oid);
                    break;
                }
                Ok(None) => {}
                Err(e) => said = e,
            }
        }
        let Some(held_oid) = found else {
            notes.push(format!(
                "held ref {name} not found here ({}), so whether this tip carries its history is NOT CHECKED; a held ref that does not resolve never blocks (setting land.held_refs)",
                if said.is_empty() { "no such ref" } else { &said }
            ));
            continue;
        };
        let base = match repo.merge_bases(tip, &held_oid, walk_max) {
            Ok(bases) => match bases.into_iter().next() {
                Some(b) => b,
                None => continue,
            },
            Err(e) => {
                notes.push(format!(
                    "held ref {name} not found here ({e}), so whether this tip carries its history is NOT CHECKED; a held ref that does not resolve never blocks (setting land.held_refs)"
                ));
                continue;
            }
        };
        match repo.is_ancestor(&base, trunk, walk_max, clock_skew) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => {
                notes.push(format!(
                    "held ref {name}: whether {} is on main did not read ({e}), so this tip is NOT CHECKED against it; a read that fails never blocks (setting land.held_refs)",
                    short(&base)
                ));
                continue;
            }
        }
        let why = held_because(fab_home);
        return (
            Some(format!(
                "this tip {} shares history with held ref {name} (commit {} is on it and not on main), and land.held_refs holds that history{}: this history enters main only through its pull; push your lane tip and hand it to the branch's owner. The owner lifts the hold with `fab settings revert land.held_refs --because TEXT`, or drops one ref with `fab settings set land.held_refs REFS... --because TEXT`",
                short(tip),
                short(&base),
                if why.is_empty() { " (the settings ledger gives no reason)".to_owned() } else { format!(" because: {why}") }
            )),
            notes,
        );
    }
    (None, notes)
}

fn held_because(fab_home: &Path) -> String {
    let Ok(file) = std::fs::File::open(fab_home.join("_global").join("settings-changes.jsonl")) else { return String::new() };
    let mut why = String::new();
    // The ledger a line at a time (fleetd_infra::lines), never whole; a line that does not read gives no reason, as a
    // whole read that did not read gave none.
    for line in fleetd_infra::lines::Lines::new(file, 0).text() {
        let Ok(line) = line else { return String::new() };
        if !line.contains("land.held_refs") {
            continue;
        }
        let line = line.as_str();
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        if row.get("key").and_then(Value::as_str) != Some("land.held_refs") {
            continue;
        }
        why = if row.get("action").and_then(Value::as_str) == Some("set") {
            match row.get("why") {
                Some(Value::String(w)) => w.trim().to_owned(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string().trim().to_owned(),
            }
        } else {
            String::new()
        };
    }
    why
}

pub(in crate::land) fn diff_name_only(where_: &Path, a: &str, b: &str, timeout: Duration) -> Result<HashSet<String>, String> {
    let ran = git::run(where_, &["diff", "-z", "--name-only", "--no-renames", a, b], timeout, &[]);
    if !ran.ok() { return Err(ran.said(300)); }
    Ok(ran.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
}

fn diff_name_status(where_: &Path, a: &str, b: &str, timeout: Duration) -> Result<Vec<(String, String)>, String> {
    let ran = git::run(where_, &["diff", "-z", "--name-status", "--no-renames", a, b], timeout, &[]);
    if !ran.ok() { return Err(ran.said(300)); }
    let parts: Vec<&str> = ran.out.split('\0').filter(|p| !p.is_empty()).collect();
    Ok(parts.as_chunks::<2>().0.iter().map(|[st, p]| ((*st).to_owned(), (*p).to_owned())).collect())
}

fn reverts(paths: &[String], when: &str, trunk: &str) -> String {
    let shown: Vec<&str> = paths.iter().take(6).map(String::as_str).collect();
    let mut said = format!("your tree reverts {} path(s) that main changed {when}\n{} of them the lane never touched; `git checkout {} -- {}` puts main's version back on exactly these:",
        paths.len(), paths.len(), short(trunk), shown.join(" "));
    for p in &shown {
        said.push_str(&format!("\n  {p}"));
    }
    if paths.len() > shown.len() {
        said.push_str(&format!("\n  ... and {} more path(s)", paths.len() - shown.len()));
    }
    said
}

fn octopus(sha: &str, parents: &[&str]) -> String {
    let steps: Vec<String> = std::iter::once(format!("git checkout --detach {}", short(parents[0])))
        .chain(parents[1..].iter().map(|p| format!("git merge --no-ff {}", short(p)))).collect();
    format!("{} has {} parents — this rung measures a TWO-parent land merge (a trunk side and a lane side), and an octopus has no single lane side, so what it drops is unmeasurable\nway out: land it as two-parent merges: start with `{}`; merge each remaining parent before pushing.\nAfter the first step succeeds, run `{}` and push that tip.",
        short(sha), parents.len(), steps[..2].join(" && "), steps[2..].join(" && "))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn push_land_losses(
    repo: &Repo, where_: &Path, head: &str, base: &str, walk_max: usize, range_merges_max: usize, clock_skew: i64, timeout: Duration,
) -> Result<(), String> {
    if base.is_empty() || base.bytes().all(|b| b == b'0') { return Ok(()); }
    let tip = git::run(where_, &["rev-list", "--parents", "-n", "1", head], timeout, &[]);
    if !tip.ok() { return Err(format!("{}'s tree and parents cannot be read: {}\n{UNREAD_OUT}", short(head), tip.said(300))); }
    let tip_parents: Vec<&str> = tip.out.split_whitespace().skip(1).collect();
    if tip_parents.len() > 2 { return Err(octopus(head, &tip_parents)); }
    let builds = repo.is_ancestor(base, head, walk_max, clock_skew).map_err(|e| format!(
        "whether the pushed tip {} builds on the trunk {} cannot be read ({e}), so which sides this push replaces is UNMEASURED\n{UNREAD_OUT}", short(head), short(base)
    ))?;
    if !builds {
        let mbs = repo.merge_bases(base, head, walk_max).map_err(|e| format!(
            "the merge-base of the trunk side {} and the lane {} cannot be read, so which trunk work this land never saw is UNMEASURED: {e}\n{UNREAD_OUT}", short(base), short(head)))?;
        let Some(fork) = mbs.first().map(String::as_str) else {
            return Err(format!("the merge-base of the trunk side {} and the lane {} cannot be read, so which trunk work this land never saw is UNMEASURED: git answered nothing\n{UNREAD_OUT}", short(base), short(head)));
        };
        let lane_t = diff_name_only(where_, fork, head, timeout).map_err(|e| format!("lane diff unreadable: {e}\n{UNREAD_OUT}"))?;
        let mut reverted: Vec<String> = diff_name_only(where_, base, head, timeout)
            .map_err(|e| format!("git diff failed: {e}\n{UNREAD_OUT}"))?
            .into_iter().filter(|p| !lane_t.contains(p)).collect();
        reverted.sort();
        if !reverted.is_empty() {
            return Err(reverts(&reverted, &format!("since your lane forked from main at {}", short(fork)), base));
        }
        return Ok(());
    }
    let listed = match crate::land::pushhook::range_merges(where_, head, base, range_merges_max, timeout) {
        crate::land::pushhook::RangeWalk::Ok { merges } => merges,
        crate::land::pushhook::RangeWalk::Unknown(why) => return Err(why),
    };
    // Every listed merge's parents in ONE read (--no-walk=unsorted keeps the listing's order), never a git per merge.
    let parents = if listed.is_empty() {
        String::new()
    } else {
        let mut args = vec!["rev-list", "--no-walk=unsorted", "--parents"];
        args.extend(listed.iter().map(String::as_str));
        let read = git::run(where_, &args, timeout, &[]);
        if !read.ok() { return Err(format!("merges on {base}..{head} did not read: {}\n{UNREAD_OUT}", read.said(300))); }
        read.out
    };
    // The paths on which the push would change main at all: a path the tip holds as main does reverts nothing, whatever a
    // merge below it did. Read once, and only when some merge dropped something.
    let mut tip_differs: Option<HashSet<String>> = None;
    for (at, line) in parents.lines().enumerate() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 { continue; }
        let (m, p1, p2) = (cols[0], cols[1], cols[2]);
        let on_trunk = |c: &str| repo.is_ancestor(c, base, walk_max, clock_skew).map_err(|e| format!("whether {} is on trunk {} did not read: {e}\n{UNREAD_OUT}", short(c), short(base)));
        if cols.len() > 3 {
            let whole = at == 0 && tip_parents.len() < 2;
            let mut holds = false;
            for p in &cols[1..] {
                holds = holds || repo.is_ancestor(base, p, walk_max, clock_skew).map_err(|e| format!(
                    "whether {}'s parents hold the trunk {} cannot be read, so whether this octopus was built on the trunk is UNMEASURED: {e}\n{UNREAD_OUT}", short(m), short(base)))?;
            }
            if whole || holds {
                return Err(format!("the pushed tip {} carries the merge {}, and it is refused: {}", short(head), short(m), octopus(m, &cols[1..])));
            }
            continue;
        }
        // Which parent is main is read, never taken from its place: exactly one on the trunk is a merge of main. With neither
        // (two lanes, either of which may have merged main before) or both, each side in turn is asked for main's work.
        let (on1, on2) = (on_trunk(p1)?, on_trunk(p2)?);
        let sides: &[(&str, &str)] = match (on1, on2) { (true, false) => &[(p1, p2)], (false, true) => &[(p2, p1)], _ => &[(p1, p2), (p2, p1)] };
        let two_lanes = !on1 && !on2;
        let bases = |a: &str, b: &str| repo.merge_bases(a, b, walk_max).map_err(|e| format!("merge {} bases did not read: {e}\n{UNREAD_OUT}", short(m)));
        let mbs = bases(p1, p2)?;
        let Some(mb) = mbs.first() else { return Err(format!("merge {} joins histories with no merge base, so what it dropped cannot be read\n{UNREAD_OUT}", short(m))) };
        for (side, other) in sides {
            let other_t = diff_name_only(where_, mb, other, timeout).map_err(|e| format!("lane diff unreadable: {e}\n{UNREAD_OUT}"))?;
            let side_t = diff_name_only(where_, mb, side, timeout).map_err(|e| format!("trunk diff unreadable: {e}\n{UNREAD_OUT}"))?;
            let mut lost = diff_name_status(where_, side, m, timeout).map_err(|e| format!("merge diff unreadable: {e}\n{UNREAD_OUT}"))?;
            lost.retain(|(st, p)| !other_t.contains(p) && (st == "D" || side_t.contains(p)));
            if lost.is_empty() { continue; }
            if two_lanes {
                // Only main's work is asked for: what the side holds of main is the trunk commit `has`. A path the merge left as
                // `has` or the trunk has it (absent in both, for a file only the lane made) lost at most the lane's own work,
                // and a changed one is main's only when main changed it since the two lanes parted.
                let (had, has) = (bases(mb, base)?, bases(side, base)?);
                let Some(has) = has.first() else { continue };
                let between = |a: &str, b: &str| diff_name_only(where_, a, b, timeout).map_err(|e| format!("trunk diff unreadable: {e}\n{UNREAD_OUT}"));
                let brought = match had.first() { Some(had) => between(had, has)?, None => side_t };
                let (off_held, off_trunk) = (between(has, m)?, between(base, m)?);
                lost.retain(|(st, p)| off_held.contains(p) && off_trunk.contains(p) && (st == "D" || brought.contains(p)));
            }
            let mut dropped: Vec<String> = lost.into_iter().map(|(_, p)| p).collect();
            if dropped.is_empty() { continue; }
            if tip_differs.is_none() {
                tip_differs = Some(diff_name_only(where_, base, head, timeout).map_err(|e| format!("git diff failed: {e}\n{UNREAD_OUT}"))?);
            }
            dropped.retain(|p| tip_differs.as_ref().is_some_and(|t| t.contains(p)));
            if dropped.is_empty() { continue; }
            let (when, whole) = if two_lanes { ("and a merge of two lanes", base) } else { ("after your merge of main", *side) };
            return Err(reverts(&dropped, &format!("{when} at {}{}", short(m), if two_lanes { " dropped" } else { "" }), whole));
        }
    }
    let fp = git::run(where_, &["rev-list", "--first-parent", head, &format!("^{base}")], timeout, &[]);
    if !fp.ok() { return Err(format!("first-parent line unreadable: {}\n{UNREAD_OUT}", fp.said(300))); }
    if let Some(oldest) = fp.out.split_whitespace().last() {
        let parents = git::run(where_, &["rev-list", "--parents", "-n", "1", oldest], timeout, &[]);
        let fork = parents.out.split_whitespace().nth(1).unwrap_or(EMPTY_TREE);
        if fork != base {
            let trunk_c = diff_name_only(where_, fork, base, timeout).map_err(|e| format!("trunk diff since fork unreadable: {e}\n{UNREAD_OUT}"))?;
            let blob = |c: &str, p: &str| repo.info(&format!("{c}:{p}")).ok().flatten().map(|(o, _)| o);
            let mut stale: Vec<String> = trunk_c.into_iter().filter(|p| { let fb = blob(fork, p); blob(head, p) == fb && blob(base, p) != fb }).collect();
            stale.sort();
            if !stale.is_empty() {
                return Err(format!("pushed tip {} reverted {} trunk path(s) back to fork {}: {}", short(head), stale.len(), short(fork), stale.iter().take(6).cloned().collect::<Vec<_>>().join(", ")));
            }
        }
    }
    Ok(())
}
