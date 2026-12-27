
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

/// How many newly dead parts one row names; the rest are in the reading it names.
pub(super) const NAMED: usize = 5;
/// Deadline for each bounded git lookup in dead-parts blame.
const GIT_BOUND: Duration = Duration::from_secs(30);

/// `(commit, author, lane)` blamed for taking a newly dead part's last caller.
pub(super) type Blame = (String, String, String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Part {
    pub name: String,
    pub file: String,
    pub kind: String,
    pub lines: u64,
}

pub(super) struct Reading {
    pub head: String,
    pub parts: Vec<Part>,
}

/// Read one reading (`dead-parts.json`, or the one before it): its head and every part in `largest`.
pub(super) fn reading(path: &Path) -> Option<Reading> {
    // fail-open-allow: a missing or unreadable reading names nothing
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let head = doc.get("head")?.as_str()?.trim().to_owned();
    if head.is_empty() {
        return None;
    }
    let parts = doc
        .get("largest")?
        .as_array()?
        .iter()
        .filter_map(|r| {
            Some(Part {
                name: r.get("name")?.as_str()?.to_owned(),
                file: r.get("file")?.as_str()?.to_owned(),
                kind: r.get("kind").and_then(serde_json::Value::as_str).unwrap_or("").to_owned(),
                lines: r.get("lines").and_then(serde_json::Value::as_u64).unwrap_or(0),
            })
        })
        .collect();
    Some(Reading { head, parts })
}

/// The parts in `new` that are not in `prev`, by file and name, in the new reading's order.
pub(super) fn newly_dead(new: &Reading, prev: &Reading) -> Vec<Part> {
    let was: HashSet<(&str, &str)> = prev.parts.iter().map(|p| (p.file.as_str(), p.name.as_str())).collect();
    new.parts.iter().filter(|p| !was.contains(&(p.file.as_str(), p.name.as_str()))).cloned().collect()
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .arg("-C")
        .arg(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args);
    for name in super::git::SELECTION_ENV {
        cmd.env_remove(name);
    }
    let out = fleetd_infra::child::bounded(&mut cmd, None, GIT_BOUND).map_err(|e| e.to_string())?;
    if out.ok() {
        Ok(out.out_text())
    } else {
        Err(out.err_text())
    }
}

/// Whether `store` holds commit `head`.
pub(super) fn has_commit(store: &Path, head: &str) -> bool {
    git(store, &["cat-file", "-e", &format!("{head}^{{commit}}")]).is_ok()
}

/// The change in `prev..new` that took `part`'s last caller: the newest first-parent mainline commit (including merge
/// landings via `-m`) whose diff changed the count of the part's bare symbol name (`git log --first-parent -m -S`),
/// else the newest mainline commit there that touched its file.
pub(super) fn change_of(store: &Path, part: &Part, prev: &str, new: &str) -> Option<String> {
    let range = format!("{prev}..{new}");
    let needle = part.name.rsplit("::").next().filter(|s| !s.is_empty()).unwrap_or(&part.name);
    let pick = |text: &str| text.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned);
    // A method is asked by its bare symbol, so as a whole word: a later `Barrier` is no change to `bar`.
    let word = format!(r"\b{needle}\b");
    let mut args = vec!["log", "--first-parent", "-m", "--format=%H", "-n", "1"];
    if needle != part.name && needle.chars().all(|c| c.is_alphanumeric() || c == '_') {
        args.extend(["--pickaxe-regex", "-S", &word]);
    } else {
        args.extend(["-S", needle]);
    }
    args.push(&range);
    let by_name = git(store, &args).unwrap_or_default();
    pick(&by_name).or_else(|| {
        let touched = git(store, &["log", "--first-parent", "-m", "--format=%H", "-n", "1", &range, "--", &part.file]).ok()?;
        pick(&touched)
    })
}

/// The seat that wrote `change` and the lane it landed with. Reads `Land-Record:` JSON trailer on merge landings first
/// (zero land-log reads), falling back to `Fleet-Seat:` (on `change`, else `change^2` for bare merges) and a `land ` subject.
pub(super) fn author_of(store: &Path, change: &str) -> Option<(String, String)> {
    let body = git(store, &["log", "-1", "--format=%B", change]).ok()?;
    if let Some(row) = body.lines().rev().find_map(|l| l.trim().strip_prefix("Land-Record:")) {
        if let Ok(rec) = serde_json::from_str::<serde_json::Value>(row.trim()) {
            let author = rec.get("author").and_then(serde_json::Value::as_str).unwrap_or_default().trim().to_owned();
            let lane = rec.get("change").and_then(serde_json::Value::as_str).unwrap_or_default().trim().to_owned();
            if !author.is_empty() || !lane.is_empty() {
                return Some((author, lane));
            }
        }
    }
    let seat_in = |text: &str| {
        text.lines()
            .filter_map(|l| l.trim().strip_prefix("Fleet-Seat:"))
            .map(str::trim)
            .rfind(|s| !s.is_empty())
            .unwrap_or_default()
            .to_owned()
    };
    let mut seat = seat_in(&body);
    if seat.is_empty() {
        if let Ok(parent2) = git(store, &["log", "-1", "--format=%B", &format!("{change}^2")]) {
            seat = seat_in(&parent2);
        }
    }
    let lane = body
        .lines()
        .next()
        .and_then(|s| s.trim().strip_prefix("land "))
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    (!seat.is_empty() || !lane.is_empty()).then_some((seat, lane))
}

