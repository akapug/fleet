//! gen3 fleetd/override.py: the one override for a move a proof check refuses.
//!
//! A forced move is not a bypass: the old holder and the project's lead are told why, the old holder is fenced off
//! the row until it moves again, and the record of who moved it, from where, under which door and why is durable
//! (the custody store's `overrides` table, written by the actuator's `force`). Who may force is the
//! `override.force_by` policy: the roles `owner`, `lead` and `manage`, plus literal seat names, matched against the
//! caller's proved name, the console door, the row's project lead and the `seats.manage` capability.
//!
//! Port notes (gen3 → gen5):
//! - `ask`/`authorize`/`check`/`notice`/`policy` port verbatim; `policy` reads `Settings.override_force_by`, which
//!   resolves `override.force_by` to gen3's named default `["owner", "lead"]` exactly as `policy()` does (an
//!   unreadable or absent setting is the default; an empty list is nobody).
//! - `split` is not ported: gen5's `argv` already lifts `--force`, `--reason` and `--apply` into the verb's options,
//!   and `verbs::claim` refuses `--reason` without `--force` before the door runs, as gen3's callers do.
//! - `check`'s bound ports (compose.py's `override.bind`) are explicit parameters here: the settings list, the row's
//!   project lead (`Tasks::project_lead`), the owner names (`owner::owner_names`) and the manage capability. Gen3's
//!   task-verb door binds `capabilities=()` — `override.check`'s default — so `manage` matches only where a caller
//!   passes capabilities (the console door, not yet ported); `verbs::claim_forced` passes `manage: false` for the
//!   same reason.
//! - The actuator recovers a prepared force using the native reader supplied by `verbs`. Both recovery and
//!   publication take custody before the record, matching `Store::task_write`.
//! - gen3 `automeld.prepare` (a forced move may mark the row `meld_pending` for an auto-opened meld) is NOT ported:
//!   gen5 has no meld door and no `meld_pending` reader, so the mark would be dead data. When the meld door lands it
//!   carries its own prepare.
//! - gen3's undo (`fleet undo custody:<receipt>`, `undo_claim`'s force branch) rides the engine undo verb, which
//!   gen5 has not built; the `undo` hint string is still recorded on every override so the day it lands the record
//!   is already right, and `_settle_force`'s `undo` answer branch is not ported (no caller).

use serde_json::Value;

/// The setting key naming who may force a move (gen3 `POLICY`).
pub const POLICY: &str = "override.force_by";

/// The role words `override.force_by` accepts; any other entry is a literal seat name (gen3 `ROLES`).
pub const ROLES: [&str; 3] = ["owner", "lead", "manage"];

/// gen3 `DEFAULT`: the policy `override.force_by` reads when the setting does not.
pub const DEFAULT: [&str; 2] = ["owner", "lead"];

/// gen3 `override.USAGE`: the refusal tail every force refusal carries.
pub const USAGE: &str = "--force --reason TEXT";

/// The proved ask a forced move carries into custody (gen3 `Force`). `door` is `cli` for every verb door gen5
/// serves; `console` is the web console's Force move, not yet ported.
#[derive(Clone, Debug)]
pub struct Force {
    /// The proved caller's seat name.
    pub by: String,
    /// Why the move happens, whitespace-collapsed and cut at 500 characters.
    pub reason: String,
    /// Which door the ask came through (`cli` or `console`).
    pub door: String,
}

/// gen3 `override.ask`: the proved caller and a non-empty reason, or a refusal. The `--force`/`--reason` pairing is
/// the caller's check (gen3 `_force_of`); an empty or whitespace-only reason refuses here.
pub fn ask(by: &str, reason: Option<&str>, door: &str) -> Result<Force, String> {
    let reason = reason.unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if by.is_empty() {
        return Err("a forced move needs a proved caller".to_string());
    }
    if reason.is_empty() {
        return Err("--force needs --reason TEXT: the old holder and the lead are told why".to_string());
    }
    Ok(Force {
        by: by.to_string(),
        reason: reason.chars().take(500).collect(),
        door: door.to_string(),
    })
}

/// gen3 `override.policy`: the configured `force_by` list, or the named default when the setting does not read.
/// `Settings.override_force_by` already resolved that, so this is the identity over the resolved list — kept so
/// callers name the policy the way gen3 does.
pub fn policy(allowed: &[String]) -> Vec<String> {
    allowed.to_vec()
}

/// gen3 `override.authorize`: may `force.by` force a move on a row of `project`? `owner` matches the console door
/// or an owner name, `lead` the row's project lead, `manage` the `seats.manage` capability, and any other word is
/// a literal seat name. An unread lead matches nobody and is told nothing.
pub fn authorize(
    force: &Force,
    project: Option<&str>,
    allowed: &[String],
    lead: Option<&str>,
    owner_names: &[String],
    manage: bool,
) -> Result<(), String> {
    let who = force.by.to_lowercase();
    let owners: std::collections::BTreeSet<String> =
        owner_names.iter().map(|n| n.to_lowercase()).collect();
    for entry in allowed {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "owner" && (force.door == "console" || owners.contains(&who)) {
            return Ok(());
        }
        if entry == "manage" && manage {
            return Ok(());
        }
        if entry == "lead" {
            if let (Some(project), Some(lead)) = (project, lead) {
                if !project.is_empty() && lead.to_lowercase() == who {
                    return Ok(());
                }
            }
        }
        if !ROLES.contains(&entry) && entry.to_lowercase() == who {
            return Ok(());
        }
    }
    Err(format!(
        "{} may not force a move here: {} is {} (fab settings set {} '[...]' widens it)",
        force.by,
        POLICY,
        py_list(allowed),
        POLICY
    ))
}

