//! What a trunk gained between two commits, read once for every reader in the process, and the one rule by which a tip's
//! verdict ("not on the trunk yet") outlives a landing.
//!
//! The lane board (`crate::vcs`) and the owed line (fleetd-hooks facts/owed_by.rs) each asked git again about every
//! tip whenever the trunk moved: `git cherry`, `merge-tree`, the trunk window's patch ids. A verdict can only turn
//! when the trunk gains one of two things: a commit that changes exactly the paths one of the tip's own commits
//! changes (its twin, or the commit itself), or, over one or more landings, a change to every path at which the tip
//! still differed. Over that morning's 119 landings and 60 lanes that was one lane and landing in 26; a path the
//! lane shares with the landing, the rule before, was one in 4.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// What the trunk gained from one commit to a later one.
#[derive(Debug, Default, PartialEq)]
pub struct Gained {
    /// Every path a gained commit touched, one it undid later included, and every path that differs between the two ends.
    pub paths: HashSet<String>,
    /// The gained commits that are no merges, each with the paths it changed.
    pub commits: Vec<(String, BTreeSet<String>)>,
}

/// `git log` words for [`commits`]; the range follows them.
pub const COMMITS: [&str; 7] = ["log", "-c", "--name-only", "-z", "--no-renames", "--format=%x01%H %P", "--end-of-options"];
/// `git diff` words for [`paths`]; the two commits follow them.
pub const PATHS: [&str; 8] = ["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", "--ignore-submodules=none", "--end-of-options"];

/// The `git log` words whose output `git patch-id` reads; the commits follow them.
pub const PATCHES: [&str; 13] = ["-c", "diff.noprefix=false", "log", "--no-walk=unsorted", "-p", "--no-renames", "--diff-algorithm=myers", "--unified=3", "--inter-hunk-context=0", "--src-prefix=a/", "--dst-prefix=b/", "--no-ext-diff", "--no-textconv"];

/// Each commit's patch id out of `git patch-id`'s lines; None when a line is not two ids or names a commit twice.
pub fn patch_ids(out: &str) -> Option<HashMap<String, String>> {
    let mut ids = HashMap::new();
    for line in out.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let [id, commit] = words[..] else { return None };
        let hex = |s: &str| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !hex(id) || !hex(commit) || ids.insert(commit.to_owned(), id.to_owned()).is_some() { return None; }
    }
    Some(ids)
}

/// Whether one of the pairs is the same commit or the same patch.
pub fn twins(pairs: &[(String, String)], ids: &HashMap<String, String>) -> bool {
    pairs.iter().any(|(a, b)| a == b || ids.get(a).is_some_and(|id| ids.get(b) == Some(id)))
}

/// The commits a [`COMMITS`] answer names: (sha, whether it is a merge, its paths).
pub fn commits(out: &str) -> Vec<(String, bool, BTreeSet<String>)> {
    out.split('\u{1}').skip(1).filter_map(|record| {
        let mut fields = record.split('\0');
        let mut ids = fields.next()?.split_whitespace();
        let sha = ids.next()?.to_owned();
        let paths = fields.map(|p| p.trim_matches('\n')).filter(|p| !p.is_empty()).map(str::to_owned).collect();
        Some((sha, ids.count() > 1, paths))
    }).collect()
}

/// The paths a [`PATHS`] answer names.
pub fn paths(out: &str) -> impl Iterator<Item = &str> {
    out.split('\0').filter(|p| !p.is_empty())
}

/// How many moves are held: a landing is one, and a reader that slept over a few asks for a longer one.
const HELD: usize = 32;
type Moves = VecDeque<(PathBuf, String, String, Arc<Gained>)>;

/// What the trunk of the repository at `common` gained from `from` to `to` (full shas), from `ask` (a git call's words -> its
/// output, None when it did not answer 0) the first time any reader wants it. None when `to` does not descend from `from` or git
/// does not say, which is never held.
pub fn gained(common: &Path, from: &str, to: &str, mut ask: impl FnMut(&[&str]) -> Option<String>) -> Option<Arc<Gained>> {
    static MOVES: Mutex<Moves> = Mutex::new(VecDeque::new());
    let held = || {
        let moves = MOVES.lock().unwrap_or_else(|e| e.into_inner());
        let found = moves.iter().find(|(c, f, t, _)| c == common && f == from && t == to).map(|m| m.3.clone());
        found
    };
    if let Some(gained) = held() { return Some(gained); }
    ask(&["merge-base", "--is-ancestor", "--end-of-options", from, to])?;
    let log = ask(&[&COMMITS[..], &[&format!("{from}..{to}")]].concat())?;
    let ends = ask(&[&PATHS[..], &[from, to]].concat())?;
    let mut gained = Gained::default();
    for (sha, merge, touched) in commits(&log) {
        gained.paths.extend(touched.iter().cloned());
        if !merge && !touched.is_empty() { gained.commits.push((sha, touched)); }
    }
    gained.paths.extend(paths(&ends).map(str::to_owned));
    let gained = Arc::new(gained);
    let mut moves = MOVES.lock().unwrap_or_else(|e| e.into_inner());
    if moves.len() >= HELD { moves.pop_front(); }
    moves.push_back((common.to_path_buf(), from.to_owned(), to.to_owned(), gained.clone()));
    Some(gained)
}

/// A tip's verdict against the trunk, and what the trunk would have to gain to turn it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Standing {
    /// The trunk commit the verdict stands at.
    pub at: String,
    /// The verdict in its judge's own word.
    pub verdict: String,
    /// The paths where the tip differs from the trunk and that no landing has touched since it was judged.
    missing: BTreeSet<String>,
    /// The tip's own commits that are no merges.
    commits: Vec<(String, BTreeSet<String>)>,
    /// The trunk holds the tip's work: `missing` is then every path of it, and a touch of one may have taken it back.
    #[serde(default)]
    landed: bool,
}

