
pub mod export;
pub mod reach;
pub mod selection;

use serde_json::Value;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const RANGE_MERGES_MAX: usize = 64;

/// `land.pushhook.git_timeout_s` (1..=600, default 60): seconds one ordinary git read in the push
/// hook's checks (rev-parse, merge-base, cat-file, ls-tree, show) may run before it reads as failed.
pub const GIT_TIMEOUT_KEY: &str = "land.pushhook.git_timeout_s";
/// `land.pushhook.lines_timeout_s` (1..=3600, default 120): seconds one of the private-lines scan's
/// heavier git reads (the empty-tree hash, the base..head diff) may run before it reads as failed.
pub const LINES_TIMEOUT_KEY: &str = "land.pushhook.lines_timeout_s";
const GIT_TIMEOUT_DEFAULT: Duration = Duration::from_secs(60);
const LINES_TIMEOUT_DEFAULT: Duration = Duration::from_secs(120);

/// The push hook's git subprocess bounds: the fab home's host override over the shipped defaults,
/// read by the same document and `over` law the lander reads its own settings by.
#[derive(Clone, Copy, Debug)]
pub struct GitBounds {
    /// One ordinary git read.
    pub call: Duration,
    /// The private-lines scan's heavier reads.
    pub scan: Duration,
}

impl Default for GitBounds {
    fn default() -> Self {
        Self { call: GIT_TIMEOUT_DEFAULT, scan: LINES_TIMEOUT_DEFAULT }
    }
}

impl GitBounds {
    /// The bounds `fab_home`'s host override names, each within its law, else the shipped default.
    pub fn load(fab_home: &Path) -> Self {
        let mut b = Self::default();
        let doc = super::lander::override_doc(fab_home);
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let int = |key: &str, lo: i64, hi: i64| {
            super::lander::over(&doc, key, at).and_then(Value::as_i64).filter(|n| (lo..=hi).contains(n))
        };
        if let Some(n) = int(GIT_TIMEOUT_KEY, 1, 600) {
            b.call = Duration::from_secs(n as u64);
        }
        if let Some(n) = int(LINES_TIMEOUT_KEY, 1, 3600) {
            b.scan = Duration::from_secs(n as u64);
        }
        b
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
