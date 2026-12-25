
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use fleetd_infra::child::{capped, QUIET_GIT};

/// What a lane records about its task: the binding git config holds and the task its name cites. Either, both or
/// neither; two that disagree are both kept, so a reader that must not guess can measure each.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LaneTask {
    /// `branch.<lane>.fabTask` in the repository the lane lives in.
    pub recorded: Option<String>,
    /// The task the lane's name cites.
    pub cited: Option<String>,
}

impl LaneTask {
    /// Every row the lane is bound to, the recorded one first, each once. A binding and a citation that disagree are
    /// both returned: a reader that refuses on a row measures each, so a contradiction never clears a tip.
    pub fn rows(&self) -> Vec<String> {
        let mut rows: Vec<String> = Vec::new();
        for r in [&self.recorded, &self.cited].into_iter().flatten() {
            if !rows.contains(r) {
                rows.push(r.clone());
            }
        }
        rows
    }
}

/// The task a lane name cites: a literal `task/N` anywhere in it, else a leading 5-6 digit number (after `lane/`)
/// that is followed by no letter or digit.
fn literal_task_from_lane(lane: &str) -> Option<String> {
    if let Some(pos) = lane.find("task/") {
        let rest = &lane[pos + 5..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return Some(format!("task/{digits}"));
        }
    }
    let tail = lane.strip_prefix("lane/").unwrap_or(lane);
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    if (5..=6).contains(&digits.len())
        && tail[digits.len()..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric())
    {
        return Some(format!("task/{digits}"));
    }
    None
}

/// What `lane` records about its task in the repository at `repo`. A binding git does not answer is read as none.
pub fn lane_task(repo: &Path, lane: &str) -> LaneTask {
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT)
        .arg("-C")
        .arg(repo)
        .args(["config", "--get", &format!("branch.{lane}.fabTask")]);
    let stored = match capped(&mut cmd, None, Duration::from_secs(10), 4096) {
        Ok(out) if out.ok() => out.out_text().trim().to_owned(),
        _ => String::new(),
    };
    LaneTask {
        recorded: (!stored.is_empty()).then_some(stored),
        cited: literal_task_from_lane(lane),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lanetask-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ok = Command::new("git").args(["init", "-q"]).arg(&d).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
        assert!(ok.success());
        d
    }

    fn bind(d: &Path, lane: &str, task: &str) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(d)
            .args(["config", &format!("branch.{lane}.fabTask"), task])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(ok.success());
    }

    #[test]
    fn a_lane_reads_its_recorded_row_its_cited_row_or_none() {
        let d = repo("rows");
        bind(&d, "ns-work", "task/71001");
        assert_eq!(lane_task(&d, "ns-work").rows(), vec!["task/71001".to_owned()], "the recorded binding");
        assert_eq!(lane_task(&d, "lane/72023-preview").rows(), vec!["task/72023".to_owned()], "the cited number");
        assert!(lane_task(&d, "ns-free").rows().is_empty(), "a lane bound to nothing names no row");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_contradictory_lane_names_both_rows() {
        let d = repo("contra");
        bind(&d, "lane/72023-x", "task/71002");
        let lt = lane_task(&d, "lane/72023-x");
        assert_eq!(lt.rows(), vec!["task/71002".to_owned(), "task/72023".to_owned()], "both are measured");
        let _ = std::fs::remove_dir_all(&d);
    }
}
