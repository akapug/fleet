//! What main holds after the live release, read once. The follower asks the same questions of one commit after another (does
//! it hold this one, what did main take back after it), and a `git` apiece for each grew with the distance to main's tip: at
//! 313 behind a pass took eight minutes of them. One `git log` of `base..tip` answers them; what it cannot prove it leaves to
//! git ([None]). Commits are named by their ids, so what was read stays true and is kept until another range is asked of.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::release_follower::{git, is_sha, Host};

struct Commit {
    parents: Vec<String>,
    message: String,
}

#[derive(Default)]
struct History {
    repo: PathBuf,
    base: String,
    tip: String,
    /// The commits of `base..tip`, and their ids in git's topological order, the newest first.
    commits: HashMap<String, Commit>,
    order: Vec<String>,
    /// Whether a commit older than the range is one of `base`'s own line; one `git` each, asked once.
    before: HashMap<String, bool>,
    /// `older..base` of an older commit, the commits that record an undo or a landing: one `git log` each, asked once.
    older: HashMap<String, Vec<(String, String)>>,
    /// What a commit the range cannot answer for brought: one `git` each, asked once.
    brought: HashMap<String, Vec<String>>,
}

impl History {
    /// The commits of the range that `from` holds, and whether it holds `base`; None where it is neither in the range nor `base`.
    fn reach(&self, from: &str) -> Option<(HashSet<&str>, bool)> {
        if from == self.base {
            return Some((HashSet::new(), true));
        }
        let (start, _) = self.commits.get_key_value(from)?;
        let (mut seen, mut next, mut base) = (HashSet::from([start.as_str()]), vec![start.as_str()], false);
        while let Some(at) = next.pop() {
            for parent in &self.commits.get(at)?.parents {
                base |= *parent == self.base;
                if self.commits.contains_key(parent) && seen.insert(parent) {
                    next.push(parent);
                }
            }
        }
        Some((seen, base))
    }
}

thread_local! {
    static HELD: RefCell<Option<History>> = const { RefCell::new(None) };
}

fn held<T>(repo: &Path, ask: impl FnOnce(&History) -> Option<T>) -> Option<T> {
    HELD.with_borrow(|h| h.as_ref().filter(|h| h.repo == repo).and_then(ask))
}

/// Read `base..tip` unless it is what is held already. A log that does not read, or does not name the tip, holds nothing new:
/// every question then goes to git as it would have.
pub(crate) fn hold(host: &mut dyn Host, repo: &Path, base: &str, tip: &str) {
    if !is_sha(base) || !is_sha(tip) || held(repo, |h| (h.base == base && h.tip == tip).then_some(())).is_some() {
        return;
    }
    let Ok(said) = git(host, repo, &["log", "--topo-order", "--format=%x01%H %P%x02%B", &format!("{base}..{tip}")]) else { return };
    let mut history = History { repo: repo.to_owned(), base: base.to_owned(), tip: tip.to_owned(), ..History::default() };
    for (ids, message) in rows(&said) {
        let mut ids = ids.split_whitespace().map(str::to_owned);
        let Some(sha) = ids.next().filter(|s| is_sha(s)) else { continue };
        history.order.push(sha.clone());
        history.commits.insert(sha, Commit { parents: ids.collect(), message: message.to_owned() });
    }
    if history.commits.contains_key(tip) {
        HELD.set(Some(history));
    }
}

/// `git merge-base --is-ancestor a b`, where the range proves it; `b` must be in it.
pub(crate) fn is_ancestor(host: &mut dyn Host, repo: &Path, a: &str, b: &str) -> Option<bool> {
    if !is_sha(a) {
        return None;
    }
    // Ok: the range answers. Err: `a` is older than the range, so whether base holds it decides; with that, if it is known.
    let ask = |h: &History| {
        if !h.commits.contains_key(b) {
            return None;
        }
        let (reach, holds_base) = h.reach(b)?;
        if h.commits.contains_key(a) {
            return Some(Ok(reach.contains(a)));
        }
        if a == h.base {
            return Some(Ok(holds_base));
        }
        Some(Err((h.base.clone(), holds_base, h.before.get(a).copied())))
    };
    let (base, holds_base, known) = match held(repo, ask)? {
        Ok(answer) => return Some(answer),
        Err(older) => older,
    };
    let before = match known {
        Some(before) => before,
        None => {
            let words = ["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", &repo.display().to_string(), "merge-base", "--is-ancestor", a, &base].map(str::to_owned);
            let before = match host.run(&words, repo).0 {
                0 => true,
                1 => false,
                _ => return None,
            };
            HELD.with_borrow_mut(|h| h.as_mut().map(|h| h.before.insert(a.to_owned(), before)));
            before
        }
    };
    // One that base does not hold, and the range does not name, is not under anything of it.
    match before {
        false => Some(false),
        true => holds_base.then_some(true),
    }
}

