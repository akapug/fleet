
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
struct Row { id: String, #[serde(default)] duty: Option<u8>, #[serde(default)] current_duty: Option<String> }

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
                    let duty = if mapped { row.duty } else { row.current_duty.as_deref().and_then(|d| d.split('-').next()).and_then(|d| d.parse().ok()) }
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

    const Q_MODES: usize = 69;
    /// The verbs only a `fab` route or alias row names, which no fleet row holds (measured over the compiled ledger).
    const FAB_ONLY: usize = 72;

    fn w(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_ledger_reads_and_a_duty_map_wins_its_rows() {
        let verbs = Verbs::ledger();
        // The fleet ledger's 269 verbs (270 rows; `fleet plan` is both a route and an alias; duty 2's map adds `fleet sessions resume` and `fleet watch`), every duty map's `fleet q`
        // mode, the Fire list script child, duty 2's `fleet expert`, `fleet team`, `fleet team set`, and its 6 `fleet seat` map rows
        // (`helper`, `molt`, `recut`, `rerender`, `scrub-env`, `toggle`), and the 72 verbs only a `fab` row names.
        assert_eq!(verbs.len(), 269 + Q_MODES + 1 + 3 + 6 + FAB_ONLY);
        assert_eq!(verbs.get("expert"), Some(2), "duty 2's map holds the expert library's verb");
        assert_eq!(verbs.get("team set"), Some(2), "duty 2's map holds the one team writer's seat verb");
        assert_eq!(verbs.owner(&w(&["seat", "rerender"])), Some(("seat rerender".into(), 2)));
        assert_eq!(verbs.owner(&w(&["seat", "helper"])), Some(("seat helper".into(), 2)));
        assert_eq!(verbs.get("session experts"), Some(2), "duty 2's map takes the registry's early verb from duty 14");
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
        for verb in ["memory", "memory check", "memory gc"] {
            assert_eq!(verbs.get(verb), Some(13), "{verb}");
        }
        assert_eq!(verbs.get("heal"), Some(5), "duty 5's map still holds the verb it took from duty 13");
        assert_eq!(verbs.get("pieces"), Some(7), "duty 7's map holds fleet pieces");
    }

    #[test]
    fn a_fab_row_adds_its_verb_and_never_takes_one_a_fleet_row_holds() {
        let verbs = Verbs::ledger();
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
        assert_eq!(verbs.owner(&w(&["q", "goal"])), Some(("q goal".into(), 12)));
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
            r#"{"class":"invocation","id":"invocation:routes:fleet x","current_duty":"pending"}"#;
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
