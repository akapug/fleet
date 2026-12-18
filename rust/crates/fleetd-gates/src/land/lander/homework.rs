
use super::super::git::Repo;
use super::{rung_refusal, Lander, RungRefusal, RUNG};
use std::path::Path;

pub(crate) const LANE_RECEIPTS_KEY: &str = "push.tests_accept_lane_receipts";
pub(crate) const ITEMS_NAMED_KEY: &str = "land.homework_items_named";
pub(crate) const COMMAND_KEY: &str = "land.homework_command";
pub(crate) const PART_MODULES_KEY: &str = "land.homework_part_modules";
pub(crate) const COMMAND: &str = "M=$(python3.14 scripts/focused.py) && fab test --repo . --isolated-home -- python3.14 -m tests $M";
const HELD_AFTER: &str = "failed again alone: ";

pub(crate) fn held(lines: &[String]) -> Option<Vec<String>> {
    let line = lines.iter().find(|l| rung_refusal(l) == Some(RungRefusal::NewRed))?;
    let said = super::super::git::py_strip(line).strip_prefix(RUNG)?;
    let ids = said.split_once(HELD_AFTER).map(|(_, rest)| rest).unwrap_or("");
    let ids = ids.split(';').next().unwrap_or("");
    Some(ids.split_whitespace().map(str::to_owned).collect())
}

fn ran_it(ran: &[String], red: &str) -> bool {
    ran.iter().any(|m| m == red || m.starts_with(&format!("{red}.")) || red.starts_with(&format!("{m}.")))
}

pub(crate) fn said(held: &[String], ran: &[String], named: usize, command: &str, parts: usize) -> Option<String> {
    let mut unran: Vec<&String> = held.iter().filter(|t| !ran_it(ran, t)).collect();
    if unran.is_empty() {
        return None;
    }
    unran.sort();
    unran.dedup();
    let more = unran.len().saturating_sub(named);
    let names: Vec<&str> = unran.iter().take(named).map(|s| s.as_str()).collect();
    Some(format!(
        "HOMEWORK: before `fleet land --apply`, run `fleet land check`, then `{command}` on the committed lane tip (in parts \
         of at most {parts} modules); this rung reuses those green receipts of the same tree ({LANE_RECEIPTS_KEY}) and runs only \
         the rest; the lane's receipts ran none of: {}{}",
        names.join(" "),
        if more > 0 { format!(" and {more} more") } else { String::new() }
    ))
}

fn trees(repo: &Repo, head: &str, base: &str, walk_max: usize, skew: i64) -> Vec<String> {
    let Ok(commit) = repo.commit(head) else { return Vec::new() };
    let mut trees = vec![commit.tree];
    for parent in commit.parents {
        if repo.is_ancestor(&parent, base, walk_max, skew).unwrap_or(false) {
            continue;
        }
        if let Ok(p) = repo.commit(&parent) {
            if !trees.contains(&p.tree) {
                trees.push(p.tree);
            }
        }
    }
    trees
}

impl Lander {
    /// The HOMEWORK line of a push the gate refused (its `lines`), when it is a NEW RED the lane's receipts never ran:
    /// duty 3's receipts of the pushed head's tree and the lane tip's (`LaneReceipts`), asked only for a NEW RED and only
    /// with `push.tests_accept_lane_receipts` on; None when no receipt door is bound or none read.
    pub(super) fn homework(&self, where_: &Path, repo: &Repo, head: &str, base: &str, lines: &[String]) -> Option<String> {
        let s = self.settings();
        if !s.lane_receipts {
            return None;
        }
        let held = held(lines)?;
        if held.is_empty() {
            return None;
        }
        let receipts = self.receipts()?;
        let ran = receipts.ran(where_, &trees(repo, head, base, s.walk_max, s.clock_skew))?;
        said(&held, &ran, s.homework_items, &s.homework_command, s.homework_part_modules)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_held_reds_stop_at_the_clause_after_them() {
        let lines = strs(&[
            "remote: noise",
            "[fab push-tests] REFUSED: NEW RED, failed again alone: tests.b tests.a; the job stopped at it (push.answer_caused_stop): 3 of 9 selected module(s) never ran",
        ]);
        assert_eq!(held(&lines), Some(strs(&["tests.b", "tests.a"])));
        assert_eq!(held(&strs(&["[fab push-tests] REFUSED: NOTHING RAN"])), None);
    }

    #[test]
    fn a_red_the_lane_ran_by_module_or_test_is_not_homework() {
        let ran = strs(&["tests.test_pieces", "tests.test_b.Case.test_y"]);
        assert_eq!(said(&strs(&["tests.test_pieces.Case.test_x", "tests.test_b"]), &ran, 5, COMMAND, 500), None);
        let line = said(&strs(&["tests.test_c", "tests.test_pieces.Case.test_x"]), &ran, 5, COMMAND, 500).unwrap();
        assert!(line.ends_with("ran none of: tests.test_c"), "{line}");
        assert!(line.contains("(in parts of at most 500 modules)"), "{line}");
        let line = said(&strs(&["tests.test_c"]), &ran, 5, COMMAND, 120).unwrap();
        assert!(line.contains("(in parts of at most 120 modules)"), "{line}");
    }
}
