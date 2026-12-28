//! Two edges enforced on every write path:
//! 1. **No privilege escalation**: a caller without `*` or `identity.add` cannot grant a guest right
//!    it does not hold itself (both by Fleet capability mapping and by the caller's own standing guest
//!    rights if the caller is a guest seat).
//! 2. **Never money, logins/secrets, or public push/releases**: every write — even by `*` or
//!    `identity.add` — is held to the closed allowlist of known guest rights (`guest_member.rs`) and
//!    explicitly refuses money, logins/credentials/secrets, public push/releases, and privileged/admin
//!    grants by name.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::ErrorKind;
use std::path::Path;

use super::products::Product;
use super::val::{self, Value};

pub const KEY: &str = "seats.guest_rights";

/// Every guest right `fleetd-seats/src/guest_member.rs::right()` recognizes.
pub const KNOWN_RIGHTS: [&str; 9] = [
    "news", "tasks", "culture", "land", "lesson", "hints", "push", "tests", "wish",
];

/// Default guest rights for a guest seat not explicitly named in `seats.guest_rights`.
pub const DEFAULT_RIGHTS: [&str; 5] = ["news", "tasks", "culture", "land", "lesson"];

/// Fleet capability a non-owner caller (`!identity.add` && `!*`) must hold to grant `right`.
/// Read-only guest rights (`culture`, `hints`) require no extra Fleet capability beyond
/// `seats.manage` + `settings.set` (still subject to the caller's own guest-rights ceiling).
pub fn required_capability(right: &str) -> Option<&'static str> {
    match right {
        "news" | "tasks" | "land" | "lesson" | "wish" | "push" => Some("events.append"),
        "tests" => Some("session.open"),
        "culture" | "hints" => None,
        _ => None,
    }
}

fn plain_seat(word: &str) -> bool {
    (1..=64).contains(&word.len())
        && !word.starts_with('-')
        && word.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn forbidden_category(right: &str) -> Option<&'static str> {
    let low = right.to_ascii_lowercase();
    if ["money", "billing", "spend", "payment", "charge", "purchase", "budget", "invoice", "wallet"]
        .iter()
        .any(|needle| low.contains(needle))
    {
        return Some("money");
    }
    if [
        "login", "secret", "cred", "password", "passwd", "token", "oauth", "cookie", "apikey",
        "api_key", "auth",
    ]
    .iter()
    .any(|needle| low.contains(needle))
        || low.starts_with("identity.")
        || low.starts_with("tool_secrets.")
        || low.starts_with("autoswitch.")
        || low.starts_with("session.")
    {
        return Some("logins/secrets/identity");
    }
    if ["public", "release", "outward", "publish", "deploy"]
        .iter()
        .any(|needle| low.contains(needle))
        || matches!(low.as_str(), "git.push" | "remote.push")
    {
        return Some("public push/releases");
    }
    if low.starts_with("judge.")
        || low.starts_with("custody.")
        || low.starts_with("job.")
        || matches!(
            low.as_str(),
            "*" | "all"
                | "admin"
                | "owner"
                | "root"
                | "sudo"
                | "shell"
                | "exec"
                | "seats.manage"
                | "seats.drain_node"
                | "settings.set"
                | "settings.revert"
                | "settings.scoped_set"
                | "history.rewind"
                | "chat.read_any_lane"
                | "pause.write"
        )
    {
        return Some("privileged/admin");
    }
    None
}

type ParsedWord<'a> = (&'a str, Vec<(bool, &'a str)>);

/// Parse one `<seat>=<item>,<item>` word into `(seat, Vec<(negated, right)>)`.
fn parse_word(word: &str) -> Result<ParsedWord<'_>, String> {
    let Some((raw_seat, raw_rights)) = word.split_once('=') else {
        return Err(format!(
            "{KEY}: word {word:?} must have the form <seat>=<right>,<right>"
        ));
    };
    let seat = raw_seat.trim();
    if !plain_seat(seat) {
        return Err(format!(
            "{KEY}: seat name {seat:?} in {word:?} must be lowercase letters, digits, and '-'"
        ));
    }
    let mut items = Vec::new();
    for raw in raw_rights.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(rest) = raw.strip_prefix('-') {
            if rest.is_empty() {
                return Err(format!("{KEY}: empty negated right '-' for seat {seat:?}"));
            }
            items.push((true, rest));
        } else {
            items.push((false, raw));
        }
    }
    Ok((seat, items))
}