/// The commits of `head..tip` that can say an undo, with their messages, the newest first: `git log --topo-order head..tip`,
/// where `marks` are the grep lines the caller looks for. A `head` older than the range is under all of it: what the range
/// holds under `tip`, then `head..base`, which no commit of main changes.
pub(crate) fn since(host: &mut dyn Host, repo: &Path, head: &str, tip: &str, marks: [&str; 2]) -> Option<Vec<(String, String)>> {
    let (mut said, base, known) = held(repo, |h| {
        let (of, holds_base) = h.reach(tip)?;
        let under = match h.reach(head) {
            Some((under, true)) => Some(under),
            Some(_) => return None,
            None if holds_base && h.before.get(head) == Some(&true) => None,
            None => return None,
        };
        let said: Vec<(String, String)> = h.order.iter().filter(|c| of.contains(c.as_str()) && !under.as_ref().is_some_and(|u| u.contains(c.as_str())))
            .map(|c| (c.clone(), h.commits[c].message.clone())).collect();
        Some((said, under.is_none().then(|| h.base.clone()), h.older.get(head).cloned()))
    })?;
    let Some(base) = base else { return Some(said) };
    let older = match known {
        Some(older) => older,
        None => {
            let older = rows(&git(host, repo, &["log", "--topo-order", "--format=%x01%H%x02%B", &format!("--grep=^{}", marks[0]), &format!("--grep=^{}", marks[1]), &format!("{head}..{base}")]).ok()?)
                .map(|(sha, message)| (sha.to_owned(), message.to_owned())).collect::<Vec<_>>();
            HELD.with_borrow_mut(|h| h.as_mut().map(|h| h.older.insert(head.to_owned(), older.clone())));
            older
        }
    };
    said.extend(older);
    Some(said)
}

/// The rows of a `%x01<ids>%x02<message>` log.
fn rows(said: &str) -> impl Iterator<Item = (&str, &str)> {
    said.split('\u{1}').filter_map(|row| row.split_once('\u{2}')).map(|(ids, message)| (ids, message.trim_end()))
}

/// `git rev-list --first-parent head..tip`.
pub(crate) fn first_parents(repo: &Path, head: &str, tip: &str) -> Option<String> {
    held(repo, |h| {
        let (reach, true) = h.reach(head)? else { return None };
        let mut line = Vec::new();
        let mut at = h.commits.get_key_value(tip)?.0.as_str();
        while let Some(commit) = h.commits.get(at).filter(|_| !reach.contains(at)) {
            line.push(at);
            let Some(parent) = commit.parents.first() else { break };
            at = parent;
        }
        Some(line.join("\n"))
    })
}

/// `git rev-list base..head` for the held base.
pub(crate) fn carried(repo: &Path, base: &str, head: &str) -> Option<String> {
    held(repo, |h| {
        if h.base != base {
            return None;
        }
        let (reach, _) = h.reach(head)?;
        Some(h.order.iter().filter(|c| reach.contains(c.as_str())).map(String::as_str).collect::<Vec<_>>().join("\n"))
    })
}

/// `git rev-list commit^..commit`: what a commit brought to its first parent. One this repository does not know brought nothing.
pub(crate) fn brought(host: &mut dyn Host, repo: &Path, commit: &str) -> Vec<String> {
    let kept = held(repo, |h| {
        h.brought.get(commit).cloned().or_else(|| {
            let first = h.commits.get(commit)?.parents.first()?;
            let (under, true) = h.reach(first)? else { return None };
            let (of, _) = h.reach(commit)?;
            Some(h.order.iter().filter(|c| of.contains(c.as_str()) && !under.contains(c.as_str())).cloned().collect())
        })
    });
    kept.unwrap_or_else(|| {
        let said = git(host, repo, &["rev-list", &format!("{commit}^..{commit}")]);
        let brought: Vec<String> = said.map(|l| l.lines().map(str::to_owned).collect()).unwrap_or_default();
        HELD.with_borrow_mut(|h| h.as_mut().filter(|h| h.repo == repo).map(|h| h.brought.insert(commit.to_owned(), brought.clone())));
        brought
    })
}

