//! The tab groups of an Orca workspace, and a tab put into one of them.
//!
//! `terminal.list` answers each workspace's window layout: a tree of splits whose leaves are tab groups, the first side of a
//! horizontal split on the left. A new tab opens in whatever group is active, and neither the CLI nor `terminal.create` names
//! another, so a tab is moved after it stands (`session.tabs.move`). A group goes with its last tab, so its id is good for one
//! look only. A window that owns the layout applies a move after Orca answered it, so the list says where the tab is, never
//! the answer. Which group a seat belongs in is the caller's to say (`duty/tiergroup.rs`).

use super::samepane::Asked;
use super::*;
use serde_json::{json, Value};
use std::time::Instant;

/// The groups under a layout node, first side first.
fn groups_under(node: &Value, into: &mut Vec<TabGroup>) {
    fn panes_under(node: &Value, into: &mut Vec<String>) {
        if let (Some(tab), Some(leaf)) = (node.get("tabId").and_then(Value::as_str), node.get("leafId").and_then(Value::as_str)) {
            into.push(format!("{tab}:{leaf}"));
        }
        ["first", "second"].iter().filter_map(|side| node.get(*side)).for_each(|n| panes_under(n, into));
    }
    if let Some(tabs) = node.get("tabs").and_then(Value::as_array) {
        let mut panes = Vec::new();
        tabs.iter().filter_map(|t| t.get("panes")).for_each(|n| panes_under(n, &mut panes));
        into.push(TabGroup { id: node.get("groupId").and_then(Value::as_str).unwrap_or_default().to_owned(), panes });
    }
    ["first", "second"].iter().filter_map(|side| node.get(*side)).for_each(|n| groups_under(n, into));
}

impl Orca {
    /// The groups of the workspace pane `key` stands in, left to right; None when Orca's layout shows no such pane.
    pub(super) fn groups_around(&self, key: &str) -> Result<Option<TabGroups>, HostError> {
        let runtime = self.runtime().ok_or_else(|| HostError::unreadable("Orca's runtime is not here"))?;
        let (reply, _) = self.look(&runtime, self.host_timeout_s).ok_or_else(|| HostError::unreadable("Orca's list did not read"))?;
        Ok(reply.get("visualLayouts").and_then(Value::as_array).into_iter().flatten().find_map(|layout| {
            let mut groups = Vec::new();
            groups_under(layout.get("root")?, &mut groups);
            let worktree = layout.get("worktreeId").and_then(Value::as_str)?.to_owned();
            Some(TabGroups { worktree, groups }).filter(|g| g.of(key).is_some())
        }))
    }

    /// Put the tab of pane `key` where `to` says and look until the list shows it there: the groups then.
    pub(super) fn moved_to_group(&self, key: &str, from: &TabGroups, to: &GroupMove) -> Result<TabGroups, HostError> {
        let runtime = self.runtime().ok_or_else(|| HostError::unreadable("Orca's runtime is not here"))?;
        let mut ask = json!({"worktree": format!("id:{}", from.worktree), "tabId": tab_of(key)});
        match to {
            GroupMove::Into(group) => {
                ask["kind"] = json!("move-to-group");
                ask["targetGroupId"] = json!(group);
            }
            GroupMove::Beside { group, left } => {
                ask["kind"] = json!("split");
                ask["targetGroupId"] = json!(group);
                ask["splitDirection"] = json!(if *left { "left" } else { "right" });
            }
        }
        match self.ask(&runtime, "session.tabs.move", ask) {
            Asked::Refused(err) => return Err(err),
            Asked::Unsent => return Err(HostError::unreadable("Orca's runtime did not answer")),
            // Whether it was done is the list's to say.
            Asked::Answered(_) | Asked::Unknown(_) => {}
        }
        let there = |now: &TabGroups| now.of(key).is_some_and(|at| match to {
            GroupMove::Into(group) => at.id == *group,
            GroupMove::Beside { .. } => from.groups.iter().all(|g| g.id != at.id),
        });
        let deadline = Instant::now() + safe_duration_secs(start_wait_cap(self.host_timeout_s), 0.0);
        loop {
            if let Ok(Some(now)) = self.groups_around(key) {
                if there(&now) { return Ok(now); }
            }
            let left_s = deadline.saturating_duration_since(Instant::now()).as_secs_f64();
            if left_s <= 0.0 { return Err(HostError::unreadable("Orca took the move, and its list does not show the tab there")); }
            sleep_short(self.same_pane.poll_s.min(left_s));
        }
    }
}
