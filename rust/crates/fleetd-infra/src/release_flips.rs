//! When this host's release last flipped, as the release follower records it (`follow-state.json` in its estate).
//!
//! Three readers still took it for the flips' record: the incident watch's flip hold, `fleet q lands` and the
//! doctor's unanswered hooks.
use std::path::Path;

use serde_json::Value;

use crate::reading::{self, Unread};

/// The state's name in the follower's estate, the directory `release.follow.estate_root` names.
pub const STATE: &str = "follow-state.json";

/// One release flip: the commit it made live, and when (an epoch second).
#[derive(Clone, Debug, PartialEq)]
pub struct Flip {
    pub commit: String,
    pub at: f64,
}

/// The flips the state at `path` keeps, oldest first: each watch it ended, the watch it holds, and the last flip. A
/// state with no flip is an empty list; one that is absent or does not read says which.
pub fn read(path: &Path) -> Result<Vec<Flip>, Unread> {
    let bytes = reading::read(path, 0.0, None, crate::fs::read_regular)?;
    let state: Value = serde_json::from_slice(&bytes).map_err(|e| Unread::Failed(path.to_path_buf(), e.to_string()))?;
    let mut flips: Vec<Flip> = Vec::new();
    let ended = state.get("watch_ends").and_then(Value::as_array).into_iter().flatten();
    for watch in ended.chain(state.get("watch")) {
        if let (Some(sha), Some(at)) = (watch.get("sha").and_then(Value::as_str), watch.get("armed_at").and_then(Value::as_f64)) {
            flips.push(Flip { commit: sha.to_owned(), at });
        }
    }
    flips.sort_by(|a, b| a.at.total_cmp(&b.at));
    if let Some(at) = state.get("last_flip_at").and_then(Value::as_f64) {
        // The commit of the last flip: the watch armed for it, else what the state says is live.
        let live = ["/lag/release", "/last/live"].iter().find_map(|p| state.pointer(p).and_then(Value::as_str));
        let known = flips.last().is_some_and(|f| f.at >= at || live == Some(f.commit.as_str()));
        if let Some(commit) = live.filter(|_| !known) {
            flips.push(Flip { commit: commit.to_owned(), at });
        }
    }
    Ok(flips)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flips_are_the_followers_watches_and_its_last_flip() {
        let dir = std::env::temp_dir().join(format!("g5-release-flips-{}", std::process::id()));
        let path = dir.join("estate").join(STATE);
        assert_eq!(read(&path), Err(Unread::Absent(path.clone())));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let put = |doc: Value| std::fs::write(&path, doc.to_string()).unwrap();
        let ends = serde_json::json!([{"sha": "b", "armed_at": 200, "ended_at": 260}, {"sha": "a", "armed_at": 100, "ended_at": 160}]);
        put(serde_json::json!({"watch_ends": ends, "last_flip_at": 300, "last": {"live": "c"}}));
        let flip = |commit: &str, at: f64| Flip { commit: commit.into(), at };
        assert_eq!(read(&path).unwrap(), [flip("a", 100.0), flip("b", 200.0), flip("c", 300.0)]);
        put(serde_json::json!({"watch_ends": ends, "watch": {"sha": "c", "armed_at": 301}, "last_flip_at": 300, "last": {"live": "c"}}));
        assert_eq!(read(&path).unwrap().len(), 3, "the watch armed for the last flip is that flip");
        std::fs::write(&path, "{torn").unwrap();
        assert!(matches!(read(&path), Err(Unread::Failed(..))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
