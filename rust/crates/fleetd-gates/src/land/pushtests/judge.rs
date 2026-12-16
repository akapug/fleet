//! What the receipts say of each red the module job showed (gen3 pushtests.py `judge`, at gen5's test-id grain: libtest
//! names, the audit's checks, or a unit red as itself). The keeper's red list, inferred answers, pending flakes and the
//! item rule are gen3's too and not ported here (pushtests.rs names them).

use std::collections::{BTreeMap, BTreeSet};

/// One run's receipt: whether it executed (the script fenced its end), the tests it passed and ignored, and its reds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Receipt {
    pub executed: bool,
    pub passed: usize,
    pub skipped: usize,
    pub failed: BTreeSet<String>,
}

impl Receipt {
    /// gen3 _reds: the test ids an executed receipt holds red.
    pub fn reds(&self) -> &BTreeSet<String> {
        &self.failed
    }
}

/// One red unit's answers: its tries alone on the tip, its run alone on main's tip, or why main's tip could not run it.
#[derive(Clone, Debug, Default)]
pub struct Answer {
    pub tip: Vec<(u32, Receipt)>,
    pub base: Option<Receipt>,
    pub nobase: Option<String>,
}

pub type Answers = BTreeMap<String, Answer>;

/// gen3 judge's answer.
#[derive(Debug, Default)]
pub struct Verdict {
    /// {test: unit}: green alone on the tip with a test passed.
    pub flaky: BTreeMap<String, String>,
    /// {test: unit}: red alone on the tip and on main's tip.
    pub inherited: BTreeMap<String, String>,
    /// {test: why}: red alone on the tip, green or absent on main's tip.
    pub caused: BTreeMap<String, String>,
    /// {unit: why}: red on the tip with its target absent on the tip AND on main's tip: nothing ran that could prove or
    /// refuse the change, so it is neither CAUSED nor green, and the push may go past it, named.
    pub unproven: BTreeMap<String, String>,
    /// {unit: why}: an answer that did not execute.
    pub unanswered: BTreeMap<String, String>,
    /// Units with no answer at all.
    pub unread: BTreeSet<String>,
}

impl Verdict {
    /// {unit: its inherited tests}, for the INHERITED lines.
    pub fn inherited_by_unit(&self) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (test, unit) in &self.inherited {
            out.entry(unit.clone()).or_default().push(test.clone());
        }
        out
    }
}

/// Whether test id `test` belongs to `unit` (the unit itself, or `UNIT::NAME`).
pub fn of_unit(test: &str, unit: &str) -> bool {
    test == unit || test.strip_prefix(unit).is_some_and(|rest| rest.starts_with("::"))
}

