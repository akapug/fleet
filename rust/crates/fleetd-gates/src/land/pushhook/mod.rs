//! Duty 4 pushhook checks: reachability census (`reach`), export check (`export`), lane-receipt selection (`selection`),
//! and bounded first-parent merge range walk (gen3 `a5968d898259`).

pub mod export;
pub mod reach;
pub mod selection;

use std::path::Path;
use std::time::Duration;

/// gen3 `land/pushhook/landmerge.py::RANGE_MERGES_MAX`.
pub const RANGE_MERGES_MAX: usize = 64;

/// Verdict of listing first-parent merges in `tip ^old`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeWalk {
    Ok { merges: Vec<String> },
    Unknown(String),
}

/// Bounded first-parent merge walk over `tip ^old` (gen3 `a5968d898259` `landmerge._range_merges`).
pub fn range_merges(dir: &Path, tip: &str, old: &str, max_merges: usize, bound: Duration) -> RangeWalk {
    let limit = format!("--max-count={}", max_merges.saturating_add(1));
    let not_old = format!("^{old}");
    let ran = crate::land::git::run(dir, &["rev-list", "--first-parent", "--merges", &limit, tip, &not_old], bound, &[]);
    let (t12, o12) = (crate::land::git::short(tip), crate::land::git::short(old));
    if !ran.ok() {
        return RangeWalk::Unknown(format!(
            "the merges the pushed tip {t12} carries past the trunk {o12} cannot be listed, so whether one of them was built wrong is UNMEASURED: {}",
            ran.said(200)
        ));
    }
    let merges: Vec<String> = ran.out.split_whitespace().map(str::to_owned).collect();
    if merges.len() > max_merges {
        let head = format!(
            "the pushed tip {t12} carries more than {max_merges} merges past the trunk {o12} on its first-parent line, the most this rung reads one by one (landmerge.RANGE_MERGES_MAX; a land carries at most its train's merges, 11 measured), so whether one of them was built wrong is UNMEASURED and none was walked"
        );
        let tail = match crate::land::git::shallow_cut(dir, bound) {
            Some(cut) => format!(
                "\nthis checkout is shallow ({cut}): git reads the history beneath the cut as absent, so ^{o12} excludes almost nothing; run `git fetch --unshallow` on the trunk's remote, then push again"
            ),
            None => "\nland the lane in smaller pieces, or squash its catch-up merges onto the trunk".to_owned(),
        };
        return RangeWalk::Unknown(format!("{head}{tail}"));
    }
    RangeWalk::Ok { merges }
}
