
pub mod export;
pub mod reach;

use std::path::Path;
use std::time::Duration;

/// One ordinary git read in the push hook's checks (rev-parse, merge-base, cat-file, ls-tree, show) reads as failed after a
/// minute: a hook's git reads were never meant to outlive a push.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// The private-lines scan's heavier reads (the empty-tree hash, the base..head diff) get two.
const LINES_TIMEOUT: Duration = Duration::from_secs(120);

/// The push hook's git subprocess bounds.
#[derive(Clone, Copy, Debug)]
pub struct GitBounds {
    /// One ordinary git read.
    pub call: Duration,
    /// The private-lines scan's heavier reads.
    pub scan: Duration,
}

impl Default for GitBounds {
    fn default() -> Self {
        Self { call: GIT_TIMEOUT, scan: LINES_TIMEOUT }
    }
}

/// Verdict of listing first-parent merges in `tip ^old`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeWalk {
    Ok { merges: Vec<String> },
    Unknown(String),
}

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
