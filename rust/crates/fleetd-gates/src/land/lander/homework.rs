//! The HOMEWORK line of a land refused for a NEW RED its lane never ran (gen3 land/pushhook/pushtests.py HOMEWORK and
//! homework_said, 5f0bd0d3e4cb with 682f706acf98; blackbox/04-gates-land-judge/gap-land-refusal-names-the-homework.json).
//! The land service says it (DECISIONS 12-04, duty 4 records, design call A, item 5): it alone holds the lane, its tip's
//! tree and duty 3's receipts of that tree (`land::ports::LaneReceipts`), whatever gate the push's hook runs. 24 h to 12-03
//! on gen3: 82 land runs refused at the rung, NEW RED on 53 lanes, mostly guards the lane never ran, each costing a rung.

use super::super::git::Repo;
use super::{rung_refusal, Lander, RungRefusal, RUNG};
use std::path::Path;

/// gen3 pushtests.py LANE_RECEIPTS_KEY: whether a land stands on the lane's own green test runs of its tree. Off, the rung
/// reads no receipts and a refusal says nothing of homework (gen3 homework_said: `got` None).
pub(crate) const LANE_RECEIPTS_KEY: &str = "push.tests_accept_lane_receipts";
/// gen5's key for gen3 pushtests.py ITEMS_NAMED (5): how many unran reds the line names before it counts the rest.
pub(crate) const ITEMS_NAMED_KEY: &str = "land.homework_items_named";
/// gen5's key for the homework's command words (gen3 HOMEWORK's focused selection under `fab test --isolated-home` on
/// the committed lane tip): the project's own selection, so a project whose selector is another names its own.
pub(crate) const COMMAND_KEY: &str = "land.homework_command";
/// gen5's key for the part size gen3 HOMEWORK names (500): how many modules one homework job carries.
pub(crate) const PART_MODULES_KEY: &str = "land.homework_part_modules";
/// gen3 HOMEWORK's command words, the default of `land.homework_command`.
pub(crate) const COMMAND: &str = "M=$(python3.14 scripts/focused.py) && fab test --repo . --isolated-home -- python3.14 -m tests $M";
/// The words before the held reds in the rung's NEW RED line (gen3 pushtests.py :6202 and :6410).
const HELD_AFTER: &str = "failed again alone: ";

/// The reds a NEW RED refusal held, as the rung's REFUSED line names them (gen3 pushtests.py :6202, :6410: the sorted held
/// ids, then at most a `; ...` clause, stopped_said), from the push's lines; None when no line is a NEW RED refusal.
pub(crate) fn held(lines: &[String]) -> Option<Vec<String>> {
    let line = lines.iter().find(|l| rung_refusal(l) == Some(RungRefusal::NewRed))?;
    let said = super::super::git::py_strip(line).strip_prefix(RUNG)?;
    let ids = said.split_once(HELD_AFTER).map(|(_, rest)| rest).unwrap_or("");
    let ids = ids.split(';').next().unwrap_or("");
    Some(ids.split_whitespace().map(str::to_owned).collect())
}

/// gen3 pushtests.py _holds and homework_said's test: whether the lane's receipts `ran` (modules or test ids) ran `red`:
/// one names it or a test in it, or names the module it is a test of.
fn ran_it(ran: &[String], red: &str) -> bool {
    ran.iter().any(|m| m == red || m.starts_with(&format!("{red}.")) || red.starts_with(&format!("{m}.")))
}

/// gen3 pushtests.py homework_said: the HOMEWORK line for a refusal holding `held` when the lane's receipts (`ran`) ran
/// none of some of them, naming the unran ones sorted, at most `named` of them and `and N more`, and the homework run in
/// parts of at most `parts` modules; None when the lane ran every red (the merge of main turned it red: the merge's, not
/// missing homework).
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

/// gen3 pushtests.py lane_read's trees: the pushed head's tree and the tree of each of its parents the trunk `base` does
/// not hold (the lane's tip before the land merged main). A tree that does not read is left out.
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
        // gen3 pushtests.py:504's part size is the setting's default; another value is said as set.
        assert!(line.contains("(in parts of at most 500 modules)"), "{line}");
        let line = said(&strs(&["tests.test_c"]), &ran, 5, COMMAND, 120).unwrap();
        assert!(line.contains("(in parts of at most 120 modules)"), "{line}");
    }
}
