//! What came onto main past the door, and what the project's own look for secrets says of it.
//!
//! The door asks that look of each change before main has it. A merge by hand, or a push of another tool, has no such answer: the
//! engine writes its row under the commit's own name (`enter::Door::write_down`), and asks here, from the commit before to that
//! one. A red takes nothing out: a key that was public must be changed, and is not hidden by a revert. No answer is no pass:
//! it is asked again and is said for as long as it stands.

use crate::kinds::{Answer, Check, Oid, Place, Proof};
use crate::log::{Entry, Event, LandedRef};
use crate::words::{self, PastScan};
use std::collections::{BTreeMap, VecDeque};

/// One that nobody asked about within this long of its landing row is not asked any more: before this look was here pushes
/// came whose own tree has no such command yet. It is counted on the page.
const YOUNG_MS: u64 = 86_400_000;
/// A red stands on the page for this long. The room has had its row, and nothing says when a key was changed.
const RED_MS: u64 = 7 * 86_400_000;
const NAMED_SINCE_MS: u64 = 1_798_696_800_000;

/// So many of the newest passed looks are remembered until their commit lands. One forgotten is only asked again.
const PASSED: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Said {
    Nothing,
    /// No answer, and since when that is known.
    Silent(u64),
    Clean,
    /// When, the answer, and what the engine wrote of it. None: it ended before it had written that.
    Red(u64, Box<Proof>, Option<PastScan>),
}

#[derive(Debug, Default)]
pub struct Scans {
    pub read_to: u64,
    /// The first landing of a log is the main that the engine began on, and nobody pushed that past it.
    begun: bool,
    /// By the row of its landing.
    past: BTreeMap<u64, (u64, LandedRef, bool, Said)>,
    /// Commits whose look passed at their own place before their landing row: the door looked at the very commit that went in.
    passed: VecDeque<Oid>,
}

impl Scans {
    pub fn read(&mut self, entries: &[Entry]) {
        let read_to = self.read_to;
        for e in entries.iter().filter(|e| e.seq > read_to) {
            match &e.event {
                Event::Landed(l) => {
                    let came_past = std::mem::replace(&mut self.begun, true) && l.undoes.is_none() && l.change.0 == l.place.commit.as_str();
                    let swapped = e.at_ms >= NAMED_SINCE_MS
                        && l.undoes.is_none()
                        && l.looked_at.is_none()
                        && l.waited.iter().any(|w| w.on == crate::kinds::WaitedOn::Swap);
                    if (came_past || swapped) && !self.passed.contains(&l.place.commit) {
                        self.past.extend(LandedRef::from_entry(e).map(|l| (e.seq, (e.at_ms, l, swapped, Said::Nothing))));
                    }
                }
                Event::Answered(p) if p.check == Check::Secrets => {
                    let Some(said) = self.said(&p.place.commit) else {
                        // The newest answer counts: a red after a pass takes the pass away.
                        if p.answer == Answer::Failed {
                            self.passed.retain(|c| *c != p.place.commit);
                        }
                        if p.answer == Answer::Passed {
                            self.passed.push_back(p.place.commit.clone());
                            if self.passed.len() > PASSED {
                                self.passed.pop_front();
                            }
                        }
                        continue;
                    };
                    *said = match (&p.answer, &*said) {
                        (Answer::Passed, _) => Said::Clean,
                        (Answer::Failed, _) => Said::Red(e.at_ms, Box::new(p.clone()), None),
                        (Answer::NotAnswered(_), Said::Nothing) => Said::Silent(e.at_ms),
                        (Answer::NotAnswered(_), was) => was.clone(),
                    };
                }
                Event::Beat { did, .. } => {
                    if let Some(scan) = words::past_scan(did) {
                        if let Some(Said::Red(.., line)) = self.said(&scan.commit) {
                            *line = Some(scan);
                        }
                    }
                }
                _ => {}
            }
        }
        self.read_to = entries.last().map_or(self.read_to, |e| e.seq.max(self.read_to));
    }

