//! What the log says of the lints of main's own heads.
//!
//! They were part of every landing once and made each one wait. Now they are asked behind main: of the newest head that has
//! built, one question at a time, so the heads that came meanwhile share the next one. No change waits for them, none goes out
//! for them. A red is told once, to those whose changes landed since the lints last passed.

use crate::joined::Builds;
use crate::kinds::{Answer, ChangeId, Check, Landed, Oid};
use crate::log::{Entry, Event, LandedRef};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct Lints {
    pub read_to: u64,
    builds: Builds,
    said: BTreeMap<Oid, Said>,
}

/// What the answers about one head said.
#[derive(Debug, Default)]
struct Said {
    passed: u32,
    failed: u32,
    /// The job of the last failure, and when the first and last ones ended.
    job: String,
    since_ms: u64,
    last_failed_ms: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Red<'a> {
    /// The first head they failed on since they passed.
    pub first: &'a Oid,
    pub job: &'a str,
    pub since_ms: u64,
    /// What landed after the head where they passed last, up to that one. Empty: they have never passed here.
    pub since: &'a [LandedRef],
    /// The newest failed answer's commit and job, when the red stretch has more than one.
    /// `first` is where the red began; this is where it stands now.
    pub newest_commit: &'a Oid,
    pub newest_job: &'a str,
}

/// One failed head in the current red stretch, with what landed after the prior answered head up to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedRun {
    pub commit: Oid,
    pub job: String,
    /// `(change_id, author)` of what landed after the previous answered head up to `commit`.
    /// Empty for the first run when the check has never passed here (matching `RedOwned::since`).
    pub landed: Vec<(ChangeId, String)>,
    /// Main-line landed commits in the same order as `landed` (1-to-1 with `landed`).
    pub landed_commits: Vec<Oid>,
}

/// Owned snapshot of [`Red`], for watchers sharing [`crate::heads`] incremental state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedOwned {
    pub first: Oid,
    pub job: String,
    pub since_ms: u64,
    /// `(change_id, author)` of what landed since the lints last passed.
    pub since: Vec<(ChangeId, String)>,
    /// The newest failed answer's commit and job.
    pub newest_commit: Oid,
    pub newest_job: String,
    /// Failed heads in this red stretch, oldest to newest, each with what landed since the prior answered head.
    pub runs: Vec<RedRun>,
}

impl Lints {
    pub fn read(&mut self, entries: &[Entry]) {
        self.builds.read(entries);
        for e in entries.iter().filter(|e| e.seq > self.read_to) {
            let Event::Answered(p) = &e.event else { continue };
            if p.check != Check::Lints {
                continue;
            }
            let said = self.said.entry(p.place.commit.clone()).or_default();
            match p.answer {
                Answer::Passed => said.passed += 1,
                Answer::Failed => {
                    if said.failed == 0 {
                        said.since_ms = e.at_ms;
                    }
                    said.failed += 1;
                    said.last_failed_ms = said.last_failed_ms.max(e.at_ms);
                    said.job.clone_from(&p.job);
                }
                Answer::NotAnswered(_) => {}
            }
        }
        self.read_to = entries.last().map_or(self.read_to, |e| e.seq.max(self.read_to));
    }

    /// Main's heads with an answer, the oldest first. One that said both is no red.
    fn answered(&self) -> impl DoubleEndedIterator<Item = (usize, &Landed, bool, &Said)> {
        self.builds.line.iter().enumerate().filter_map(|(n, l)| {
            let said = self.said.get(&l.place.commit).filter(|s| s.passed + s.failed > 0)?;
            Some((n, &**l, said.passed == 0, said))
        })
    }

    /// The newest head that has built, when neither it nor a later one has an answer.
    pub fn owes(&self) -> Option<&Landed> {
        let (n, head) = self.newest_built()?;
        self.answered().next_back().is_none_or(|(last, ..)| last < n).then_some(head)
    }

    fn newest_built(&self) -> Option<(usize, &Landed)> {
        self.builds.line.iter().enumerate().rev().find(|(_, l)| self.builds.good(&l.place.commit)).map(|(n, l)| (n, &**l))
    }

