//! The agents Orca itself says wait on a person: every pane in one `worktree.ps`, over the runtime socket only. Orca
//! hears it from the agent's own hooks, so it holds when a CLI redraws its menu and the screen reader goes blind.

use super::*;
use serde_json::{json, Value};

/// How long the one call may take.
const WAIT_S: f64 = 5.0;
/// Rows asked for: Orca pages at 200 and a machine here keeps more workspaces than that. A pane past the page is one
/// Orca said nothing of.
const ROWS: u64 = 10_000;
/// The most of a tool's input that is kept as the question's words.
const WORDS: usize = 400;

impl Orca {
    pub(super) fn waiting_panes(&self) -> Result<BTreeMap<String, Waiting>, HostError> {
        let runtime = self.runtime().ok_or_else(|| HostError::unreadable("Orca's runtime is not here"))?;
        let ask = |method, params| runtime_call(&runtime, method, Some(params), self.cap(Some(WAIT_S)).max(0.1));
        let mut reply = ask("worktree.ps", json!({"limit": ROWS}))?;
        // Orca's window, once restarted, no longer says the handle of a pane opened before; its list of terminals still
        // does. Asked only when a waiting agent has none.
        if agents(&mut reply).any(|a| a["state"] == "waiting" && a["address"].is_null()) {
            address_by_pane(&mut reply, &ask("terminal.list", json!({"includeVisualLayouts": false}))?);
        }
        waiting_from(&reply)
    }
}

fn agents(reply: &mut Value) -> impl Iterator<Item = &mut Value> {
    reply["worktrees"].as_array_mut().into_iter().flatten().filter_map(|row| row["agents"].as_array_mut()).flatten()
}

/// Give each agent of a `worktree.ps` reply that names no handle the one `terminals`, a `terminal.list` reply, has for its pane.
pub fn address_by_pane(reply: &mut Value, terminals: &Value) {
    let by_pane: BTreeMap<String, &Value> = terminals["terminals"].as_array().into_iter().flatten()
        .filter_map(|t| Some((format!("{}:{}", t["tabId"].as_str()?, t["leafId"].as_str()?), &t["handle"]))).collect();
    for agent in agents(reply).filter(|a| a["address"].is_null()) {
        if let Some(handle) = agent["paneKey"].as_str().and_then(|pane| by_pane.get(pane)) { agent["address"] = (*handle).clone(); }
    }
}

/// The panes of a `worktree.ps` reply whose live agent waits, by terminal handle. A reply with no workspace list is
/// unreadable, never one where nothing waits.
pub fn waiting_from(reply: &Value) -> Result<BTreeMap<String, Waiting>, HostError> {
    let rows = reply.get("worktrees").and_then(Value::as_array).ok_or_else(|| HostError::unreadable("orca worktree.ps names no worktrees"))?;
    let agents = rows.iter().filter_map(|row| row.get("agents").and_then(Value::as_array)).flatten();
    Ok(agents.filter_map(|agent| {
        let text = |key: &str| agent.get(key).and_then(Value::as_str).unwrap_or_default();
        if text("state") != "waiting" || agent.get("hasLivePty") != Some(&Value::Bool(true)) || text("address").is_empty() {
            return None;
        }
        let since = agent.get("stateStartedAt").and_then(Value::as_f64)? / 1000.0;
        let input: String = text("toolInput").chars().take(WORDS).collect();
        let words = match text("toolName") {
            "AskUserQuestion" | "" => input,
            tool => format!("Permission for {tool}: {input}"),
        };
        Some((text("address").to_owned(), Waiting { words, since }))
    }).collect())
}