/// A held commit's message, as `git log -1 --format=%B` says it.
pub(crate) fn message(repo: &Path, commit: &str) -> Option<String> {
    held(repo, |h| h.commits.get(commit).map(|c| c.message.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Git(usize);
    impl Host for Git {
        fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
            self.0 += 1;
            let out = Command::new(&argv[0]).args(&argv[1..]).current_dir(cwd).output().expect("git runs");
            (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
        }
        fn sleep(&mut self, _: u64) {}
        crate::front_process!(none);
    }

    fn says(repo: &Path, words: &[&str]) -> (i32, String) {
        let out = Command::new("git").arg("-C").arg(repo).args(words).env("GIT_CONFIG_GLOBAL", "/dev/null").output().expect("git runs");
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// danger: revert: an answer from the read range that git would not give puts a taken-out commit live.
    /// Every answer it gives is git's own, on a main with a merged lane, a revert and a lane cut before the base.
    #[test]
    fn every_answer_of_the_read_range_is_the_one_git_gives() {
        let repo = std::env::temp_dir().join(format!("follow-history-{}", std::process::id()));
        std::fs::create_dir_all(&repo).unwrap();
        let git_ = |words: &[&str]| {
            let all = [&["-c", "user.name=t", "-c", "user.email=t@example.invalid"], words].concat();
            let (code, out) = says(&repo, &all);
            assert_eq!(code, 0, "git {words:?}");
            out
        };
        let commit = |m: &str| { git_(&["commit", "-q", "--allow-empty", "-m", m]); git_(&["rev-parse", "HEAD"]) };
        let merge = |lane: &str| { git_(&["merge", "-q", "--no-ff", "-m", "land the lane", lane]); git_(&["rev-parse", "HEAD"]) };
        git_(&["init", "-q", "-b", "main", "."]);
        let first = commit("first");
        git_(&["checkout", "-q", "-b", "old-lane"]);
        let old_lane = commit("cut before the base");
        git_(&["checkout", "-q", "main"]);
        let base = commit("base");
        let one = commit("one");
        git_(&["checkout", "-q", "-b", "lane"]);
        let in_lane = commit("in the lane");
        git_(&["checkout", "-q", "main"]);
        let two = commit("two");
        let merged = merge("lane");
        let late = merge("old-lane");
        let undone = commit(&format!("undo\n\nThis reverts commit {one}."));
        let tip = commit("tip");
        let all = [&first, &old_lane, &base, &one, &in_lane, &two, &merged, &late, &undone, &tip];
        let range = [&one, &in_lane, &two, &merged, &old_lane, &late, &undone, &tip];
        let mut host = Git(0);
        hold(&mut host, &repo, &base, &tip);
        let marks = ["This reverts commit ", "Land-Record: "];
        let (mut answered, mut older) = (0, 0);
        for b in range {
            for a in all {
                if let Some(answer) = is_ancestor(&mut host, &repo, a, b) {
                    assert_eq!(answer, says(&repo, &["merge-base", "--is-ancestor", a, b]).0 == 0, "is {a} under {b}");
                    answered += 1;
                }
            }
            assert_eq!(message(&repo, b).unwrap(), says(&repo, &["log", "-1", "--format=%B", b]).1);
            let sorted = |mut v: Vec<String>| { v.sort(); v };
            let lines = |s: String| sorted(s.lines().map(str::to_owned).collect());
            assert_eq!(lines(carried(&repo, &base, b).unwrap()), lines(says(&repo, &["rev-list", &format!("{base}..{b}")]).1), "{b}");
            assert_eq!(sorted(brought(&mut host, &repo, b)), lines(says(&repo, &["rev-list", &format!("{b}^..{b}")]).1), "brought by {b}");
            if let Some(since) = since(&mut host, &repo, b, &tip, marks) {
                assert_eq!(sorted(since.into_iter().map(|(c, _)| c).collect()), lines(says(&repo, &["rev-list", &format!("{b}..{tip}")]).1), "since {b}");
                assert_eq!(first_parents(&repo, b, &tip).unwrap(), says(&repo, &["rev-list", "--first-parent", &format!("{b}..{tip}")]).1, "line since {b}");
            }
            // A commit older than the range: what says an undo after it is the same.
            let undoes = lines(says(&repo, &["log", "--format=%H", "--grep=^This reverts commit ", &format!("{first}..{b}")]).1);
            if let Some(since) = since(&mut host, &repo, &first, b, marks) {
                assert_eq!(sorted(since.into_iter().filter(|(_, m)| m.contains(marks[0])).map(|(c, _)| c).collect()), undoes, "undos of {b} after {first}");
                older += 1;
            }
        }
        assert!(answered > all.len() * range.len() * 3 / 4, "{answered} answered without git: the range answers nearly all");
        assert!(older > range.len() / 2, "{older} commits asked after one older than the range");
        assert!(host.0 < 16, "{} processes for {} questions", host.0, all.len() * range.len());
        let _ = std::fs::remove_dir_all(&repo);
    }
}