    fn said(&mut self, commit: &Oid) -> Option<&mut Said> {
        self.past.values_mut().rev().find(|(_, l, _, _)| l.place.commit == *commit).map(|(.., said)| said)
    }

    /// Those without an answer, the newest first, and whether that was written already.
    pub fn owed(&self, now_ms: u64) -> impl Iterator<Item = (&LandedRef, bool)> {
        self.past.values().rev().filter_map(move |(at_ms, l, _, said)| match said {
            Said::Nothing if now_ms.saturating_sub(*at_ms) < YOUNG_MS => Some((l, false)),
            Said::Silent(_) => Some((l, true)),
            _ => None,
        })
    }

    /// The red ones that nothing was written of yet: the process ended between the answer and its words.
    pub fn untold(&self) -> impl Iterator<Item = (&LandedRef, &Proof)> {
        self.past.values().filter_map(|(_, l, _, said)| if let Said::Red(_, red, None) = said { Some((l, &**red)) } else { None })
    }

    /// The lines of the page. `asks`: the project has such a look.
    pub fn say(&self, now_ms: u64, asks: bool) -> Vec<String> {
        let min = |at: u64| now_ms.saturating_sub(at) / 60_000;
        let (mut out, mut old, mut old_swapped) = (Vec::new(), Vec::new(), Vec::new());
        for (at_ms, l, swapped, said) in self.past.values().rev() {
            let who = format!("{} by {}, {}", l.place.commit, l.author, if *swapped { "put on a newer main after its scan" } else { "which came past the door" });
            match said {
                Said::Red(at, _, scan) if now_ms.saturating_sub(*at) < RED_MS => {
                    out.push(format!("RED {}, since {} min", scan.as_ref().map_or_else(|| format!("{} of {who}", crate::kinds::SECRETS), PastScan::line), min(*at)));
                }
                Said::Silent(at) => out.push(format!("UNKNOWN: {} has no answer for {who}, since {} min: it is asked again, and that commit is not clean", crate::kinds::SECRETS, min(*at))),
                Said::Nothing if asks && now_ms.saturating_sub(*at_ms) < YOUNG_MS => out.push(format!("{} is not answered yet for {who} {} min ago", crate::kinds::SECRETS, min(*at_ms))),
                // One older than a red stands leaves the count too: its own tree has no such command yet, so asking it
                // would only answer silence; by then the line ends by itself.
                Said::Nothing if asks && now_ms.saturating_sub(*at_ms) < RED_MS => {
                    if *swapped {
                        old_swapped.push(&l.place.commit.as_str()[..12]);
                    } else {
                        old.push(&l.place.commit.as_str()[..12]);
                    }
                }
                _ => {}
            }
        }
        if !old.is_empty() {
            out.push(format!("{} commits came past the door before anything looked for secrets in such, and nothing has: {}", old.len(), old.iter().take(6).copied().collect::<Vec<_>>().join(" ")));
        }
        if !old_swapped.is_empty() {
            out.push(format!("{} commits were put on a newer main after their scan before anything looked for secrets in such, and nothing has: {}", old_swapped.len(), old_swapped.iter().take(6).copied().collect::<Vec<_>>().join(" ")));
        }
        out
    }
}

/// So many paths of a commit are named where the look itself named none of them.
const PATHS: usize = 6;

/// What is written of a red look at `place`: which commit, whose, and in which of the files it changed. The names are Git's own.
/// What the look printed is only searched for them, and nothing of it is taken over.
pub fn found(place: &Place, author: &str, paths: &[String], printed: Option<&str>, job: String) -> PastScan {
    let named: Vec<String> = paths.iter().filter(|p| printed.is_some_and(|text| names(text, p))).cloned().collect();
    let (files, sure) = if named.is_empty() { (paths, false) } else { (&named[..], true) };
    PastScan { commit: place.commit.clone(), author: author.to_owned(), files: files.iter().take(PATHS).cloned().collect(), more: files.len().saturating_sub(PATHS), sure, job, legs: printed.and_then(words::legs).unwrap_or_default() }
}

