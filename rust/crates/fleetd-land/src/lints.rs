//! What the log says of the lints of main's own heads.
//!
//! They were part of every landing once and made each one wait. Now they are asked behind main: of the newest head that has
//! built, one question at a time, so the heads that came meanwhile share the next one. No change waits for them, none goes out
//! for them. A red is told once, to those whose changes landed since the lints last passed.

use crate::joined::Builds;
use crate::kinds::{Answer, ChangeId, Check, Landed, Oid};
use crate::log::{Entry, Event, LandedRef};
use std::collections::BTreeMap;

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Lints {
    pub read_to: u64,
    builds: Builds,
    said: BTreeMap<Oid, Said>,
}

/// What the answers about one head said.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct Said {
    passed: u32,
    failed: u32,
    /// The job of the last failure, when the first one ended, and when the last one began.
    job: String,
    since_ms: u64,
    #[serde(default)]
    last_began_ms: u64,
    #[serde(default)]
    runner: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Red<'a> {
    /// The first head they failed on since they passed.
    pub first: &'a Oid,
    pub job: &'a str,
    pub since_ms: u64,
    /// What landed after the head where they passed last, up to that one. Empty: they have never passed here.
    pub since: &'a [LandedRef],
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
    /// The paths each landing touched, 1-to-1 with `landed`: what the landing changed on main.
    pub landed_paths: Vec<Vec<String>>,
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
    /// How many failed answers this red rests on: 1 is one box so far, and a second box is being asked.
    pub failed: u32,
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
                    said.last_began_ms = said.last_began_ms.max(p.started_ms);
                    said.job.clone_from(&p.job);
                    said.runner.clone_from(&p.runner);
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

    /// Total failed answers across the current red stretch, matching [`RedOwned::failed`].
    fn red_stretch_failed(&self) -> u32 {
        let mut failed = 0;
        for (_, _, red, said) in self.answered().rev() {
            if !red {
                break;
            }
            failed += said.failed;
        }
        failed
    }

    /// The newest head that has built, when neither it nor a later one has an answer — or when the newest answer
    /// stands on it, has not passed, and the whole red stretch rests on one failed answer (so a silent second box
    /// or restart while it was out still gets a second look).
    pub fn owes(&self) -> Option<&Landed> {
        let (n, head) = self.newest_built()?;
        let needs = match self.answered().next_back() {
            None => true,
            Some((last, ..)) if last < n => true,
            Some((last, _, red, _)) if last == n && red && self.red_stretch_failed() == 1 => true,
            _ => false,
        };
        needs.then_some(head)
    }

    /// When `commit` is the newest built head owed a second look (single-failed red stretch standing on it),
    /// returns the runner of that first failed answer (may be empty if none was recorded).
    pub fn pending_second_runner(&self, commit: &Oid) -> Option<&str> {
        let (n, head) = self.newest_built()?;
        if &head.place.commit != commit {
            return None;
        }
        let (last, _, red, said) = self.answered().next_back()?;
        (last == n && red && self.red_stretch_failed() == 1).then_some(said.runner.as_str())
    }

    fn newest_built(&self) -> Option<(usize, &Landed)> {
        self.builds.line.iter().enumerate().rev().find(|(_, l)| self.builds.good(&l.place.commit)).map(|(n, l)| (n, &**l))
    }

    /// When the newest answer's run began, if the newest answer is a red.
    pub fn last_red_ms(&self) -> Option<u64> {
        self.answered().next_back().filter(|(_, _, red, _)| *red).map(|(_, _, _, said)| said.last_began_ms)
    }

    /// Whether their newest answer is a red.
    pub fn is_red(&self) -> bool {
        self.last_red_ms().is_some()
    }

    /// The red that stands now, from the first answer that failed since the last pass: of one head or of two. The second
    /// look is the correction, not the price of admission: a head that said both is no red, so a pass there ends it.
    pub fn red(&self) -> Option<Red<'_>> {
        let mut first = None;
        let mut from = None;
        let mut failed = 0;
        for (n, l, red, said) in self.answered().rev() {
            if !red {
                from = Some(n + 1);
                break;
            }
            first = Some((n, l, said));
            failed += said.failed;
        }
        let (n, l, said) = first.filter(|_| failed >= 1)?;
        let since = from.and_then(|from| self.builds.line.get(from..=n)).unwrap_or_default();
        Some(Red { first: &l.place.commit, job: &said.job, since_ms: said.since_ms, since })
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
        if failed < 1 || failed_runs.is_empty() {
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
        let map_paths = |start: Option<usize>, end: usize| -> Vec<Vec<String>> {
            start
                .and_then(|s| self.builds.line.get(s..=end))
                .unwrap_or_default()
                .iter()
                .map(|x| x.touched.paths.iter().cloned().collect())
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
                landed_paths: map_paths(prev_end, n),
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
            failed,
        })
    }

}

