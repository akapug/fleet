//! The two words settings capacity is made of, read as gen3 reads them (fleetd/capwordvalues.py, fleetd/familylanes.py):
//!
//! - `subagent_cap.by_family`: `<name>=<N>[:valid_until=YYYY-MM-DD][:premise=<store-id>]`, a cap for a seat, family, provider
//!   or the pool. -1 uncaps. The first word of a name wins. A word stands through its owner-zone day.
//! - `subagent_cap.family_lanes`: `<family>=<N>[:split=<seat>/<w>+...][:basis=..][:floor=N][:ceiling=N][:override=who]
//!   [:valid_until=..][:premise=..]`, a family's lanes fleet-wide, shared by its seats by weight (largest remainder).

use crate::clock::Clock;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Active,
    Expired,
    Malformed,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            State::Active => "active",
            State::Expired => "expired",
            State::Malformed => "malformed",
        }
    }
}

/// A name a word may carry (gen3 capwords.NAME).
pub fn is_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// A canonical store id, the only premise a word takes (gen3 WORD_PREMISE).
pub fn is_premise(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// One cap word, judged at the clock's now.
#[derive(Clone, Debug, PartialEq)]
pub struct CapWord {
    pub word: String,
    pub name: String,
    /// The count its head carries (ASCII digits, an optional minus): a malformed word still caps at it.
    pub cap: Option<i64>,
    pub valid_until: Option<String>,
    /// The instant `valid_until` ends at: its owner-zone day's end, or the instant a ceiling carries.
    pub ends: Option<f64>,
    pub premise: Option<String>,
    pub state: State,
    pub why: Option<String>,
}

impl CapWord {
    /// Whether the word caps anything now: active, or malformed with a readable head (an unreadable word never uncaps).
    pub fn standing(&self) -> Option<i64> {
        (self.state != State::Expired).then_some(self.cap).flatten()
    }
}

/// The leading `-?[0-9]+` of `s`.
fn head_count(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    let n = digits.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 {
        return None;
    }
    s[..s.len() - digits.len() + n].parse().ok()
}

/// One `name=value` cap word, or None for a word with no `=` (gen3 `all_words` skips those).
pub fn cap_word(word: &str, clock: &Clock) -> Option<CapWord> {
    word_ending(word, clock, &|end| clock.day_end(end))
}

/// When a ceiling's `valid_until` ends: the instant it names (the reset of the window it was judged by), or its day's end.
/// Only a ceiling carries an instant: a cap word's writer and its other readers know whole days.
pub fn ceiling_end(end: &str, clock: &Clock) -> Option<f64> {
    crate::clock::parse_instant(end).or_else(|| clock.day_end(end))
}

/// The `subagent_cap.ceiling` words standing, by name: a cap word's grammar, whose `valid_until` may be an instant.
pub fn ceilings(words: &[String], clock: &Clock) -> BTreeMap<String, CapWord> {
    first_of_each(words.iter().filter_map(|w| word_ending(w, clock, &|end| ceiling_end(end, clock))))
}

fn word_ending(word: &str, clock: &Clock, end_of: &dyn Fn(&str) -> Option<f64>) -> Option<CapWord> {
    let (name, value) = word.split_once('=')?;
    let mut clauses = value.split(':');
    let first = clauses.next().unwrap_or_default();
    let cap = head_count(first);
    let mut why = match cap {
        Some(n) if n.to_string() == first => None,
        _ => Some(format!("the count {first:?} does not read as a plain N")),
    };
    let (mut day, mut ends, mut premise, mut seen) = (None, None, None, Vec::new());
    for clause in clauses {
        let (key, val) = match clause.split_once('=') {
            Some((k, v)) if !seen.contains(&k) => (k, v),
            _ => {
                why.get_or_insert(format!(
                    "the clause {clause:?} is not one key=value of valid_until, premise"
                ));
                continue;
            }
        };
        seen.push(key);
        match key {
            "premise" if is_premise(val) => premise = Some(val.to_owned()),
            "premise" => {
                why.get_or_insert(format!("the premise {val:?} is no canonical store id"));
            }
            "valid_until" | "until" => match end_of(val) {
                Some(end) => (day, ends) = (Some(val.to_owned()), Some(end)),
                None => {
                    why.get_or_insert(format!("the expiry {val:?} is no YYYY-MM-DD calendar day"));
                }
            },
            _ => {
                why.get_or_insert(format!(
                    "the clause {clause:?} is none of valid_until, premise"
                ));
            }
        }
    }
    // The door caps at a readable head whatever else the word carries, but a good day still ends it (gen3 `_word_cap`).
    let expired = ends.is_some_and(|end| clock.now >= end);
    let state = if expired {
        State::Expired
    } else if why.is_some() {
        State::Malformed
    } else {
        State::Active
    };
    Some(CapWord {
        word: word.to_owned(),
        name: name.to_owned(),
        cap,
        valid_until: day,
        ends,
        premise,
        state,
        why,
    })
}

/// Every `name=` word standing, by name; the first of a name wins, as the door reads it.
pub fn cap_words(words: &[String], clock: &Clock) -> BTreeMap<String, CapWord> {
    first_of_each(words.iter().filter_map(|w| cap_word(w, clock)))
}

fn first_of_each(words: impl Iterator<Item = CapWord>) -> BTreeMap<String, CapWord> {
    let mut out = BTreeMap::new();
    for rec in words {
        out.entry(rec.name.clone()).or_insert(rec);
    }
    out
}

/// One family lane budget, as typed.
#[derive(Clone, Debug, PartialEq)]
pub struct Budget {
    pub word: String,
    pub family: String,
    pub budget: Option<u64>,
    pub weights: Vec<(String, u64)>,
    pub basis: Option<String>,
    pub override_by: Option<String>,
    /// The word's own `floor=`/`ceiling=` clamps on a derived N (gen3 lanewords read_word).
    pub floor: Option<u64>,
    pub ceiling: Option<u64>,
    pub valid_until: Option<String>,
    pub state: State,
    pub why: Option<String>,
}

fn is_slug(s: &str) -> bool {
    (1..=160).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._%/+-".contains(&b))
}

/// One family-lanes word. A malformed one names no share (gen3 `read_word` returns before its shares).
pub fn budget(word: &str, clock: &Clock) -> Budget {
    let mut rec = Budget {
        word: word.to_owned(),
        family: String::new(),
        budget: None,
        weights: Vec::new(),
        basis: None,
        override_by: None,
        floor: None,
        ceiling: None,
        valid_until: None,
        state: State::Malformed,
        why: None,
    };
    // A malformed word's reason is the settings writer's (fleetd-store wordgrammar, gen3 lanewords: one parser, one set of
    // words), so the board and the writer's refusal say the same thing.
    let said = || fleetd_store::settings::wordgrammar::word_error("family_lanes", word)
        .unwrap_or_else(|| "the word does not read as <family>=<N>[:clause=value...]".into());
    let fail = |mut rec: Budget| {
        rec.why = Some(said());
        rec
    };
    let Some((family, value)) = word.split_once('=').filter(|(f, _)| is_name(f)) else {
        return fail(rec);
    };
    rec.family = family.to_owned();
    let mut clauses = value.split(':');
    let head = clauses.next().unwrap_or_default();
    match head.parse::<u64>() {
        Ok(n) if head.bytes().all(|b| b.is_ascii_digit()) => rec.budget = Some(n),
        _ => {
            return fail(rec)
        }
    }
    let mut tail = Vec::new();
    for clause in clauses {
        let (key, val) = clause.split_once('=').unwrap_or((clause, ""));
        match key {
            "floor" | "ceiling" if val.bytes().all(|b| b.is_ascii_digit()) && !val.is_empty() => {
                let n = val.parse().ok();
                if key == "floor" { rec.floor = n } else { rec.ceiling = n }
            }
            "floor" | "ceiling" => {
                return fail(rec)
            }
            "override" if is_slug(val) => rec.override_by = Some(val.to_owned()),
            "basis" if is_slug(val) => rec.basis = Some(val.to_owned()),
            "override" | "basis" => {
                return fail(rec)
            }
            "split" => {
                for part in val.split('+') {
                    match part.split_once('/') {
                        Some((seat, w))
                            if is_name(seat)
                                && !w.is_empty()
                                && w.bytes().all(|b| b.is_ascii_digit()) =>
                        {
                            rec.weights.push((seat.to_owned(), w.parse().unwrap_or(0)))
                        }
                        _ => {
                            return fail(rec)
                        }
                    }
                }
            }
            "valid_until" | "until" | "premise" => tail.push(clause),
            _ => return fail(rec),
        }
    }
    let mut names: Vec<&String> = rec.weights.iter().map(|(s, _)| s).collect();
    names.sort();
    names.dedup();
    if names.len() != rec.weights.len() {
        return fail(rec);
    }
    // Its valid_until and premise read as a cap word's tail does.
    let tail_word = format!(
        "{family}={}",
        std::iter::once("0")
            .chain(tail)
            .collect::<Vec<_>>()
            .join(":")
    );
    let t = cap_word(&tail_word, clock).expect("it has an =");
    rec.valid_until = t.valid_until;
    rec.state = t.state;
    rec.why = t.why.map(|_| said());
    rec
}

/// Every family budget standing, by family; the first of a family wins.
pub fn budgets(words: &[String], clock: &Clock) -> BTreeMap<String, Budget> {
    let mut out = BTreeMap::new();
    for w in words.iter().filter(|w| w.contains('=')) {
        let rec = budget(w, clock);
        out.entry(rec.family.clone()).or_insert(rec);
    }
    out
}

/// `n` shared by `weights` by largest remainder, ties to the earlier seat; sums to `n` (gen3 familylanes.split).
pub fn split(n: u64, weights: &[(String, u64)]) -> Vec<(String, u64)> {
    let total: u128 = weights
        .iter()
        .fold(0u128, |acc, (_, w)| acc.saturating_add(u128::from(*w)));
    if n == 0 || total == 0 {
        return weights.iter().map(|(s, _)| (s.clone(), 0)).collect();
    }
    let n128 = u128::from(n);
    let mut out: Vec<(String, u64)> = weights
        .iter()
        .map(|(s, w)| (s.clone(), ((n128 * u128::from(*w)) / total) as u64))
        .collect();
    let left = n.saturating_sub(out.iter().map(|(_, x)| *x).sum::<u64>());
    let mut order: Vec<usize> = (0..weights.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse((n128 * u128::from(weights[i].1)) % total), i));
    for &i in order.iter().take(left as usize) {
        out[i].1 += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(now: f64) -> Clock {
        Clock::utc(now)
    }

    #[test]
    fn cap_words_read_as_the_door_reads_them() {
        let c = at(1796342400.0 - 1.0); // 2026-12-03T23:59:59Z
        let w = cap_word("seat-a=8:valid_until=2026-12-03", &c).unwrap();
        assert_eq!((w.cap, w.state), (Some(8), State::Active));
        let w = cap_word("seat-a=8:valid_until=2026-12-03", &at(1796342400.0)).unwrap();
        assert_eq!((w.state, w.standing()), (State::Expired, None));
        let w = cap_word("kimi=0:valid_until=2027-10-29:premise=one-lane-kimi", &c).unwrap();
        assert_eq!(
            (w.standing(), w.premise.as_deref()),
            (Some(0), Some("one-lane-kimi"))
        );
        let w = cap_word("x=3junk", &c).unwrap();
        assert_eq!(
            (w.state, w.standing()),
            (State::Malformed, Some(3)),
            "a readable head still caps"
        );
        let w = cap_word("x=-1", &c).unwrap();
        assert_eq!(w.standing(), Some(-1));
        assert!(cap_word("none", &c).is_none());
        let m = cap_words(&["a=1".into(), "a=2".into()], &c);
        assert_eq!(m["a"].cap, Some(1), "the first of a name wins");
    }

    /// A ceiling alone may end at an instant: the settings writer refuses one in a cap word, and the door reads it the same.
    #[test]
    fn a_ceiling_ends_at_an_instant_and_a_cap_word_only_with_a_day() {
        let reset = 1796342400.0 + 16_200.0;
        let word = format!("a=0:valid_until={}:premise=capacity-rule-x", crate::clock::instant(reset));
        assert_eq!(word, "a=0:valid_until=20261204T043000Z:premise=capacity-rule-x");
        let read = |now| ceilings(std::slice::from_ref(&word), &at(now))["a"].clone();
        assert_eq!((read(reset - 1.0).standing(), read(reset - 1.0).ends), (Some(0), Some(reset)));
        assert_eq!((read(reset).state, read(reset).standing()), (State::Expired, None));
        assert_eq!(ceilings(&["a=0:valid_until=2026-12-03".into()], &at(0.0))["a"].ends, Some(1796342400.0));
        assert_eq!(cap_word(&word, &at(reset)).unwrap().state, State::Malformed);
        for no in ["20261304T043000Z", "20261204T0430Z", "20261204t043000Z", "2026-12-04T04:30:00Z", "é0261204T043000Z"] {
            assert_eq!(crate::clock::parse_instant(no), None, "{no}");
        }
    }

    #[test]
    fn budgets_read_and_split() {
        let c = at(0.0);
        let b = budget(
            "flash=15:split=s1/12+s2/1+s3/1+s4/1:override=owner-1203:valid_until=2026-12-04",
            &c,
        );
        assert_eq!((b.state, b.budget), (State::Active, Some(15)));
        let s = split(15, &b.weights);
        assert_eq!(s.iter().map(|x| x.1).sum::<u64>(), 15);
        assert_eq!(s[0], ("s1".into(), 12));
        // The live hub's flash word (12-03) carries a timestamp, whose colons split it into clauses: gen3 reads it
        // malformed, naming the stray clause, and so does gen5.
        let b = budget("flash=15:split=s1/12:valid_until=2026-12-04T16:00:00Z", &c);
        assert_eq!(b.state, State::Malformed);
        assert!(b
            .why
            .unwrap()
            .contains("the clause '00' is none of split"), "gen3 lanewords' words, quoted as Python's %r quotes");
        assert_eq!(
            split(5, &[("a".into(), 1), ("b".into(), 1)]),
            vec![("a".into(), 3), ("b".into(), 2)]
        );
        assert_eq!(
            budget("x=3:split=a/1+a/2", &c).why.as_deref(),
            Some("the split names a seat twice")
        );
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn split_does_not_overflow_on_large_weights_or_product() {
        let got = split(
            10_000_000_000,
            &[("a".into(), 2_000_000_000), ("b".into(), 3_000_000_000)],
        );
        assert_eq!(got, vec![("a".into(), 4_000_000_000), ("b".into(), 6_000_000_000)]);

        let max_got = split(10, &[("a".into(), u64::MAX), ("b".into(), u64::MAX)]);
        assert_eq!(max_got, vec![("a".into(), 5), ("b".into(), 5)]);
    }
}