/// Whether the text names this path, and not a longer one that holds it.
fn names(text: &str, path: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    // A file with a plain word for a name is one only where a line of it is named.
    let plain = !path.contains(['/', '.']);
    text.match_indices(path).any(|(at, _)| {
        let before = &text[..at];
        // A look can begin a path with "./", or with the letter that Git's diff puts before it.
        let before = before.strip_suffix("./").or_else(|| before.strip_suffix("a/")).or_else(|| before.strip_suffix("b/")).unwrap_or(before);
        let mut after = text[at + path.len()..].chars();
        let ends = match after.next() {
            Some('/') => false,
            next if plain => next == Some(':'),
            Some('.') => !after.next().is_some_and(part),
            Some(c) => !part(c),
            None => true,
        };
        ends && !before.ends_with(|c: char| part(c) || matches!(c, '/' | '.'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::{ChangeId, Landed, Touched};

    fn oid(c: char) -> Oid {
        Oid::try_from(c.to_string().repeat(40)).unwrap()
    }
    fn place(c: char) -> Place {
        Place { commit: oid(c), tree: oid(c), parent: oid('f') }
    }

    /// danger: reached-people: a push past the door that nobody has looked at, or that gave no answer, reads as clean on the page
    #[test]
    fn a_push_past_the_door_stays_on_the_page_until_its_look_has_passed() {

        let landed = |c: char, name: &str, undoes: Option<&str>| Event::Landed(Landed { change: ChangeId(name.into()), author: "ann".into(), place: place(c), touched: Touched::default(), chosen: vec![], asked_at_ms: 0, waited: vec![], undoes: undoes.map(|u| ChangeId(u.into())), unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None });
        let said = |c: char, answer: Answer| Event::Answered(Proof { check: Check::Secrets, place: place(c), answer, inputs: None, runner: "box".into(), job: "j".into(), started_ms: 0, ended_ms: 0, core_ms: 0 , tests_ms: 0 });
        let mut scans = Scans::default();
        let mut seq = 0;
        let mut tell = |scans: &mut Scans, event: Event| {
            seq += 1;
            scans.read(&[Entry::new(seq, 1_000, event)]);
        };
        let owed = |scans: &Scans, now: u64| scans.owed(now).map(|(l, _)| l.place.commit.as_str()[..1].to_owned()).collect::<String>();
        // The main it began on, a change of its own, and an undo.
        tell(&mut scans, landed('a', oid('a').as_str(), None));
        tell(&mut scans, landed('b', "lane/x", None));
        tell(&mut scans, landed('c', "lane/x~2", Some("lane/x")));
        assert!(scans.say(2_000, true).is_empty() && owed(&scans, 2_000).is_empty());
        tell(&mut scans, landed('d', oid('d').as_str(), None));
        tell(&mut scans, landed('e', oid('e').as_str(), None));
        assert_eq!(owed(&scans, 2_000), "ed");
        assert!(scans.say(2_000, true).len() == 2 && scans.say(2_000, false).is_empty());
        tell(&mut scans, said('e', Answer::NotAnswered("box gone".into())));
        tell(&mut scans, said('d', Answer::Failed));
        assert_eq!((owed(&scans, 2_000), scans.untold().count()), ("e".into(), 1));
        let page = scans.say(61_000, true);
        assert!(page.len() == 2 && page[0].starts_with("UNKNOWN: ") && page[0].contains("since 1 min") && !page[0].contains("box gone") && page[1].starts_with("RED "), "{page:?}");
        // However long it stays silent, and also after a day.
        assert_eq!(owed(&scans, 3 * YOUNG_MS), "e");
        tell(&mut scans, said('e', Answer::Passed));
        assert!(owed(&scans, 2_000).is_empty() && scans.say(61_000, true).len() == 1);
        // An old one that nobody ever asked about is no job, and is counted.
        tell(&mut scans, landed('9', oid('9').as_str(), None));
        let late = 2 * YOUNG_MS;
        assert!(owed(&scans, late).is_empty() && scans.say(late, true).iter().any(|l| l.starts_with("1 commits came past the door before")), "{:?}", scans.say(late, true));
        // At eight days, past a red's stand, the count line leaves out what it cannot answer and is gone.
        let older = late + RED_MS;
        assert!(scans.say(older, true).iter().all(|l| !l.contains("came past the door before")), "{:?}", scans.say(older, true));
    }

    #[test]
    fn a_swap_landing_without_a_look_is_owed_and_said_in_its_own_words() {
        use crate::kinds::{Waited, WaitedOn};
        let swap = || Waited { on: WaitedOn::Swap, ms: 1, take_out_ms: 0 };
        let types = || Waited { on: WaitedOn::Types, ms: 1, take_out_ms: 0 };
        let secrets = || Waited { on: WaitedOn::Secrets, ms: 1, take_out_ms: 0 };
        let landed = |c: char, id: &str, waited: Vec<Waited>, undoes: Option<&str>, looked_at: Option<char>| Event::Landed(Landed {
            change: ChangeId(id.into()), author: "ann".into(), place: place(c), touched: Touched::default(), chosen: vec![], asked_at_ms: 0,
            waited, undoes: undoes.map(|u| ChangeId(u.into())), unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: looked_at.map(place),
        });
        let said = |c: char, answer: Answer| Event::Answered(Proof { check: Check::Secrets, place: place(c), answer, inputs: None, runner: "box".into(), job: "j".into(), started_ms: 0, ended_ms: 0, core_ms: 0, tests_ms: 0 });
        let owed = |scans: &Scans, now: u64| scans.owed(now).map(|(l, _)| l.place.commit.as_str()[..1].to_owned()).collect::<String>();

        let mut bad: Vec<String> = Vec::new();
        let mut check = |name: &str, events: Vec<Event>, now: u64, asks: bool, want_owed: &str, want: &[&str], want_not: &[&str]| {
            let mut scans = Scans::default();
            let mut seq = 0;
            for e in events {
                seq += 1;
                scans.read(&[Entry::new(seq, NAMED_SINCE_MS + 1_000, e)]);
            }
            let now = NAMED_SINCE_MS + now;
            let got = owed(&scans, now);
            if got != want_owed {
                bad.push(format!("{name}: owed is {got:?}, want {want_owed:?}"));
            }
            let page = scans.say(now, asks);
            for w in want {
                if !page.iter().any(|l| l.contains(w)) {
                    bad.push(format!("{name}: the page has no {w:?}: {page:?}"));
                }
            }
            for w in want_not {
                if page.iter().any(|l| l.contains(w)) {
                    bad.push(format!("{name}: the page has {w:?}: {page:?}"));
                }
            }
        };
        let base = landed('a', oid('a').as_str(), vec![], None, Some('a'));
        // A landing of its own change id that waited for nothing: it went through the door, and is not taken in.
        check("a landing of its own change id, no wait", vec![base.clone(), landed('b', "lane/x", vec![], None, None)], 2_000, true, "", &[], &["put on a newer main", "came past the door"]);
        // One that waited for the type check and the look, but was never put on a newer main: not taken in.
        check("a landing that waited for types and secrets only", vec![base.clone(), landed('b', "lane/x", vec![types(), secrets()], None, None)], 2_000, true, "", &[], &["put on a newer main"]);
        // A take-out is not asked, also where it was put on a newer main after its checks.
        check("a take-out that waited for a swap", vec![base.clone(), landed('b', "lane/x", vec![swap()], Some("lane/x"), None)], 2_000, true, "", &[], &["put on a newer main"]);
        // A swap with no look whose own answer is red: not owed, and said as a red.
        check("a swap with no look, answered red at its own place", vec![base.clone(), landed('b', "lane/x", vec![swap()], None, None), said('b', Answer::Failed)], 2_000, true, "", &["RED"], &["came past the door"]);
        // A swap with no look whose own answer gave nothing: asked again, and said as unknown.
        check("a swap with no look, answered with nothing", vec![base.clone(), landed('b', "lane/x", vec![swap()], None, None), said('b', Answer::NotAnswered("box gone".into()))], 2_000, true, "b", &["UNKNOWN"], &["came past the door"]);
        // A project without a scan: nothing is said of it, also of a swap with no look.
        check("a swap with no look where the project has no scan", vec![base.clone(), landed('b', "lane/x", vec![swap()], None, None)], 2_000, false, "b", &[], &["put on a newer main"]);
        // A swap with no look that is older than a day: no job, and counted.
        check("a swap with no look older than a day", vec![base.clone(), landed('b', "lane/x", vec![swap()], None, None)], 2 * YOUNG_MS, true, "", &["were put on a newer main after their scan before"], &["put on a newer main after its scan"]);
        // A swap with no look beside one that came past the door: both are owed, newest first.
        check("a swap with no look beside a push past the door", vec![base.clone(), landed('b', "lane/x", vec![swap()], None, None), landed('c', oid('c').as_str(), vec![], None, None)], 2_000, true, "cb", &["put on a newer main after its scan"], &[]);
        // A swap whose look ran at the place it names: not owed.
        check("a swap that names where its look ran", vec![base.clone(), landed('b', "lane/x", vec![swap()], None, Some('b'))], 2_000, true, "", &[], &["put on a newer main"]);
        // A swap whose look had passed on the very commit that went in: not owed, whatever else it waited for.
        check("a swap whose own commit had passed before it landed", vec![base.clone(), said('b', Answer::Passed), landed('b', "lane/x", vec![swap()], None, None)], 2_000, true, "", &[], &["put on a newer main"]);
        // A swap whose own commit was red before it landed is no pass.
        check("a swap whose own commit was red before", vec![base.clone(), said('b', Answer::Failed), landed('b', "lane/x", vec![swap()], None, None)], 2_000, true, "b", &["put on a newer main after its scan"], &[]);
        // A swap with no look at all: owed, and said in its own words.
        check("a swap with no look", vec![base.clone(), landed('b', "lane/x", vec![swap()], None, None)], 2_000, true, "b", &["put on a newer main after its scan"], &["came past the door"]);
        // A log in which no landing has named where its look ran: those from before the engines wrote that down are not owed, the first after it is.
        let mut scans = Scans::default();
        for (seq, at_ms, c) in [(1, NAMED_SINCE_MS - 2, 'a'), (2, NAMED_SINCE_MS - 1, 'b'), (3, NAMED_SINCE_MS, 'c')] {
            scans.read(&[Entry::new(seq, at_ms, landed(c, "lane/x", vec![swap()], None, None))]);
        }
        if owed(&scans, NAMED_SINCE_MS + 2_000) != "c" {
            bad.push(format!("a log that names no look yet: owed is {:?}, want \"c\"", owed(&scans, NAMED_SINCE_MS + 2_000)));
        }
        assert!(bad.is_empty(), "{} wrong:\n{}", bad.len(), bad.join("\n"));
    }

    /// danger: secret: a path that only looks like one the look named is told in its place, or the look's own words are
    #[test]
    fn only_a_path_of_the_commit_that_the_look_names_whole_is_told() {
        let paths: Vec<String> = ["a", "keys/a.env", "x/keys/a.env", "web/b"].map(String::from).into();
        let files = |printed: &str| found(&place('d'), "ann", &paths, Some(printed), "j".into());
        assert_eq!(files("./keys/a.env:3: quibblewort").files, ["keys/a.env"]);
        assert_eq!(files("in x/keys/a.env, and in web/bb").files, ["x/keys/a.env"]);
        assert_eq!(files("2 added lines look like a key").files, paths);
        assert!(!files("2 added lines look like a key").sure && files("+++ b/web/b").sure);
        // "A key" is said of the leak scan, of a mix with it and of words nobody knows; not where only other legs refused.
        for (printed, key) in [("failed checks: danger-tests", false), ("failed checks: danger-tests leak", true), ("failed checks: leak", true), ("who knows", true)] {
            assert_eq!(files(printed).line().contains("A KEY MAY BE ON MAIN"), key, "{printed}");
        }
    }
}
