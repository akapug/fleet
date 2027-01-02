//! The commits D asks for and main never had, made by the same merge that lets a change in.

use crate::enter_merge::{Merge, Merger, Take, oid};
use crate::kinds::{Fault, Landed, LineCounts, Oid, Place, TestId};
use crate::take_out::{Made, Trees};
use fleetd_infra::glob::glob_matches;

impl Merger {
    /// Every file of it is on this head as it was before it, so there is nothing to take out. The merge alone does not know:
    /// it takes a file that one change removed and a like one that another change brought for one file that moved, and says a
    /// mended change clashes with a stranger's file. Only a move that one change made is one, and that the merge follows.
    fn nothing_left(&self, l: &Landed, head: &Oid) -> Result<bool, String> {
        let mine = self.between(&l.place.parent, &l.place.commit)?;
        if !self.between(&l.place.parent, head)?.is_disjoint(&mine) {
            return Ok(false);
        }
        let since = format!("{}..{head}", l.place.commit);
        let moves = self.git(&["-c", "core.quotePath=true", "log", "--first-parent", "-m", "--find-renames", "--diff-filter=R", "--name-status", "--format=", "--no-show-signature", &since])?;
        Ok(!moves.lines().any(|m| m.split('\t').nth(1).is_some_and(|from| mine.contains(from))))
    }
}

impl Trees for Merger {
    fn place(&self, commit: &Oid) -> Result<Place, Fault> {
        let text = self.git(&["log", "-1", "--no-show-signature", "--format=%T %P", commit.as_str(), "--"]).map_err(Fault)?;
        let mut words = text.split(' ').map(|w| Oid::try_from(w.to_string()));
        let tree = words.next().transpose().map_err(Fault)?.ok_or_else(|| Fault(format!("no commit {commit}")))?;
        // The first commit of all stands on itself.
        let parent = words.next().and_then(Result::ok).unwrap_or_else(|| commit.clone());
        Ok(Place { commit: commit.clone(), tree, parent })
    }

    fn without(&self, head: &Place, out: &[&Landed]) -> Result<Made, Fault> {
        let mut now = head.clone();
        for l in out {
            if self.nothing_left(l, &now.commit).map_err(Fault)? {
                continue;
            }
            let take = Take {
                tip: l.place.parent.clone(),
                over: Some(l.place.commit.clone()),
                joins_history: false,
                message: format!("a trial without {}", l.change.0),
            };
            match self.merge(&now.commit, &take) {
                Merge::Clean(m) => now = m.place,
                Merge::Conflict(clashes) => return Ok(Made::Clash(clashes.into_keys().collect())),
                // Nothing of it is left on this head.
                Merge::AlreadyIn => {}
                Merge::Unknown(why) => return Err(Fault(why)),
            }
        }
        Ok(Made::Place(now))
    }

    fn with(&self, older: &Place, one: &Landed) -> Result<Made, Fault> {
        let take = Take {
            tip: one.place.commit.clone(),
            over: Some(one.place.parent.clone()),
            joins_history: false,
            message: format!("a trial with {}", one.change.0),
        };
        match self.merge(&older.commit, &take) {
            Merge::Clean(m) => Ok(Made::Place(m.place)),
            Merge::Conflict(clashes) => Ok(Made::Clash(clashes.into_keys().collect())),
            Merge::AlreadyIn => Ok(Made::Place(older.clone())),
            Merge::Unknown(why) => Err(Fault(why)),
        }
    }

    fn only_tests(&self, one: &Landed, tests_at: &[String]) -> Result<bool, Fault> {
        if tests_at.is_empty() {
            return Ok(false);
        }
        let files = self.between(&one.place.parent, &one.place.commit).map_err(Fault)?;
        Ok(!files.is_empty() && files.iter().all(|p| tests_at.iter().any(|at| glob_matches(p, at))))
    }

