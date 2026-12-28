//! What `enter` asks of main's own line: what it took since the last row of the log, and who brought a file or a tip.

use crate::enter_merge::{oid, Asked, Merger};
use crate::kinds::{Oid, Place};
use std::collections::HashSet;

type Said<T> = Result<T, String>;

/// A commit on main as Git gives it. Its place stands on the commit main was at before.
pub struct Commit {
    pub place: Place,
    pub author: String,
    pub at_ms: u64,
    pub message: String,
    /// Its note under [super::squash::NOTES], empty where it has none.
    pub note: String,
}

pub fn holds(git: &Merger, head: &Oid, commit: &Oid) -> Said<bool> {
    // Nothing of commit is outside head: head holds it.
    let ask = || git.git(&["rev-list", "--max-count=1", commit.as_str(), &format!("^{head}")]);
    Ok(git.remembered(Asked::Reached, commit, head, ask)?.is_empty())
}

pub fn fork(git: &Merger, a: &Oid, b: &Oid) -> Said<Oid> {
    oid(&git.git(&["merge-base", a.as_str(), b.as_str()])?)
}

/// The newest commit on `head`'s first-parent line also in `tip`. A merge base can instead
/// be the author's cure, carried as a second parent by a landing that has since gone out.
/// The first parent of the oldest missing commit is the last shared one on this line.
pub fn line_fork(git: &Merger, head: &Oid, tip: &Oid) -> Said<Oid> {
    let missing = git.git(&["rev-list", "--first-parent", "--parents", &format!("{tip}..{head}")])?;
    let Some(oldest) = missing.lines().next_back() else { return Ok(head.clone()) };
    oid(oldest.split_whitespace().nth(1).ok_or_else(|| format!("{tip} shares no landing with {head}"))?)
}