/// gen3 judge over gen5's receipts. A red unit whose target neither the tip nor main's tip holds (`absent` and
/// `absent_tip`: a repository with no checks/run) is UNPROVEN before any answer is read. A red unit is a flake when an
/// alone run on the tip executed with no red and at least one test passed; otherwise each test red alone on the tip is
/// CAUSED when main's tip ran it green, has no such test, or lacks the unit's target (`absent`: new on the tip, or
/// deleted from it while main's tip holds it reads through main's own run), and INHERITED when it is red there too. A
/// unit with no answer is `unread`; an answer that did not execute is `unanswered`.
pub fn judge(rows: &BTreeMap<String, Receipt>, answers: &Answers, absent: &BTreeSet<String>, absent_tip: &BTreeSet<String>) -> Verdict {
    let mut out = Verdict::default();
    for (unit, row) in rows {
        if row.reds().is_empty() {
            continue;
        }
        if absent.contains(unit) && absent_tip.contains(unit) {
            out.unproven.insert(unit.clone(), "its target is absent on the tip and on base, so nothing ran that proves or refuses it".into());
            continue;
        }
        let Some(got) = answers.get(unit).filter(|a| !a.tip.is_empty()) else {
            out.unread.insert(unit.clone());
            continue;
        };
        let last = &got.tip[got.tip.len() - 1].1;
        if !last.executed {
            out.unanswered.insert(unit.clone(), "alone on the tip: no execution observed".into());
            continue;
        }
        let reds = last.reds();
        if reds.is_empty() {
            if last.passed > 0 {
                out.flaky.extend(row.reds().iter().map(|t| (t.clone(), unit.clone())));
            } else {
                out.unanswered.insert(unit.clone(), "alone on the tip no test passed (all skipped)".into());
            }
            continue;
        }
        if absent.contains(unit) {
            for test in reds {
                out.caused.insert(test.clone(), "red on the tip, absent on base".into());
            }
            continue;
        }
        let main = match (&got.base, &got.nobase) {
            (Some(main), _) => main,
            (None, Some(why)) => {
                out.unanswered.insert(unit.clone(), format!("alone on main: {why}"));
                continue;
            }
            (None, None) => {
                out.unread.insert(unit.clone());
                continue;
            }
        };
        if !main.executed {
            out.unanswered.insert(unit.clone(), "alone on main: no execution observed".into());
            continue;
        }
        for test in reds {
            if main.reds().contains(test) {
                out.inherited.insert(test.clone(), unit.clone());
            } else {
                out.caused.insert(test.clone(), "red on the tip, green on base".into());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{judge, Answer, Receipt};
    use std::collections::{BTreeMap, BTreeSet};

    fn red(ids: &[&str], passed: usize) -> Receipt {
        Receipt { executed: true, passed, skipped: 0, failed: ids.iter().map(|s| (*s).to_owned()).collect() }
    }

    /// gen3 judge: CAUSED when main ran it green or lacks it, INHERITED when red there too, a flake when it passed alone.
    #[test]
    fn a_red_is_caused_only_when_mains_tip_runs_it_green_or_lacks_it() {
        let rows: BTreeMap<String, Receipt> =
            [("u", red(&["u::a", "u::b"], 3)), ("f", red(&["f::x"], 1)), ("n", red(&["n::new"], 0))].into_iter().map(|(k, v)| (k.into(), v)).collect();
        let mut answers = BTreeMap::new();
        answers.insert("u".to_owned(), Answer { tip: vec![(1, red(&["u::a", "u::b"], 1))], base: Some(red(&["u::b"], 1)), nobase: None });
        answers.insert("f".to_owned(), Answer { tip: vec![(1, red(&[], 1))], base: None, nobase: None });
        answers.insert("n".to_owned(), Answer { tip: vec![(1, red(&["n::new"], 0))], base: None, nobase: None });
        let v = judge(&rows, &answers, &BTreeSet::from(["n".to_owned()]), &BTreeSet::new());
        assert_eq!(v.caused.keys().collect::<Vec<_>>(), vec!["n::new", "u::a"]);
        assert_eq!(v.inherited.keys().collect::<Vec<_>>(), vec!["u::b"]);
        assert_eq!(v.flaky.keys().collect::<Vec<_>>(), vec!["f::x"]);
        assert!(v.unproven.is_empty());
    }

    /// A project with no checks/run (job_663e01d6c3e21427504f511e): the audit exits 127 on the tip and on main's tip because neither holds it;
    /// that is UNPROVEN, never CAUSED. New on the tip and red stays CAUSED.
    #[test]
    fn a_red_whose_target_neither_side_holds_is_unproven_not_caused() {
        let rows: BTreeMap<String, Receipt> = [("checks", red(&["checks"], 0)), ("n", red(&["n::new"], 0))].into_iter().map(|(k, v)| (k.into(), v)).collect();
        let mut answers = BTreeMap::new();
        answers.insert("n".to_owned(), Answer { tip: vec![(1, red(&["n::new"], 0))], base: None, nobase: None });
        let absent = BTreeSet::from(["checks".to_owned(), "n".to_owned()]);
        let v = judge(&rows, &answers, &absent, &BTreeSet::from(["checks".to_owned()]));
        assert_eq!(v.unproven.keys().collect::<Vec<_>>(), vec!["checks"]);
        assert_eq!(v.caused.keys().collect::<Vec<_>>(), vec!["n::new"]);
        assert!(v.unread.is_empty(), "an UNPROVEN unit needs no answer: {:?}", v.unread);
    }
}
