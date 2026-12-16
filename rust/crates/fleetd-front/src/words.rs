//! The words router's table (duty 1): every CLI verb gen3's client routes (`ledger/rows.jsonl`, the `routes` and
//! `aliases` invocation rows generated from gen3's routes.json) and the duty its row names. A duty's own map
//! (`ledger/duty<N>.jsonl`) holds the same ids where that duty mapped them, and its row wins: it is the owning duty's later
//! reading of the verb. Compiled in, so the router and the ledger can never disagree. `cli.run` hands a call to the duty
//! the longest verb its words begin with names (crate::duty::Registry::route_words).
//!
//! Both products ride `cli.run`, and gen3's client strips the product word before sending (`fab release follow status`
//! sends `release follow status`, `fleet q places` sends `q places`), so a `fab` row and a `fleet` row share one verb
//! namespace here. A `fab` row adds the verb its own duty when no `fleet` row holds it. Where a `fleet` row already
//! holds the verb, the fleet row's duty stands: gen3's fleet client sends that word too (`fleet dispatch` is an alias
//! onto `fab dispatch`), so letting the `fab` row win would hand a fleet call to another duty. Measured over the
//! compiled ledger: 72 verbs added (`release` -> 7 from duty 7's rows, `work release` -> 8 from duty 8's map row, ...),
//! 20 words carry both rows, and in the 9 where the rows name different duties the fleet duty stands (`dispatch`,
//! `preread`, `slice-limits`, `testset`, `train`, `modules`, `ship`, `projects`, `advisor`).

use serde::Deserialize;
use std::collections::HashMap;

pub(crate) const ROWS: &str = include_str!("../../../../ledger/rows.jsonl");
const MAPS: [&str; 7] = [
    include_str!("../../../../ledger/duty13.jsonl"), include_str!("../../../../ledger/duty7.jsonl"),
    include_str!("../../../../ledger/duty2.jsonl"), include_str!("../../../../ledger/duty5.jsonl"),
    include_str!("../../../../ledger/duty8.jsonl"), include_str!("../../../../ledger/duty10.jsonl"),
    include_str!("../../../../ledger/duty14.jsonl"),
];
const SECTIONS: [&str; 5] = [
    "invocation:routes:fleet ", "invocation:aliases:fleet ", "invocation:q:fleet ",
    "invocation:routes:fab ", "invocation:aliases:fab ",
];
const FLEET_SECTIONS: usize = 3;

#[derive(Deserialize)]
struct Row { id: String, #[serde(default)] duty: Option<u8>, #[serde(default)] gen5_duty: Option<String> }

pub struct Verbs { owner: HashMap<String, u8> }

impl Verbs {
    pub fn ledger() -> Verbs { Verbs::parse(ROWS, &MAPS).expect("the CLI ledger's verb rows read (words::tests)") }

    pub fn parse(rows: &str, maps: &[&str]) -> Result<Verbs, String> {
        let (mut owner, mut fab) = (HashMap::new(), HashMap::new());
        let sources = std::iter::once((rows, false)).chain(maps.iter().map(|m| (*m, true)));
        for fleet_pass in [true, false] {
            let sections = &SECTIONS[if fleet_pass { 0..FLEET_SECTIONS } else { FLEET_SECTIONS..SECTIONS.len() }];
            let table = if fleet_pass { &mut owner } else { &mut fab };
            for (text, mapped) in sources.clone() {
                for (n, line) in text.lines().enumerate().filter(|(_, l)| sections.iter().any(|s| l.contains(s))) {
                    let row: Row = fleetd_infra::json::decode(line.as_bytes()).map_err(|e| format!("verb row {}: {e}", n + 1))?;
                    let Some(verb) = sections.iter().find_map(|s| row.id.strip_prefix(s)) else { continue };
                    let duty = if mapped { row.duty } else { row.gen5_duty.as_deref().and_then(|d| d.split('-').next()).and_then(|d| d.parse().ok()) }
                        .ok_or_else(|| format!("verb row {}: {} names no duty", n + 1, row.id))?;
                    table.insert(verb.to_string(), duty);
                }
            }
        }
        for (verb, duty) in fab { owner.entry(verb).or_insert(duty); }
        Ok(Verbs { owner })
    }