/// The landings after `from` that touch one of `paths`, oldest first, the newest `most` of them.
pub fn touching(git: &Merger, from: &Oid, to: &Oid, paths: &[String], most: usize) -> Said<Vec<Oid>> {
    if from == to || paths.is_empty() || most == 0 {
        return Ok(Vec::new());
    }
    let mut specs: Vec<&str> = Vec::with_capacity(paths.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(paths.len());
    for p in paths {
        if seen.insert(p.as_str()) {
            specs.push(p.as_str());
        }
        for (idx, _) in p.match_indices(": ") {
            if idx > 0 && seen.insert(&p[..idx]) {
                specs.push(&p[..idx]);
            }
        }
    }
    let (range, most) = (format!("{from}..{to}"), format!("--max-count={most}"));
    let mut args = vec!["--literal-pathspecs", "log", "--first-parent", "--no-renames", "--format=%H", &most, &range, "--"];
    args.extend(specs);
    let mut got = git.git(&args)?.lines().map(oid).collect::<Said<Vec<_>>>()?;
    got.reverse();
    Ok(got)
}

/// The newest `most` landings after `from`, each with the lines it added and took away.
pub fn changed(git: &Merger, from: &Oid, to: &Oid, most: usize) -> Said<Vec<(Oid, String)>> {
    let (range, most) = (format!("{from}..{to}"), format!("--max-count={most}"));
    let all = git.git(&["log", "--first-parent", "--diff-merges=first-parent", "--patch", "--unified=0", "--no-ext-diff", "--no-textconv", "--no-color", "--format=%x00%H", &most, &range])?;
    let one = |text: &str| -> Said<(Oid, String)> {
        let (commit, lines) = text.split_once('\n').unwrap_or((text, ""));
        let changed = |l: &&str| l.starts_with(['+', '-']) && !l.starts_with("+++ ") && !l.starts_with("--- ");
        Ok((oid(commit)?, lines.lines().filter(changed).collect::<Vec<_>>().join("\n")))
    };
    all.split('\0').filter(|t| !t.trim().is_empty()).map(one).collect()
}

/// The commit of main's own line that brought `tip`.
pub fn brought(git: &Merger, head: &Oid, tip: &Oid) -> Said<Option<Oid>> {
    let by = git.remembered(Asked::Brought, tip, head, || {
        let range = format!("{tip}..{head}");
        // Asked apart: with both words git follows first parents only, and a tip that came in as a second parent is on no such path.
        let holds = git.git(&["rev-list", "--ancestry-path", &range])?;
        let holds: HashSet<&str> = holds.lines().collect();
        Ok(git.git(&["rev-list", "--first-parent", "--reverse", &range])?.lines().find(|c| holds.contains(c)).unwrap_or_default().to_owned())
    })?;
    Some(by).filter(|by| !by.is_empty()).map(|by| oid(&by)).transpose()
}

/// What main took since `from`, oldest first. When `from` is not on main's own line but behind it, that is one step.
pub fn since(git: &Merger, from: &Oid, to: &Oid) -> Said<Vec<Commit>> {
    if from == to {
        return Ok(Vec::new());
    }
    if !holds(git, to, from)? {
        return Err(format!("main was rewritten: {to} does not hold {from}, the last landing in the log"));
    }
    let mut line = commits(git, &["--first-parent", "--reverse", &format!("{from}..{to}")])?;
    if line.first().is_none_or(|c| c.place.parent != *from) {
        line = vec![commit(git, to)?];
        for c in &mut line {
            c.place.parent = from.clone();
        }
    }
    Ok(line)
}

pub fn commit(git: &Merger, at: &Oid) -> Said<Commit> {
    commits(git, &["--no-walk", at.as_str()])?.pop().ok_or_else(|| format!("git does not read {at}"))
}

pub(super) fn commits(git: &Merger, which: &[&str]) -> Said<Vec<Commit>> {
    let notes = format!("--notes={}", super::squash::NOTES);
    let mut args = vec!["log", "-z", &notes, "--format=%H%x01%T%x01%P%x01%an%x01%ct%x01%N%x01%B"];
    args.extend(which);
    let out = git.run(git.command(&args), None)?;
    let mut all = Vec::new();
    for row in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let row = String::from_utf8_lossy(row);
        let mut f = row.splitn(7, '\u{1}');
        let mut next = || f.next().ok_or("git log gave a short row");
        let (commit, tree, parents) = (oid(next()?)?, oid(next()?)?, next()?);
        // The first commit of a repository stands on itself.
        let parent = parents.split(' ').next().filter(|p| !p.is_empty()).map_or_else(|| Ok(commit.clone()), oid)?;
        let author = next()?.to_string();
        let at_ms = next()?.trim().parse::<u64>().unwrap_or(0) * 1000;
        let note = next()?.to_string();
        all.push(Commit { place: Place { commit, tree, parent }, author, at_ms, note, message: next()?.to_string() });
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::enter_merge::Repo;
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::atomic::Ordering;

    #[test]
    fn touching_handles_keyed_join_conflict_reasons() {
        let dir = std::env::temp_dir().join(format!("land-history-w5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(Command::new("git").arg("-C").arg(&dir).args(["init", "-q", "--bare", "-b", "main"]).status().unwrap().success());
        let mut child = Command::new("git").arg("-C").arg(&dir).args(["fast-import", "--quiet", "--force"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let script = "commit refs/heads/main\nmark :1\nauthor A <a@a> 1700000001 +0000\ncommitter A <a@a> 1700000001 +0000\ndata 4\nbase\nM 100644 inline a.json\ndata 3\n{}\n\ncommit refs/heads/main\nmark :2\nauthor A <a@a> 1700000002 +0000\ncommitter A <a@a> 1700000002 +0000\ndata 4\nhead\nfrom :1\nM 100644 inline a.json\ndata 8\n{\"k\":1}\n\nget-mark :1\nget-mark :2\n";
        child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let m: Vec<Oid> = String::from_utf8_lossy(&out.stdout).lines().map(|l| oid(l).unwrap()).collect();
        let git = Merger::new(Repo { store: dir.clone(), remote: None, trunk: "main".into(), joins: Default::default(), name: "t".into(), email: "t@t".into(), swaps: 10, guard: None });
        assert_eq!(touching(&git, &m[0], &m[1], &["a.json: key conflict".into()], 10).unwrap(), vec![m[1].clone()]);
        assert!(touching(&git, &m[1], &m[1], &["a.json".into()], 10).unwrap().is_empty());
        assert!(touching(&git, &m[0], &m[1], &[], 10).unwrap().is_empty());
        assert!(touching(&git, &m[0], &m[1], &["a.json".into()], 0).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: a kept answer that git did not give would refuse, or take for landed, what is not so.
    #[test]
    fn a_question_of_two_fixed_commits_starts_git_once() {
        let dir = std::env::temp_dir().join(format!("land-history-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(&["init", "-q", "-b", "main"]);
        let commit = |words: &str| {
            run(&["commit", "-q", "--allow-empty", "-m", words]);
            oid(&run(&["rev-parse", "HEAD"])).unwrap()
        };
        let base = commit("base");
        run(&["checkout", "-q", "-b", "lane"]);
        let (under, tip) = (commit("under"), commit("tip"));
        run(&["checkout", "-q", "main"]);
        run(&["merge", "-q", "--no-ff", "-m", "land lane", "lane"]);
        let head = oid(&run(&["rev-parse", "HEAD"])).unwrap();
        let git = Merger::new(Repo { store: dir.join(".git"), remote: None, trunk: "main".into(), joins: Default::default(), name: "t".into(), email: "t@t".into(), swaps: 1, guard: None });
        let starts = |ask: &dyn Fn()| {
            let before = git.started.load(Ordering::SeqCst);
            (0..5).for_each(|_| ask());
            git.started.load(Ordering::SeqCst) - before
        };
        let held = starts(&|| assert!(holds(&git, &head, &tip).unwrap() && !holds(&git, &base, &tip).unwrap()));
        let by = starts(&|| assert_eq!(brought(&git, &head, &tip).unwrap(), Some(head.clone())));
        let below = starts(&|| assert_eq!(super::super::same_change::under(&git, &base, &tip, |at| *at == under).unwrap(), Some(under.clone())));
        assert_eq!((held, by, below), (2, 2, 1), "starts for five questions each: holds (two pairs), brought, under");
        // What git did not answer is asked again, and so is everything after forget().
        let nobody = oid(&"1".repeat(40)).unwrap();
        assert_eq!(starts(&|| assert!(holds(&git, &head, &nobody).is_err())), 5);
        git.forget();
        assert_eq!(starts(&|| assert!(holds(&git, &head, &tip).unwrap())), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
