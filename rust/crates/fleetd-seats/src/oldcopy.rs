
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// What the settings call an old copy: a tree that holds every marker, or a folder they name.
pub struct Known {
    markers: Vec<String>,
    named: Vec<PathBuf>,
}

/// An old copy by its real folder. `legacy`: its markers say so, not a setting. `date`: the day its git last moved.
pub struct OldCopy {
    pub root: PathBuf,
    pub legacy: bool,
    pub date: Option<String>,
}

impl Known {
    pub fn read(setting: &dyn Fn(&str) -> Option<Value>) -> Known {
        let words = |key: &str| setting(key).and_then(|v| v.as_array().cloned()).unwrap_or_default().iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)).collect::<Vec<_>>();
        let named = words("legacy_fence.old_copies").iter().filter_map(|p| fs::canonicalize(p).ok()).collect();
        Known { markers: words("legacy_fence.tree_markers"), named }
    }

    /// The old copy `real`, a path with no link in it, stands in. The markers are looked for no higher than the checkout
    /// around it. `clean` holds folders an earlier look found in no marked tree, and gets the ones this look finds.
    pub fn at(&self, real: &Path, clean: &mut HashSet<PathBuf>) -> Option<OldCopy> {
        let found = |root: &Path, legacy| Some(OldCopy { root: root.to_owned(), legacy, date: last_moved(root) });
        if let Some(root) = self.named.iter().find(|n| real.starts_with(n)) { return found(root, false); }
        if self.markers.is_empty() { return None; }
        let mut passed = Vec::new();
        for dir in real.ancestors().filter(|d| d.parent().is_some()) {
            if clean.contains(dir) { break; }
            if self.markers.iter().all(|m| fs::metadata(dir.join(m)).is_ok()) { return found(dir, true); }
            passed.push(dir.to_owned());
            if fs::symlink_metadata(dir.join(".git")).is_ok() { break; }
        }
        // The path itself may be a file, or a folder still to be filled: only what lies above it is remembered.
        clean.extend(passed.into_iter().skip(1));
        None
    }
}

/// The day (UTC) a checkout's HEAD last moved, by the last line of its reflog; none without one.
fn last_moved(top: &Path) -> Option<String> {
    let gitdir = fs::symlink_metadata(top.join(".git")).ok().and_then(|_| fleetd_infra::revlist_cache::gitdirs_no_spawn(top))?.0;
    let (tail, _) = fleetd_infra::filecache::read_tail(&gitdir.join("logs/HEAD"), 4096).ok()?;
    let tail = String::from_utf8_lossy(&tail).into_owned();
    let who = tail.trim_end().lines().last()?.split('\t').next()?;
    let at = who.rsplit(' ').nth(1)?.parse::<i64>().ok()?;
    let (y, m, d) = fleetd_infra::time::civil_from_days(at.div_euclid(86_400));
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// The checkout fleet measures as its own: `land.meter.repo`, else `keeper_lag.repo`, else the `home_repo` of the release at
/// `release_root`; None when none names one.
pub fn measured_repo(setting: &dyn Fn(&str) -> Option<Value>, release_root: Option<&Path>) -> Option<String> {
    let text = |v: Option<Value>| v.and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned));
    ["land.meter.repo", "keeper_lag.repo"].into_iter().find_map(|k| text(setting(k))).or_else(|| home_repo(release_root))
}

/// The checkout the release at `release_root` serves, by its manifest.
pub fn home_repo(release_root: Option<&Path>) -> Option<String> {
    let raw = fleetd_infra::fs::read_regular(&release_root?.join("artifact-manifest.json")).ok()?;
    let doc: Value = serde_json::from_slice(&raw).ok()?;
    doc.get("home_repo")?.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}