fleetd_infra::heap_size!(Standing; at, verdict, missing, commits);

/// What a landing means for a [`Standing`].
#[derive(Debug, PartialEq)]
pub enum Turn {
    /// The verdict stands.
    Stands,
    /// It turns only if one of these pairs (the tip's commit, a gained one) is the same patch.
    Twins(Vec<(String, String)>),
    /// The tip is to be judged again.
    Judge,
}

impl Standing {
    /// `own`: the tip's commits past the trunk ([`commits`]); `mine`: the paths it changed since the two parted; `differs`:
    /// those that differ between it and the trunk. None when nothing would say that the verdict turned.
    pub fn new(at: &str, verdict: &str, own: Vec<(String, bool, BTreeSet<String>)>, mine: &BTreeSet<String>, differs: &BTreeSet<String>) -> Option<Standing> {
        let missing: BTreeSet<String> = mine.intersection(differs).cloned().collect();
        let commits = own.into_iter().filter(|(_, merge, paths)| !merge && !paths.is_empty()).map(|(sha, _, paths)| (sha, paths)).collect();
        (!missing.is_empty()).then(|| Standing { at: at.to_owned(), verdict: verdict.to_owned(), missing, commits, landed: false })
    }

    /// A tip whose work the trunk holds; `mine`: the paths it changed. None when it changed none.
    pub fn landed(at: &str, verdict: &str, mine: BTreeSet<String>) -> Option<Standing> {
        (!mine.is_empty()).then(|| Standing { at: at.to_owned(), verdict: verdict.to_owned(), missing: mine, commits: Vec::new(), landed: true })
    }

    /// Take the trunk's move to `to`.
    pub fn after(&mut self, to: &str, gained: &Gained) -> Turn {
        self.at = to.to_owned();
        if self.landed {
            return if self.missing.iter().any(|p| gained.paths.contains(p)) { Turn::Judge } else { Turn::Stands };
        }
        self.missing.retain(|p| !gained.paths.contains(p));
        if self.missing.is_empty() { return Turn::Judge; }
        let twins: Vec<(String, String)> = self.commits.iter()
            .flat_map(|(sha, paths)| gained.commits.iter().filter(move |(_, p)| p == paths).map(|(g, _)| (sha.clone(), g.clone()))).collect();
        if twins.is_empty() { Turn::Stands } else { Turn::Twins(twins) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(paths: &[&str]) -> BTreeSet<String> { paths.iter().map(|p| (*p).to_owned()).collect() }
    fn gain(commits: &[(&str, &[&str])]) -> Gained {
        let commits: Vec<(String, BTreeSet<String>)> = commits.iter().map(|(s, p)| ((*s).to_owned(), set(p))).collect();
        Gained { paths: commits.iter().flat_map(|(_, p)| p.iter().cloned()).collect(), commits }
    }

    #[test]
    fn a_verdict_turns_only_on_a_twins_paths_or_when_every_missing_path_moved() {
        let own = || vec![("c1".to_owned(), false, set(&["a", "b"])), ("m".to_owned(), true, set(&["z"])), ("c2".to_owned(), false, set(&["hot"]))];
        let judged = || Standing::new("t0", "no", own(), &set(&["a", "b", "hot"]), &set(&["a", "b", "hot", "elsewhere"])).unwrap();
        let mut s = judged();
        assert_eq!(s.after("t1", &gain(&[("g", &["x"])])), Turn::Stands);
        assert_eq!(s.after("t2", &gain(&[("g", &["a", "x"])])), Turn::Stands, "one shared path is no land");
        assert_eq!(s.after("t3", &gain(&[("g", &["hot"]), ("h", &["z"])])), Turn::Twins(vec![("c2".into(), "g".into())]));
        assert_eq!(s.after("t4", &gain(&[("g", &["b", "x"])])), Turn::Judge, "the last of the missing paths, over three landings");
        assert_eq!(judged().after("t1", &gain(&[("c1", &["a", "b"])])), Turn::Twins(vec![("c1".into(), "c1".into())]), "the commit itself");
        assert!(Standing::new("t0", "no", own(), &set(&["a"]), &set(&["b"])).is_none());
        let mut held = Standing::landed("t0", "yes", set(&["a", "b"])).unwrap();
        assert_eq!((held.after("t1", &gain(&[("g", &["x"])])), held.after("t2", &gain(&[("g", &["b"])]))), (Turn::Stands, Turn::Judge), "a touch may take it back");
    }

    #[test]
    fn a_move_is_read_once_and_a_failed_read_is_not_held() {
        let common = std::env::temp_dir().join(format!("trunkgain-{}", std::process::id()));
        let mut asked = 0;
        let mut ask = |ok: bool| gained(&common, "from", "to", |words| {
            asked += 1;
            match words[0] {
                "merge-base" => ok.then(String::new),
                "log" => Some("\u{1}c1 p1\0\na\0b\0\u{1}m p1 p2\0\nmerged\0".to_owned()),
                _ => Some("a\0ends\0".to_owned()),
            }
        });
        assert_eq!(ask(false), None);
        let got = ask(true).unwrap();
        assert_eq!(got.commits, vec![("c1".to_owned(), set(&["a", "b"]))]);
        assert_eq!(got.paths, ["a", "b", "merged", "ends"].map(str::to_owned).into());
        assert_eq!(ask(true).unwrap(), got);
        assert_eq!(asked, 1 + 3, "one refusal, then one read for all");
    }
}