    /// Once the landings after the newest answered head, up to the one that is owed, have changed a file of every finding in
    /// `named`: the one that completed this, with the path. A take-out is a landing. None while one finding's files stand as they
    /// were, for the check cannot pass then. A name may leave out leading folders, as Cargo leaves out `rust/`.
    pub fn touching<'a>(&'a self, named: &BTreeSet<BTreeSet<String>>) -> Option<(&'a Landed, &'a str)> {
        let (last, ..) = self.answered().next_back()?;
        let (owed, _) = self.newest_built()?;
        let is = |path: &str, name: &str| path.strip_suffix(name).is_some_and(|before| before.is_empty() || before.ends_with('/'));
        let mut left: Vec<_> = named.iter().collect();
        self.builds.line.get(last + 1..=owed)?.iter().find_map(|l| {
            let hit = |files: &BTreeSet<String>| l.touched.paths.iter().find(|path| files.iter().any(|name| is(path, name)));
            let path = left.iter().find_map(|files| hit(files))?;
            left.retain(|files| hit(files).is_none());
            left.is_empty().then_some((&**l, path.as_str()))
        })
    }

    /// When the newest answer failed, if the newest answer is a red.
    pub fn last_red_ms(&self) -> Option<u64> {
        self.answered().next_back().filter(|(_, _, red, _)| *red).map(|(_, _, _, said)| said.last_failed_ms)
    }

    /// Whether their newest answer is a red.
    pub fn is_red(&self) -> bool {
        self.last_red_ms().is_some()
    }

    /// The red that stands now, once two answers since the last pass failed: of one head or of two.
    pub fn red(&self) -> Option<Red<'_>> {
        let mut first = None;
        let mut newest = None;
        let mut from = None;
        let mut failed = 0;
        for (n, l, red, said) in self.answered().rev() {
            if !red {
                from = Some(n + 1);
                break;
            }
            if newest.is_none() {
                newest = Some((l, said));
            }
            first = Some((n, l, said));
            failed += said.failed;
        }
        let (n, l, said) = first.filter(|_| failed > 1)?;
        let since = from.and_then(|from| self.builds.line.get(from..=n)).unwrap_or_default();
        // The walk is reversed, so `newest` holds the newest failed answer: where the red
        // STANDS now. `first` is where it BEGAN, which is not the same commit once the
        // check has gone red twice on different code.
        let newest = newest.take().expect("first is set, so newest is set");
        Some(Red { first: &l.place.commit, job: &said.job, since_ms: said.since_ms, since,
                   newest_commit: &newest.0.place.commit, newest_job: &newest.1.job })
    }

    /// Owned copy of [`Self::red`], including every failed head in this red stretch and its landing window.
    pub fn red_owned(&self) -> Option<RedOwned> {
        let mut from = None;
        let mut failed = 0;
        let mut failed_runs = Vec::new();
        for (n, l, red, said) in self.answered().rev() {
            if !red {
                from = Some(n + 1);
                break;
            }
            failed_runs.push((n, l, said));
            failed += said.failed;
        }
        if failed <= 1 || failed_runs.is_empty() {
            return None;
        }
        failed_runs.reverse();
        let (first_n, first_l, first_said) = failed_runs[0];
        let (_, newest_l, newest_said) = *failed_runs.last().expect("failed_runs is non-empty");
        let map_slice = |start: Option<usize>, end: usize| -> Vec<(ChangeId, String)> {
            start
                .and_then(|s| self.builds.line.get(s..=end))
                .unwrap_or_default()
                .iter()
                .map(|x| (x.change.clone(), x.author.clone()))
                .collect()
        };
        let map_commits = |start: Option<usize>, end: usize| -> Vec<Oid> {
            start
                .and_then(|s| self.builds.line.get(s..=end))
                .unwrap_or_default()
                .iter()
                .map(|x| x.place.commit.clone())
                .collect()
        };
        let since = map_slice(from, first_n);
        let mut runs = Vec::with_capacity(failed_runs.len());
        let mut prev_end = from;
        for (n, l, said) in failed_runs {
            runs.push(RedRun {
                commit: l.place.commit.clone(),
                job: said.job.clone(),
                landed: map_slice(prev_end, n),
                landed_commits: map_commits(prev_end, n),
            });
            prev_end = Some(n + 1);
        }
        Some(RedOwned {
            first: first_l.place.commit.clone(),
            job: first_said.job.clone(),
            since_ms: first_said.since_ms,
            since,
            newest_commit: newest_l.place.commit.clone(),
            newest_job: newest_said.job.clone(),
            runs,
        })
    }

    pub(crate) fn approx_bytes(&self) -> u64 {
        (std::mem::size_of::<Self>()
            + self.builds.line.capacity() * std::mem::size_of::<LandedRef>()
            + self.said.len() * std::mem::size_of::<(Oid, Said)>()) as u64
    }
}