/// One row: each newly dead part with the change that took its last caller and its author, at most `NAMED` names,
/// addressed to the first author named.
pub(super) fn row_text(prev: &str, new: &str, named: &[(Part, Option<Blame>)], total: usize, reading_path: &Path) -> String {
    let short = |s: &str| s.chars().take(12).collect::<String>();
    let mut lines = vec![format!(
        "{} part(s) became dead on main between {} and {}: nothing calls it any more. COMMIT took its last caller: who does this work now? The change named is the last one between the two that touched its name.",
        total,
        short(prev),
        short(new)
    )];
    for (part, change) in named {
        let what = if part.kind.is_empty() {
            format!("- {} ({}, {} lines)", part.name, part.file, part.lines)
        } else {
            format!("- {} ({}, {}, {} lines)", part.name, part.file, part.kind, part.lines)
        };
        lines.push(match change {
            Some((commit, author, lane)) => {
                let who = if author.is_empty() { String::new() } else { format!(" @{author}") };
                let by = if lane.is_empty() { String::new() } else { format!(" ({lane})") };
                format!("{what}: by its name, {}{by}{who}", short(commit))
            }
            None => format!("{what}: no change between the two heads took its last caller"),
        });
    }
    if total > named.len() {
        lines.push(format!("and {} more, all in {}", total - named.len(), reading_path.display()));
    }
    if let Some(author) = named.iter().find_map(|(_, c)| c.as_ref().map(|(_, a, _)| a.clone())).filter(|a| !a.is_empty()) {
        lines[0] = format!("@{author} {}", lines[0]);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=toy", "-c", "user.email=toy@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn a_part_that_becomes_dead_is_named_with_the_change_that_took_its_last_caller() {
        let root = std::env::temp_dir().join(format!("g5-newdead-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let (repo, estate) = (root.join("store"), root.join("_global"));
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::create_dir_all(&estate).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("scripts/mac-check-gate"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(repo.join("scripts/old-lander"), "#!/bin/sh\nscripts/mac-check-gate\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "before"]);
        let before = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["rm", "-q", "scripts/old-lander"]);
        git(&repo, &["commit", "-q", "-m", "refactor(land): the old lander's scripts are gone\n\nFleet-Seat: fleet-demodc-expert"]);
        let after = git(&repo, &["rev-parse", "HEAD"]);

        let part = Part { name: "mac-check-gate".into(), file: "scripts/mac-check-gate".into(), kind: "script".into(), lines: 205 };
        let prev = Reading { head: before.clone(), parts: vec![] };
        let new = Reading { head: after.clone(), parts: vec![part.clone()] };
        let fresh = newly_dead(&new, &prev);
        assert_eq!(fresh, vec![part.clone()], "the part is new to the reading");
        assert!(newly_dead(&new, &new).is_empty(), "the same reading names nothing");
        let change = change_of(&repo, &part, &before, &after).expect("the change that took its last caller");
        assert_eq!(change, after, "the change that deleted the last caller");
        let (author, _) = author_of(&repo, &change).expect("author from the Fleet-Seat trailer");
        assert_eq!(author, "fleet-demodc-expert");
        let text = row_text(&before, &after, &[(part, Some((change, author, String::new())))], 1, &estate.join("dead-parts.json"));
        assert!(text.starts_with("@fleet-demodc-expert "), "{text}");
        assert!(text.contains("mac-check-gate") && text.contains(&after[..12]), "{text}");
        assert!(text.contains("COMMIT took its last caller: who does this work now?"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn author_of_names_the_lane_for_a_non_tip_commit_on_a_multi_commit_landing() {
        let root = std::env::temp_dir().join(format!("g5-newdead-lane-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let repo = root.join("store");
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("scripts/mac-check-gate"), "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::write(repo.join("scripts/old-lander"), "#!/bin/sh\nscripts/mac-check-gate\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "before"]);
        let before = git(&repo, &["rev-parse", "HEAD"]);

        git(&repo, &["checkout", "-q", "-b", "lane/two-commits"]);
        git(&repo, &["rm", "-q", "scripts/old-lander"]);
        git(&repo, &["commit", "-q", "-m", "drop caller\n\nFleet-Seat: fleet-demodc-expert"]);
        std::fs::write(repo.join("scripts/followup"), "note\n").unwrap();
        git(&repo, &["add", "scripts/followup"]);
        git(&repo, &["commit", "-q", "-m", "follow-up cleanup\n\nFleet-Seat: fleet-demodc-expert"]);

        git(&repo, &["checkout", "-q", "main"]);
        git(&repo, &["merge", "-q", "--no-ff", "lane/two-commits", "-m", "land lane/two-commits"]);
        let after = git(&repo, &["rev-parse", "HEAD"]);

        let part = Part { name: "mac-check-gate".into(), file: "scripts/mac-check-gate".into(), kind: "script".into(), lines: 205 };
        let change = change_of(&repo, &part, &before, &after).expect("the merge commit that touched its name");
        assert_eq!(change, after);
        let (author, lane) = author_of(&repo, &change).expect("author and lane");
        assert_eq!(author, "fleet-demodc-expert");
        assert_eq!(lane, "lane/two-commits");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: a later change that only adds a longer word holding the method's name must not be named,
    /// or its author is mentioned for a caller somebody else took.
    #[test]
    fn change_of_matches_a_method_name_as_a_whole_word() {
        let root = std::env::temp_dir().join(format!("g5-newdead-word-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let repo = root.join("store");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let commit = |file: &str, text: &str| {
            std::fs::write(repo.join(file), text).unwrap();
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-q", "-m", file]);
            git(&repo, &["rev-parse", "HEAD"])
        };
        let prev = commit("a.rs", "impl Foo { fn bar(&self) {} }\nfn c(f: &Foo) { f.bar(); }\n");
        let took = commit("a.rs", "impl Foo { fn bar(&self) {} }\n");
        let after = commit("b.rs", "struct Barrier; fn rebar() {}\n");
        let part = Part { name: "Foo::bar".into(), file: "a.rs".into(), kind: "fn".into(), lines: 1 };
        assert_eq!(change_of(&repo, &part, &prev, &after), Some(took));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: false-green: `Type::method` names must match bare method calls (`f.bar()`), blame the newest mainline
    /// merge that took the last caller (not the oldest commit), and read `(author, lane)` from `Land-Record:` directly.
    #[test]
    fn change_of_and_author_of_blame_newest_merge_for_method_from_land_record() {
        let root = std::env::temp_dir().join(format!("g5-newdead-method-{}-{}", std::process::id(), fleetd_infra::time::unix_now_ns().unwrap_or(0)));
        let repo = root.join("store");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("src/a.rs"), "struct Foo;\nimpl Foo { fn bar(&self) {} }\nfn c1(f: &Foo) { f.bar(); }\nfn c2(f: &Foo) { f.bar(); }\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let prev = git(&repo, &["rev-parse", "HEAD"]);

        git(&repo, &["checkout", "-q", "-b", "lane/one"]);
        std::fs::write(repo.join("src/a.rs"), "struct Foo;\nimpl Foo { fn bar(&self) {} }\nfn c2(f: &Foo) { f.bar(); }\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "drop first caller"]);
        git(&repo, &["checkout", "-q", "main"]);
        git(&repo, &["merge", "-q", "--no-ff", "lane/one", "-m", "land lane/one\n\nLand-Record: {\"change\":\"lane/one\",\"author\":\"alice\",\"asked_at_ms\":1,\"undoes\":null,\"because\":null}"]);

        git(&repo, &["checkout", "-q", "-b", "lane/two"]);
        std::fs::write(repo.join("src/a.rs"), "struct Foo;\nimpl Foo { fn bar(&self) {} }\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "drop last caller"]);
        std::fs::write(repo.join("src/note.txt"), "extra\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "unrelated followup"]);
        git(&repo, &["checkout", "-q", "main"]);
        git(&repo, &["merge", "-q", "--no-ff", "lane/two", "-m", "land lane/two\n\nLand-Record: {\"change\":\"lane/two\",\"author\":\"bob\",\"asked_at_ms\":2,\"undoes\":null,\"because\":null}"]);
        let m2 = git(&repo, &["rev-parse", "HEAD"]);

        git(&repo, &["checkout", "-q", "-b", "lane/three"]);
        std::fs::write(repo.join("src/other.txt"), "hi\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "unrelated lane"]);
        git(&repo, &["checkout", "-q", "main"]);
        git(&repo, &["merge", "-q", "--no-ff", "lane/three", "-m", "land lane/three\n\nLand-Record: {\"change\":\"lane/three\",\"author\":\"carol\",\"asked_at_ms\":3,\"undoes\":null,\"because\":null}"]);
        let m3 = git(&repo, &["rev-parse", "HEAD"]);

        let part = Part { name: "Foo::bar".into(), file: "src/a.rs".into(), kind: "fn".into(), lines: 1 };
        let change = change_of(&repo, &part, &prev, &m3).expect("newest merge removing last caller");
        assert_eq!(change, m2, "must blame merge m2 that removed the last caller, not m1");
        let (author, lane) = author_of(&repo, &change).expect("author and lane from Land-Record");
        assert_eq!(author, "bob");
        assert_eq!(lane, "lane/two");
        let _ = std::fs::remove_dir_all(&root);
    }
}