/// gen3 `override.check` over explicit ports (gen3 binds them once in compose.py): `ask` then `authorize`. Returns
/// the lead the row's project names, told of the move (None when unread).
#[allow(clippy::too_many_arguments)]
pub fn check(
    by: &str,
    reason: Option<&str>,
    door: &str,
    project: Option<&str>,
    allowed: &[String],
    lead: Option<&str>,
    owner_names: &[String],
    manage: bool,
) -> Result<(Force, Option<String>), String> {
    let force = ask(by, reason, door)?;
    authorize(&force, project, allowed, lead, owner_names, manage)?;
    Ok((force, lead.map(str::to_owned)))
}

/// gen3 `override.notice`: the one line the old holder and the lead are sent, read off the override record the
/// custody store wrote. `undo` is the engine undo hint (`custody:<receipt>` or the handoff words); with no undo
/// verb yet it still names the record the day undo lands.
pub fn notice(rec: &Value) -> String {
    let old = rec["old_holder"].as_str();
    format!(
        "[ACT] {} was force-moved from {} to {} by {} ({} door): {}. {} writes on {} are fenced until it moves again. Undo: {}",
        rec["row_id"].as_str().unwrap_or(""),
        old.unwrap_or("nobody"),
        rec["new_holder"].as_str().unwrap_or(""),
        rec["by"].as_str().unwrap_or(""),
        rec["door"].as_str().unwrap_or(""),
        rec["reason"].as_str().unwrap_or(""),
        old.unwrap_or("The old holder's"),
        rec["row_id"].as_str().unwrap_or(""),
        rec["undo"].as_str().unwrap_or(""),
    )
}

/// The `--apply` command a propose-mode force names (gen3 `Custody._force_apply`): the verb that asked, with the
/// reason single-quote escaped the way a shell word needs. `to` is the new holder (only `fleet step` names it).
pub fn apply_command(kind: &str, row_id: &str, to: Option<&str>, reason: &str) -> String {
    let reason = format!("'{}'", reason.replace('\'', "'\\''"));
    match kind {
        "claim" => format!("fab task claim {row_id} --force --reason {reason} --apply"),
        _ => format!(
            "fleet step {row_id} --owner {} --force --reason {reason} --apply",
            to.unwrap_or("")
        ),
    }
}

/// Python's `list(allowed)` rendering for refusal text: `['owner', 'lead']`.
fn py_list(allowed: &[String]) -> String {
    let inner = allowed
        .iter()
        .map(|e| format!("'{}'", e.replace('\'', "\\'")))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn force(by: &str) -> Force {
        Force { by: by.into(), reason: "b is asleep".into(), door: "cli".into() }
    }

    #[test]
    fn ask_needs_a_reason() {
        assert!(ask("seat-a", None, "cli").is_err());
        assert!(ask("seat-a", Some("   "), "cli").is_err());
        let f = ask("seat-a", Some("  b   is\n asleep "), "cli").unwrap();
        assert_eq!(f.reason, "b is asleep");
        assert_eq!(f.door, "cli");
    }

    #[test]
    fn authorize_matches_roles_and_names() {
        let allowed = vec!["owner".to_string(), "lead".to_string()];
        // The cli door is not the console door: "owner" matches only through owner_names.
        assert!(authorize(&force("seat-x"), Some("p"), &allowed, Some("seat-x"), &[], false).is_ok());
        assert!(authorize(&force("seat-x"), None, &allowed, None, &[], false).is_err());
        assert!(authorize(&force("seat-x"), None, &allowed, None, &["seat-x".into()], false).is_ok());
        let console = Force { door: "console".into(), ..force("seat-x") };
        assert!(authorize(&console, None, &allowed, None, &[], false).is_ok());
        let named = vec!["seat-x".to_string()];
        assert!(authorize(&force("seat-x"), None, &named, None, &[], false).is_ok());
        let manage = vec!["manage".to_string()];
        assert!(authorize(&force("seat-x"), None, &manage, None, &[], true).is_ok());
        assert!(authorize(&force("seat-x"), None, &manage, None, &[], false).is_err());
    }

    #[test]
    fn notice_names_both_sides() {
        let rec = json!({"row_id":"task/7","old_holder":"seat-b","new_holder":"seat-c","by":"seat-c",
                         "door":"cli","reason":"b is asleep","undo":"custody:9"});
        let n = notice(&rec);
        assert!(n.contains("task/7 was force-moved from seat-b to seat-c"));
        assert!(n.contains("seat-b writes on task/7 are fenced"));
        assert!(n.contains("Undo: custody:9"));
        let rec = json!({"row_id":"task/7","old_holder":null,"new_holder":"seat-c","by":"seat-c",
                         "door":"cli","reason":"why","undo":"custody:9"});
        let n = notice(&rec);
        assert!(n.contains("from nobody"));
        assert!(n.contains("The old holder's writes"));
    }

    #[test]
    fn apply_command_names_the_asking_verb() {
        assert_eq!(
            apply_command("claim", "task/7", None, "it's down"),
            "fab task claim task/7 --force --reason 'it'\\''s down' --apply"
        );
        assert_eq!(
            apply_command("owner", "task/7", Some("seat-c"), "why"),
            "fleet step task/7 --owner seat-c --force --reason 'why' --apply"
        );
    }
}
