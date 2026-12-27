//! A forced move is not a bypass: the old holder and the project's lead are told why, the old holder is fenced off
//! the row until it moves again, and the record of who moved it, from where, under which door and why is durable
//! (the custody store's `overrides` table, written by the actuator's `force`). Who may force is the
//! `override.force_by` policy: the roles `owner`, `lead` and `manage`, plus literal seat names, matched against the
//! caller's proved name, the console door, the row's project lead and the `seats.manage` capability.

use serde_json::Value;

pub const POLICY: &str = "override.force_by";

pub const ROLES: [&str; 3] = ["owner", "lead", "manage"];

pub const DEFAULT: [&str; 2] = ["owner", "lead"];

pub const USAGE: &str = "--force --reason TEXT";

#[derive(Clone, Debug)]
pub struct Force {
    /// The proved caller's seat name.
    pub by: String,
    /// Why the move happens, whitespace-collapsed and cut at 500 characters.
    pub reason: String,
    /// Which door the ask came through (`cli` or `console`).
    pub door: String,
}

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

pub fn policy(allowed: &[String]) -> Vec<String> {
    allowed.to_vec()
}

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
    fn a_force_takes_the_same_names_for_the_owner() {
        let settings = crate::settings::Settings::from_values(json!({"chat.owner_names": ["Robin"]}).as_object().unwrap()).unwrap();
        let (allowed, owners) = (vec!["owner".to_string()], crate::owner::owner_names(&settings));
        let may = |by: &str| authorize(&force(by), None, &allowed, None, &owners, false).is_ok();
        for name in ["Robin", "robin", "ROBIN"] { assert!(may(name), "{name}"); }
        for name in ["owner", "admin", "", "seat-a", "robin-2", "not-robin", "@robin", " robin "] { assert!(!may(name), "{name:?}"); }
    }

    #[test]
    fn notice_names_both_sides() {
        let rec = json!({"row_id":"task/7","old_holder":"seat-b","new_holder":"seat-c","by":"seat-c",
                         "door":"cli","reason":"b is asleep","undo":"fab task handoff task/7 seat-b"});
        let n = notice(&rec);
        assert!(n.contains("task/7 was force-moved from seat-b to seat-c"));
        assert!(n.contains("seat-b writes on task/7 are fenced"));
        assert!(n.ends_with("Undo: fab task handoff task/7 seat-b"), "{n}");
        let rec = json!({"row_id":"task/7","old_holder":null,"new_holder":"seat-c","by":"seat-c",
                         "door":"cli","reason":"why","undo":"fab task handoff task/7 seat-b"});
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
