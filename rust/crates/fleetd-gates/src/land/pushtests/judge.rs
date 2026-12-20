
use fleetd_infra::regex::{python as compile_python_regex, Regex};
use std::collections::{BTreeMap, BTreeSet};

/// Shipped default for `push.tests_item_volatile`: addresses, long hex ids, temp paths, tempfile names, and numbers.
pub(crate) const DEFAULT_ITEM_VOLATILE: [&str; 5] = [
    r"0x[0-9a-fA-F]+",
    r"(?<![0-9a-fA-F])[0-9a-f]{12,}(?![0-9a-fA-F])",
    r"<tmp>/[\w.-]+",
    r"\btmp\w{6,}",
    r"\d+(?:\.\d+)?",
];

const STANDALONE_HEX12_PAT: &str = r"(?<![0-9a-fA-F])[0-9a-f]{12,}(?![0-9a-fA-F])";
const STANDALONE_HEX12_MIN: usize = 12;

/// One run's receipt: whether it executed (the script fenced its end), the tests it passed and ignored, its reds,
/// and any captured per-test failing items for `push.tests_itemise`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Receipt {
    pub executed: bool,
    pub passed: usize,
    pub skipped: usize,
    pub failed: BTreeSet<String>,
    pub items: BTreeMap<String, Vec<String>>,
}

impl Receipt {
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
    /// Diagnostic notes emitted by itemisation (e.g. not-itemised / invalid volatile pattern).
    pub notes: Vec<String>,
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

/// Options governing itemised comparison and keeper-skipped reds inside `judge_with_options`.
pub(crate) struct JudgeOptions<'a> {
    pub itemise: bool,
    pub item_chars: usize,
    pub items_max: usize,
    pub item_volatile: &'a [String],
    pub keeper_inherited: &'a BTreeMap<String, Vec<String>>,
    pub keeper_flaky: &'a BTreeMap<String, Vec<String>>,
}

enum VolatileMatcher {
    Regex(Regex),
    StandaloneHex12,
}

struct VolatileScrubber {
    matchers: Vec<VolatileMatcher>,
}

impl VolatileScrubber {
    fn compile(patterns: &[String]) -> Result<Self, String> {
        let mut matchers = Vec::with_capacity(patterns.len());
        for pat in patterns {
            if pat == STANDALONE_HEX12_PAT {
                matchers.push(VolatileMatcher::StandaloneHex12);
                continue;
            }
            let rx = compile_python_regex(pat).map_err(|e| format!("{pat:?} ({e})"))?;
            matchers.push(VolatileMatcher::Regex(rx));
        }
        Ok(Self { matchers })
    }

    fn scrub(&self, item: &str, max_chars: usize) -> String {
        let mut text = item.to_owned();
        for matcher in &self.matchers {
            text = match matcher {
                VolatileMatcher::Regex(rx) => rx.replace_all(&text, "#").into_owned(),
                VolatileMatcher::StandaloneHex12 => scrub_standalone_hex12(&text),
            };
        }
        if max_chars > 0 {
            text.chars().take(max_chars).collect()
        } else {
            text
        }
    }
}

fn scrub_standalone_hex12(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_hexdigit() {
            let start = i;
            let mut all_lower = true;
            while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                if bytes[i].is_ascii_uppercase() {
                    all_lower = false;
                }
                i += 1;
            }
            if all_lower && i - start >= STANDALONE_HEX12_MIN {
                out.push('#');
            } else {
                out.push_str(&input[start..i]);
            }
        } else {
            let ch = input[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Whether test id `test` belongs to `unit` (the unit itself, or `UNIT::NAME`).
pub fn of_unit(test: &str, unit: &str) -> bool {
    test == unit || test.strip_prefix(unit).is_some_and(|rest| rest.starts_with("::"))
}

pub fn judge(rows: &BTreeMap<String, Receipt>, answers: &Answers, absent: &BTreeSet<String>, absent_tip: &BTreeSet<String>) -> Verdict {
    let empty_map = BTreeMap::new();
    let opts = JudgeOptions {
        itemise: false,
        item_chars: 300,
        items_max: 400,
        item_volatile: &[],
        keeper_inherited: &empty_map,
        keeper_flaky: &empty_map,
    };
    judge_with_options(rows, answers, absent, absent_tip, &opts)
}

/// Extended judge supporting itemised comparison (`push.tests_itemise*`) and trunk-keeper skipped reds/flakes.
pub(crate) fn judge_with_options(
    rows: &BTreeMap<String, Receipt>,
    answers: &Answers,
    absent: &BTreeSet<String>,
    absent_tip: &BTreeSet<String>,
    opts: &JudgeOptions<'_>,
) -> Verdict {
    let mut out = Verdict::default();
    let compiled = if opts.itemise {
        match VolatileScrubber::compile(opts.item_volatile) {
            Ok(scrubber) => Some(scrubber),
            Err(bad) => {
                out.notes.push(format!(
                    "not itemised: push.tests_item_volatile pattern {bad} did not compile; shared reds stay INHERITED"
                ));
                None
            }
        }
    } else {
        None
    };

    for (unit, row) in rows {
        if row.reds().is_empty() {
            continue;
        }
        if absent.contains(unit) && absent_tip.contains(unit) {
            out.unproven.insert(unit.clone(), "its target is absent on the tip and on base, so nothing ran that proves or refuses it".into());
            continue;
        }
        let has_keeper_inh = opts.keeper_inherited.get(unit);
        let has_keeper_flk = opts.keeper_flaky.get(unit);
        if has_keeper_inh.is_some() || has_keeper_flk.is_some() {
            if let Some(tests) = has_keeper_inh {
                for test in tests {
                    out.inherited.insert(test.clone(), unit.clone());
                }
            }
            if let Some(tests) = has_keeper_flk {
                for test in tests {
                    out.flaky.insert(test.clone(), unit.clone());
                }
            }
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
                if let Some(scrubber) = &compiled {
                    let tip_items = last.items.get(test).map(Vec::as_slice).unwrap_or(&[]);
                    let base_items = main.items.get(test).map(Vec::as_slice).unwrap_or(&[]);
                    if tip_items.is_empty() || base_items.is_empty() {
                        out.notes.push(format!("{test}: not itemised (missing items on tip or base)"));
                        out.inherited.insert(test.clone(), unit.clone());
                    } else if tip_items.len() > opts.items_max || base_items.len() > opts.items_max {
                        out.notes.push(format!(
                            "{test}: not itemised (exceeds push.tests_items_max={})",
                            opts.items_max
                        ));
                        out.inherited.insert(test.clone(), unit.clone());
                    } else {
                        let base_norm: BTreeSet<String> = base_items
                            .iter()
                            .map(|it| scrubber.scrub(it, opts.item_chars))
                            .collect();
                        let new_items: Vec<String> = tip_items
                            .iter()
                            .map(|it| scrubber.scrub(it, opts.item_chars))
                            .filter(|it| !base_norm.contains(it))
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect();
                        if !new_items.is_empty() {
                            out.caused.insert(
                                test.clone(),
                                format!("new failing item(s) on tip not on base: {}", new_items.join("; ")),
                            );
                        } else {
                            out.inherited.insert(test.clone(), unit.clone());
                        }
                    }
                } else {
                    out.inherited.insert(test.clone(), unit.clone());
                }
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
        Receipt {
            executed: true,
            passed,
            skipped: 0,
            failed: ids.iter().map(|s| (*s).to_owned()).collect(),
            items: BTreeMap::new(),
        }
    }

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