    /// The words of a test are the file its name ends in, where there is one at the newest of these, else the last part of its
    /// name. A git that fails reads as "not there": that is one bad guess, and the lists are asked anyway.
    fn born(&self, came: &[Landed], test: &TestId) -> Option<usize> {
        let newest = &came.last()?.place.commit;
        let there = |at: &Oid, path: &str| self.git(&["cat-file", "-e", &format!("{at}:{path}")]).is_ok();
        let parts: Vec<&str> = test.name().split('/').collect();
        let file = (0..parts.len().saturating_sub(1)).map(|i| parts[i..].join("/")).find(|path| there(newest, path));
        let word = test.name().rsplit(['/', ':']).next()?;
        let holds = |at: &Oid| match &file {
            Some(path) => there(at, path),
            None => self.git(&["grep", "-q", "-w", "-F", "-e", word, at.as_str(), "--", ".", ":(exclude,glob)**/vendor/**"]).is_ok(),
        };
        Some(came.partition_point(|l| !holds(&l.place.commit))).filter(|at| *at < came.len())
    }

    fn tests_alone(&self, one: &Landed, tests_at: &[String]) -> Result<Option<Place>, Fault> {
        let (commit, parent) = (&one.place.commit, &one.place.parent);
        let (tests, product): (Vec<String>, Vec<String>) = self.between(parent, commit).map_err(Fault)?.into_iter().partition(|p| tests_at.iter().any(|at| glob_matches(p, at)));
        if tests.is_empty() || product.is_empty() {
            return Ok(None);
        }
        let mut back = Vec::new();
        for path in &product {
            let was = self.git(&["ls-tree", "--format=%(objectmode) %(objectname)", parent.as_str(), "--", &format!(":(literal){path}")]).map_err(Fault)?;
            // Not there before it: mode 0 takes the entry out.
            let was = if was.is_empty() { format!("0 {}", "0".repeat(parent.as_str().len())) } else { was };
            back.push(format!("{was}\t{path}\0").into_bytes());
        }
        let tree = self.with_entries(&one.place.tree, &back).map_err(Fault)?;
        let made = self.git(&["commit-tree", tree.as_str(), "-p", parent.as_str(), "-m", &format!("the tests of {} without its other files", one.change.0)]).map_err(Fault)?;
        Ok(Some(Place { commit: oid(&made).map_err(Fault)?, tree, parent: parent.clone() }))
    }
    fn lines(&self, change: &Landed) -> Option<String> {
        self.changed_lines(&change.place)
    }
}

impl Merger {
    /// Whether this take-out holds nothing but `gone` reversed: its tree is its parent's with what `gone` did to `before`
    /// (the main right under it) undone, so no line in it is one that main did not hold then or does not hold now. A clash, a
    /// line more or a git that fails is no.
    pub(crate) fn only_takes_out(&self, made: &Place, gone: &Oid, before: &Oid) -> bool {
        // `--merge-base` is Git 2.40; two commits over it ask every git the same (enter_merge::over_sides).
        let Ok((a, b)) = self.over_sides(&made.parent, before, gone) else { return false };
        self.git(&["merge-tree", "--write-tree", a.as_str(), b.as_str()]).is_ok_and(|tree| tree == made.tree.as_str())
    }

    /// So many lines this commit adds to these files.
    pub(crate) fn lines_added(&self, of: &Place, files: &[String]) -> Result<u64, String> {
        let mut args = vec!["--literal-pathspecs", "diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--numstat", of.parent.as_str(), of.commit.as_str(), "--"];
        args.extend(files.iter().map(String::as_str));
        Ok(self.git(&args)?.lines().filter_map(|l| l.split('\t').next()?.parse::<u64>().ok()).sum())
    }

    /// The lines this commit added and took away. None: not known, and only the order of a search hangs on it.
    pub(crate) fn changed_lines(&self, of: &Place) -> Option<String> {
        let text = self.git(&["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--unified=0", of.parent.as_str(), of.commit.as_str(), "--"]).ok()?; // fail-open-allow: only the order of the search hangs on it
        let changed = |l: &&str| l.starts_with(['+', '-']) && !l.starts_with("+++ ") && !l.starts_with("--- ");
        Some(text.lines().filter(changed).collect::<Vec<_>>().join("\n"))
    }