/// The source file one word of a diagnostic names, with the line where it says one (`FILE`, `FILE:LINE`, `FILE:LINE:COL`).
pub fn named_file(word: &str) -> Option<(&str, Option<usize>)> {
    let tok = word.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '\'' | '"' | ',' | ';' | ':'));
    if tok.contains("://") {
        return None;
    }
    // An absolute path starts with `/`, which `split(':')` reads as an empty first word: drop it.
    let mut parts = tok.split(':').collect::<Vec<_>>();
    if parts.first() == Some(&"") {
        parts.remove(0);
    }
    let (path, line) = match parts.as_slice() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{ChangeId, Place, Proof};

    /// danger: reached-people: the lints fell out of landing, and four reds of three authors stood on main for hours with nobody told
    #[test]
    fn a_red_names_what_landed_since_the_lints_passed_and_ends_when_the_second_look_passes() {
        let oid = |c: char| Oid::try_from(c.to_string().repeat(40)).unwrap();
        let place = |c: char| Place { commit: oid(c), tree: oid(c), parent: oid('f') };

        let landed = |c: char, author: &str| Event::Landed(Landed { change: ChangeId(c.into()), author: author.into(), place: place(c), touched: Default::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None });
        let said = |c: char, answer: Answer| Event::Answered(Proof { check: Check::Lints, place: place(c), answer, inputs: None, runner: "box".into(), job: "j".into(), started_ms: 0, ended_ms: 0, core_ms: 0 , tests_ms: 0 });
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
        // One failure is a red at once: the second look is the correction, and the news does not wait for it.
        tell(&mut lints, said('c', Answer::Failed));
        assert!(lints.is_red(), "one failed answer already makes the check red");
        assert_eq!(lints.red().map(|r| r.first), Some(&oid('c')), "the first failed answer names the red");
        // One that comes after a red is not named for it, and the red stays the same one.
        tell(&mut lints, landed('d', "dan"));
        tell(&mut lints, said('d', Answer::Failed));
        let red = lints.red().unwrap();
        assert_eq!((red.first, red.since.iter().map(|l| l.author.as_str()).collect::<Vec<_>>()), (&oid('c'), vec!["bob", "cid"]));
        let owned = lints.red_owned().unwrap();
        assert_eq!(owned.runs.len(), 2);
        assert_eq!((&owned.runs[0].commit, owned.runs[0].landed.iter().map(|(_, a)| a.as_str()).collect::<Vec<_>>()), (&oid('c'), vec!["bob", "cid"]));
        assert_eq!((&owned.runs[1].commit, owned.runs[1].landed.iter().map(|(_, a)| a.as_str()).collect::<Vec<_>>()), (&oid('d'), vec!["dan"]));
        assert_eq!(owned.failed, 2, "two boxes failed, so the red rests on two");
        // A head that said both is no red: the second look passing ends the red by itself.
        tell(&mut lints, said('d', Answer::Passed));
        assert!(lints.red().is_none() && !lints.is_red(), "a pass on the same head ends the red");
        tell(&mut lints, landed('e', "eve"));
        tell(&mut lints, said('e', Answer::Passed));
        assert!(lints.red().is_none() && !lints.is_red());
        // An answer that is not answered rests nothing, and the next head's red is the first of its own.
        tell(&mut lints, landed('1', "fay"));
        tell(&mut lints, said('1', Answer::NotAnswered("the box went".into())));
        assert!(!lints.is_red(), "an answer that is not answered is no red");
        tell(&mut lints, landed('2', "gus"));
        tell(&mut lints, said('2', Answer::Failed));
        assert_eq!(lints.red().map(|r| r.first), Some(&oid('2')), "the head that failed is the red");
        assert_eq!(lints.red_owned().map(|r| r.failed), Some(1), "one box so far");
        assert_eq!(lints.owes().map(|l| &l.place.commit), Some(&oid('2')), "a single-failed red stretch owes a second look on the newest built head");
        assert_eq!(lints.pending_second_runner(&oid('2')), Some("box"));
        // A second failed answer on the same head stops asking it again.
        tell(&mut lints, said('2', Answer::Failed));
        assert_eq!(lints.red_owned().map(|r| r.failed), Some(2));
        assert!(lints.owes().is_none(), "two failed answers on the same head must not be asked again");
        assert!(lints.pending_second_runner(&oid('2')).is_none());
        // Start a fresh green, then a single failure on head 4, then head 5 lands and also fails once:
        // whole stretch has failed == 2, so head 5 is not re-asked even though head 5 alone has failed == 1.
        tell(&mut lints, landed('3', "hal"));
        tell(&mut lints, said('3', Answer::Passed));
        assert!(lints.owes().is_none());
        tell(&mut lints, landed('4', "ivy"));
        tell(&mut lints, said('4', Answer::Failed));
        assert_eq!(lints.owes().map(|l| &l.place.commit), Some(&oid('4')));
        assert_eq!(lints.pending_second_runner(&oid('4')), Some("box"));
        tell(&mut lints, landed('5', "jay"));
        assert_eq!(lints.owes().map(|l| &l.place.commit), Some(&oid('5')), "a newer built head goes first");
        assert!(lints.pending_second_runner(&oid('5')).is_none(), "fresh head has no prior runner to exclude");
        tell(&mut lints, said('5', Answer::Failed));
        assert_eq!(lints.red_owned().map(|r| r.failed), Some(2));
        assert!(lints.owes().is_none(), "stretch with two failures across two heads must not re-ask the newest head");
        assert!(lints.pending_second_runner(&oid('5')).is_none());
        // Existing checkpoints without `runner` in `Said` deserialize cleanly with `runner == ""`.
        let legacy: Said = serde_json::from_str(r#"{"passed":0,"failed":1,"job":"j","since_ms":1}"#).unwrap();
        assert_eq!(legacy.runner, "");
    }
}