/// Edge 2 + syntax check: runs on EVERY write path (including `*` and `identity.add`).
/// Refuses malformed words, duplicate seat rows, money/login/secret/public-push/privileged rights,
/// and any right outside [`KNOWN_RIGHTS`].
pub fn write_error(value: &Value) -> Option<String> {
    let items = val::as_list(value)?;
    let mut seen_seats = BTreeSet::new();
    for item in items {
        let Some(word) = item.as_str() else { continue };
        let (seat, rights) = match parse_word(word) {
            Ok(parsed) => parsed,
            Err(why) => return Some(why),
        };
        if !seen_seats.insert(seat) {
            return Some(format!("{KEY}: seat {seat:?} is named more than once"));
        }
        for (_, right) in rights {
            if let Some(category) = forbidden_category(right) {
                return Some(format!(
                    "{KEY}: right {right:?} for seat {seat:?} is forbidden ({category}; money, logins/secrets, public push/releases, and identity/privileged grants are never guest rights)"
                ));
            }
            if !KNOWN_RIGHTS.contains(&right) {
                return Some(format!(
                    "{KEY}: unknown guest right {right:?} for seat {seat:?} (allowed: {})",
                    KNOWN_RIGHTS.join(", ")
                ));
            }
        }
    }
    None
}

/// Extract per-seat explicitly granted (positive) rights from a `seats.guest_rights` list,
/// honoring first-entry-wins semantics (matching `fleetd-seats/src/guest_member.rs::lists`).
fn explicit_grants(value: &Value) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Some(items) = val::as_list(value) else {
        return out;
    };
    for word in items.iter().filter_map(Value::as_str) {
        let Some((seat, raw_rights)) = word.split_once('=') else { continue };
        let seat = seat.trim().to_ascii_lowercase();
        if seat.is_empty() || out.contains_key(&seat) {
            continue;
        }
        let granted: BTreeSet<String> = raw_rights
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty() && !r.starts_with('-'))
            .map(str::to_owned)
            .collect();
        out.insert(seat, granted);
    }
    out
}

fn gates_dir(global: &Path) -> std::path::PathBuf {
    let home = if global.file_name().is_some_and(|n| n == "_global") {
        global.parent()
    } else {
        None
    };
    home.unwrap_or(global).join("remote-seat/gates")
}

/// If `caller_seat` is a guest (named in standing `old` or has a gate file under `remote-seat/gates`),
/// return the guest rights it currently holds itself. Local seats return `None`.
fn caller_guest_rights(
    product: &Product,
    caller_seat: &str,
    old_grants: &BTreeMap<String, BTreeSet<String>>,
) -> Option<BTreeSet<String>> {
    let seat = caller_seat.trim().to_ascii_lowercase();
    if seat.is_empty() {
        return None;
    }
    if let Some(explicit) = old_grants.get(&seat) {
        return Some(explicit.clone());
    }
    let global = product.own_path.parent()?;
    let gate = gates_dir(global).join(format!("{seat}.json"));
    let is_guest = !matches!(std::fs::symlink_metadata(&gate), Err(e) if e.kind() == ErrorKind::NotFound);
    is_guest.then(|| DEFAULT_RIGHTS.iter().map(|r| (*r).to_owned()).collect())
}

/// Edge 1 (no privilege escalation): a caller without `*` or `identity.add` may not grant a guest
/// any right that the caller does not hold itself (by Fleet capability or own guest rights).
/// Evaluates effective rights across the union of seats named in `old` and `new`, where any seat
/// omitted from a list holds [`DEFAULT_RIGHTS`], so removing a restricted seat entry (via set,
/// `--drop`, or `revert`) is checked for the default rights it restores.
/// Narrowing/revoking rights or leaving another seat's effective rights unchanged is always allowed.
pub fn admit_caller_write(
    product: &Product,
    caller_seat: &str,
    caller_caps: &HashSet<String>,
    old: &Value,
    new: &Value,
) -> Result<(), String> {
    if caller_caps.contains("*") || caller_caps.contains("identity.add") {
        return Ok(());
    }
    let old_grants = explicit_grants(old);
    let new_grants = explicit_grants(new);
    let self_guest = caller_guest_rights(product, caller_seat, &old_grants);
    let defaults: BTreeSet<String> = DEFAULT_RIGHTS.iter().map(|r| (*r).to_owned()).collect();
    let all_seats: BTreeSet<&str> = old_grants
        .keys()
        .chain(new_grants.keys())
        .map(String::as_str)
        .collect();

    for target_seat in all_seats {
        let old_eff = old_grants.get(target_seat).unwrap_or(&defaults);
        let new_eff = new_grants.get(target_seat).unwrap_or(&defaults);
        for right in new_eff {
            if old_eff.contains(right) {
                continue;
            }
            if let Some(held) = &self_guest {
                if !held.contains(right) {
                    return Err(format!(
                        "{KEY}: caller {caller_seat:?} cannot grant guest right {right:?} to {target_seat:?} because {caller_seat:?} does not hold {right:?} itself"
                    ));
                }
            }
            if let Some(req_cap) = required_capability(right) {
                if !caller_caps.contains(req_cap) {
                    return Err(format!(
                        "{KEY}: caller {caller_seat:?} cannot grant guest right {right:?} to {target_seat:?} without holding capability {req_cap:?}"
                    ));
                }
            }
        }
    }
    Ok(())
}