    /// How many lines this change added and took away, split by whether each file it lands in is a test. One `git diff
    /// --numstat` over the merge the engine already has, so no new git call per file. None where Git does not answer.
    pub(crate) fn line_counts(&self, of: &Place) -> Option<LineCounts> {
        let text = self.git(&["-c", "core.quotePath=false", "--literal-pathspecs", "diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--numstat", of.parent.as_str(), of.commit.as_str(), "--"]).ok()?; // fail-open-allow: only the answer's one clause hangs on it
        let mut counts = LineCounts { tests: (0, 0), code: (0, 0) };
        for line in text.lines() {
            // A numstat line is `added<TAB>removed<TAB>path`; a binary file shows `-  -  path`.
            let mut cols = line.split('\t');
            let (Some(added), Some(removed), Some(path)) = (cols.next(), cols.next(), cols.next()) else { continue };
            let (added, removed) = (added.parse::<u64>().ok(), removed.parse::<u64>().ok());
            let (Some(added), Some(removed)) = (added, removed) else { continue };
            let slot = if is_test_path(path) { &mut counts.tests } else { &mut counts.code };
            slot.0 += added;
            slot.1 += removed;
        }
        Some(counts)
    }
}

/// Whether a path this change lands in is a test: under a `tests/`/`test/`/`__tests__/` folder, or named as a test in
/// Rust, Go, Python, JS/TS or shell (`*_test.rs`, `*_tests.rs`, `tests.rs`, `*_test.go`, `test_*.py`, `*_test.py`,
/// `*_tests.py`, `*_test.js`, `*_tests.js`, `*.test.*`, `*.spec.*`, `*-test`). A cheap tell from the path alone, so the
/// count needs no read of each file.
fn is_test_path(path: &str) -> bool {
    if path.split('/').any(|part| matches!(part, "tests" | "test" | "__tests__")) {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "tests.rs"
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.go")
        || (name.starts_with("test_") && name.ends_with(".py"))
        || name.ends_with("_test.py")
        || name.ends_with("_tests.py")
        || name.ends_with("_test.js")
        || name.ends_with("_tests.js")
        || name.ends_with("-test")
        || matches!(
            name.rsplit_once('.'),
            Some((stem, "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs"))
                if stem.ends_with(".test") || stem.ends_with(".spec")
        )
}

#[cfg(test)]
mod only_takes_out {
    use crate::enter_merge::{Merger, Repo, oid};
    use crate::kinds::Place;

    /// danger: secret: a take-out with a line woven in is passed unread as if it only gave back what its landing took away
    #[test]
    fn a_line_woven_into_a_take_out_is_not_taken_for_one_that_comes_back() {
        let root = std::env::temp_dir().join(format!("land-takes-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&root).args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            oid(String::from_utf8_lossy(&out.stdout).trim()).ok()
        };
        let commit = |text: &str| {
            std::fs::write(root.join("a"), text).unwrap();
            git(&["add", "a"]);
            git(&["commit", "-qm", "c"]);
            git(&["rev-parse", "HEAD"]).unwrap()
        };
        git(&["init", "-q"]);
        let before = commit("one\ntwo\n");
        let gone = commit("one\n");
        let made = |text: &str| {
            git(&["checkout", "-q", "--detach", gone.as_str()]);
            let commit = commit(text);
            Place { tree: git(&["rev-parse", "HEAD^{tree}"]).unwrap(), commit, parent: gone.clone() }
        };
        let trees = Merger::new(Repo { store: root.join(".git"), remote: None, trunk: "main".into(), joins: Default::default(), guard: None, name: "t".into(), email: "t@example.invalid".into(), swaps: 1 });
        assert!(trees.only_takes_out(&made("one\ntwo\n"), &gone, &before));
        assert!(!trees.only_takes_out(&made("one\ntwo\nthree\n"), &gone, &before));
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: Go, Python, JS/TS and shell tests outside a tests/ folder were counted as product code in the landed answer.
    #[test]
    fn non_rust_test_files_count_as_tests_not_code() {
        for p in ["checks/exportdecides_test.go", "scripts/test_alpha.py", "pkg/a_test.py", "web/app.test.ts", "web/app.spec.js", "web/__tests__/a.js", "scripts/land-gate-test"] {
            assert!(super::is_test_path(p), "expected test path: {p}");
        }
        for p in ["checks/exportdecides.go", "scripts/test-workspace", "rust/src/lib.rs", "web/app.ts"] {
            assert!(!super::is_test_path(p), "expected code path: {p}");
        }
    }
}