/// The source file one word of a diagnostic names, with the line where it says one (`FILE`, `FILE:LINE`, `FILE:LINE:COL`).
pub fn named_file(word: &str) -> Option<(&str, Option<usize>)> {
    let tok = word.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '\'' | '"' | ',' | ';' | ':'));
    if tok.contains("://") {
        return None;
    }
    let (path, line) = match tok.split(':').collect::<Vec<_>>().as_slice() {
        [p] => (*p, None),
        [p, l] => (*p, Some(*l)),
        [p, l, c] if !c.is_empty() && c.chars().all(|ch| ch.is_ascii_digit()) => (*p, Some(*l)),
        _ => return None,
    };
    let line = match line {
        Some(l) => Some(l.parse::<usize>().ok().filter(|&n| n > 0)?),
        None => None,
    };
    let path = path.strip_prefix("./").unwrap_or(path);
    let looks_like_path = !path.starts_with('-') && !path.contains(['{', '}']) && (path.contains('/') || path.contains('.'));
    looks_like_path.then_some((path, line))
}

/// For each finding in a red check's words that names files, those files. A finding is a compiler's `FILE:LINE` line, its
/// `--> FILE`, or a check's indented `CODE ...` line: what else the job printed names files of every kind and is not read.
pub fn named_files(words: &str) -> BTreeSet<BTreeSet<String>> {
    let finding = |l: &&str| {
        let Some(first) = l.split_whitespace().next() else { return false };
        first == "-->"
            || named_file(first).is_some_and(|(_, line)| line.is_some())
            || (l.starts_with("  ") && first.len() > 1 && first.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
    };
    let files = |l: &str| l.split_whitespace().filter_map(named_file).filter(|(p, _)| p.contains('/')).map(|(p, _)| p.to_owned()).collect::<BTreeSet<_>>();
    words.lines().filter(finding).map(files).filter(|f| !f.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{ChangeId, Place, Proof, Touched};

    /// danger: reached-people: the lints fell out of landing, and four reds of three authors stood on main for hours with nobody told
    #[test]
    fn a_red_names_what_landed_since_the_lints_passed_and_only_when_it_is_red_twice() {
        let oid = |c: char| Oid::try_from(c.to_string().repeat(40)).unwrap();
        let place = |c: char| Place { commit: oid(c), tree: oid(c), parent: oid('f') };
        let landed = |c: char, author: &str| Event::Landed(Landed { change: ChangeId(c.into()), author: author.into(), place: place(c), touched: Touched::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None });
        let said = |c: char, answer: Answer| Event::Answered(Proof { check: Check::Lints, place: place(c), answer, inputs: None, runner: "box".into(), job: "j".into(), started_ms: 0, ended_ms: 0, core_ms: 0 });
        let mut lints = Lints::default();
        let mut seq = 0;
        let mut tell = |lints: &mut Lints, event: Event| {
            seq += 1;
            lints.read(&[Entry::new(seq, 0, event)]);
        };
        tell(&mut lints, landed('a', "ann"));
        assert_eq!(lints.owes().map(|l| l.author.as_str()), Some("ann"));
        tell(&mut lints, said('a', Answer::Passed));
        assert!(lints.owes().is_none());
        for (c, author) in [('b', "bob"), ('c', "cid")] {
            tell(&mut lints, landed(c, author));
        }
        tell(&mut lints, said('c', Answer::Failed));
        assert!(lints.is_red() && lints.red().is_none(), "the box may be at fault");
        tell(&mut lints, said('c', Answer::Failed));
        // One that comes after a red is not named for it, and the red stays the same one.
        tell(&mut lints, landed('d', "dan"));
        tell(&mut lints, said('d', Answer::Failed));
        let red = lints.red().unwrap();
        assert_eq!((red.first, red.since.iter().map(|l| l.author.as_str()).collect::<Vec<_>>()), (&oid('c'), vec!["bob", "cid"]));
        let owned = lints.red_owned().unwrap();
        assert_eq!(owned.runs.len(), 2);
        assert_eq!((&owned.runs[0].commit, owned.runs[0].landed.iter().map(|(_, a)| a.as_str()).collect::<Vec<_>>()), (&oid('c'), vec!["bob", "cid"]));
        assert_eq!((&owned.runs[1].commit, owned.runs[1].landed.iter().map(|(_, a)| a.as_str()).collect::<Vec<_>>()), (&oid('d'), vec!["dan"]));
        tell(&mut lints, landed('e', "eve"));
        tell(&mut lints, said('e', Answer::Passed));
        assert!(lints.red().is_none() && !lints.is_red());
        // The second look had no answer: the next head's red is the second.
        for c in ['1', '2'] {
            tell(&mut lints, landed(c, "fay"));
            tell(&mut lints, said(c, Answer::Failed));
        }
        assert_eq!(lints.red().map(|r| r.first), Some(&oid('1')));
    }
}