    pub fn get(&self, verb: &str) -> Option<u8> { self.owner.get(verb).copied() }

    pub fn owner(&self, words: &[String]) -> Option<(String, u8)> {
        (1..=words.len()).rev().find_map(|k| { let verb = words[..k].join(" "); self.get(&verb).map(|duty| (verb, duty)) })
    }

    /// Every verb whose row names `duty`, sorted: what a census holds a duty's claims against (duty::tests).
    #[cfg(test)]
    pub(crate) fn of(&self, duty: u8) -> Vec<&str> {
        let mut verbs: Vec<&str> = self.owner.iter().filter(|(_, d)| **d == duty).map(|(v, _)| v.as_str()).collect();
        verbs.sort_unstable();
        verbs
    }

    pub fn len(&self) -> usize { self.owner.len() }
    pub fn is_empty(&self) -> bool { self.owner.is_empty() }
}

pub fn begins(words: &[String], verb: &str) -> bool {
    let verb: Vec<&str> = verb.split(' ').collect();
    words.len() >= verb.len() && words.iter().zip(&verb).all(|(w, v)| w == v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The distinct `fleet q` modes the duty maps hold (`fleet q goal` is also gen3's alias row, counted once;
    /// duty 8's four `q compat fleet` custody verbs and duty 10's `q compat fleet plan` are modes too).
    const Q_MODES: usize = 66;
    /// The verbs only a `fab` route or alias row names, which no fleet row holds (measured over the compiled ledger).
    const FAB_ONLY: usize = 72;

    fn w(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_ledger_reads_and_a_duty_map_wins_its_rows() {
        let verbs = Verbs::ledger();
        // The fleet ledger's 267 verbs (268 rows; `fleet plan` is both a route and an alias), every duty map's `fleet q`
        // mode, the Fire list script child, duty 2's `fleet expert`, `fleet team set`, and its 6 `fleet seat` map rows
        // (`helper`, `molt`, `recut`, `rerender`, `scrub-env`, `toggle`), and the 72 verbs only a `fab` row names.
        assert_eq!(verbs.len(), 267 + Q_MODES + 1 + 2 + 6 + FAB_ONLY);
        assert_eq!(verbs.get("expert"), Some(2), "duty 2's map holds the expert library's verb");
        assert_eq!(verbs.get("team set"), Some(2), "duty 2's map holds the one team writer's seat verb");
        assert_eq!(verbs.owner(&w(&["seat", "rerender"])), Some(("seat rerender".into(), 2)));
        assert_eq!(verbs.owner(&w(&["seat", "helper"])), Some(("seat helper".into(), 2)));
        assert_eq!(verbs.get("session experts"), Some(2), "duty 2's map takes the registry's gen 1 verb from duty 14");
        assert_eq!(verbs.owner(&w(&["fire", "list", "--tree", "fixture"])), Some(("fire list".into(), 14)));
        assert_eq!(verbs.owner(&w(&["fire", "start"])), Some(("fire".into(), 14)));
        // The generated ledger gives these to duties 1, 3 and 13; duty 5's map took them.
        for verb in ["q", "jobs", "heal"] {
            assert_eq!(verbs.get(verb), Some(5), "{verb}");
        }
        for verb in ["capacity", "creds"] {
            assert_eq!(verbs.get(verb), Some(10), "{verb}");
        }
        // The generated ledger names duty 1 for `fleet who`; the front serves it (its `FrontDuty`), delegating the census
        // read to fleetd-seats where the census lives.
        assert_eq!(verbs.get("who"), Some(1), "duty 1 owns fleet who");
        // The generated ledger gives bare `memory` and `memory check` to duty 1; gen3 answers every `fleet memory` word in
        // one handler (seats/ops.py memory_verb), which duty 13 serves, and duty 13's map took them.
        for verb in ["memory", "memory check", "memory gc"] {
            assert_eq!(verbs.get(verb), Some(13), "{verb}");
        }
        assert_eq!(verbs.get("heal"), Some(5), "duty 5's map still holds the verb it took from duty 13");
        assert_eq!(verbs.get("pieces"), Some(7), "duty 7's map holds fleet pieces");
    }

    #[test]
    fn a_fab_row_adds_its_verb_and_never_takes_one_a_fleet_row_holds() {
        let verbs = Verbs::ledger();
        // Duty 7's `invocation:routes:fab release` rows: gen3 sends `fab release follow status` as `release follow status`.
        for verb in [
            "release",
            "release nightly run",
            "release nightly status",
            "release nightly --install-timer",
        ] {
            assert_eq!(verbs.get(verb), Some(7), "{verb}");
        }
        // Duty 8's map row for `fab work release` wins over the generated ledger's row of the same id.
        assert_eq!(verbs.get("work release"), Some(8));
        assert_eq!(
            verbs.owner(&w(&["release", "follow", "status"])),
            Some(("release".into(), 7)),
            "the longest verb gives the call to duty 7"
        );
        assert_eq!(
            verbs.owner(&w(&["release", "nightly", "run", "--timer"])),
            Some(("release nightly run".into(), 7))
        );
        // A `fleet` row's word keeps its own duty even where a `fab` row of the same spelling names another: gen3's
        // fleet client sends that word too (`fleet dispatch` is an alias onto `fab dispatch`), so the fab row losing
        // here is what keeps a fleet call out of another duty's hands.
        for verb in [
            "dispatch",
            "preread",
            "slice-limits",
            "testset",
            "train",
            "modules",
            "ship",
            "projects",
            "advisor",
        ] {
            assert_eq!(verbs.get(verb), Some(1), "{verb}");
        }
    }

    #[test]
    fn the_longest_verb_the_words_begin_with_owns_them() {
        let verbs = Verbs::ledger();
        assert_eq!(
            verbs.owner(&w(&["q", "clock"])),
            Some(("q clock".into(), 5))
        );
        assert_eq!(
            verbs.owner(&w(&["q", "places", "--all"])),
            Some(("q places".into(), 8))
        );
        assert_eq!(verbs.owner(&w(&["q", "cost"])), Some(("q cost".into(), 10)));
        assert_eq!(
            verbs.owner(&w(&["q", "no-such-book"])),
            Some(("q".into(), 5))
        );
        // gen3's alias `fleet q goal` is its own row, duty 8's.
        assert_eq!(verbs.owner(&w(&["q", "goal"])), Some(("q goal".into(), 8)));
        assert_eq!(
            verbs.owner(&w(&["codex", "capacity", "--json"])),
            Some(("codex capacity".into(), 10))
        );
        assert_eq!(verbs.owner(&w(&["no-such-verb"])), None);
        assert!(begins(&w(&["capacity", "board"]), "capacity"));
        assert!(!begins(&w(&["capacityx"]), "capacity"));
        assert!(!begins(&w(&["accounts"]), "accounts store"));
    }

    #[test]
    fn a_row_with_no_duty_is_refused() {
        let row =
            r#"{"class":"invocation","id":"invocation:routes:fleet x","gen5_duty":"pending"}"#;
        assert!(Verbs::parse(row, &[]).is_err());
        let mapped = r#"{"class":"invocation","id":"invocation:routes:fleet x","duty":8}"#;
        assert_eq!(
            Verbs::parse(row.replace("pending", "05-bones").as_str(), &[mapped])
                .unwrap()
                .get("x"),
            Some(8)
        );
    }
}
