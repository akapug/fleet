//!   * [`owed_episode`]: a published RED whose new reds no OPEN episode covers opens one owed episode at once (the
//!   keeper journals it on its next attribution, but the cap must not read "no open episode" in between), carrying
//!   its red run's cure claim — [`run_key`], the key an unattributed cure of the run takes, so an episode that
//!   later blames a land joins that claim instead of minting a second.
//!   * [`claim_owners`]: an episode the keeper routed names its seat; one it routed to nobody is owned by the seat
//!   holding a LIVE `fab work` lease on its cure claim ([`active_claim`], the custody ledger plus the lane's git
//!   record). An expired, missing or disagreeing lease leaves it unowned; a routed seat stays that seat.

use super::{common_gitdir, config_values, realpath, train_root, Lander};
use crate::keeper::escalation::seat_ok;
use serde_json::{json, Map, Value};
use std::path::Path;

pub(crate) const ATTRIBUTION_OWED: &str = "attribution-owed";

pub(crate) fn run_key(tip: &str, since: f64) -> String {
    let digest = fleetd_infra::crypto::sha256_hex(format!("run {tip}").as_bytes());
    format!("cure-{}-{}", &digest[..12], since as i64)
}

pub(crate) fn holds_red(state: Option<&str>) -> bool {
    matches!(state, Some("OPEN" | "CONFLICT" | "NO_CURE"))
}

pub(crate) fn owed_episode(judged: Option<&Map<String, Value>>, episodes: &[Value]) -> Vec<Value> {
    let Some(judged) = judged else { return Vec::new() };
    let Some(sha) = judged.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Vec::new() };
    if judged.get("green").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    let red: Vec<&str> = ["new", "red"]
        .iter()
        .find_map(|k| judged.get(*k).and_then(Value::as_array).filter(|a| !a.is_empty()))
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|t| !t.is_empty())
        .collect();
    let covered: Vec<&str> = episodes
        .iter()
        .filter(|e| holds_red(e.get("state").and_then(Value::as_str)))
        .flat_map(|e| e.get("tests").and_then(Value::as_array).into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    let mut tests: Vec<&str> = red.into_iter().filter(|t| !covered.contains(t)).collect();
    tests.sort_unstable();
    tests.dedup();
    if tests.is_empty() {
        return Vec::new();
    }
    let owed_state = judged.get("attribution").and_then(Value::as_object).and_then(|a| a.get("state")).and_then(Value::as_str);
    let key = judged
        .get("red_run")
        .and_then(Value::as_object)
        .and_then(|run| Some((run.get("tip").and_then(Value::as_str).filter(|s| !s.is_empty())?, run.get("at").and_then(Value::as_f64)?)))
        .map(|(tip, at)| run_key(tip, at));
    vec![json!({
        "state": "OPEN",
        "culprit": Value::Null,
        "cause": ATTRIBUTION_OWED,
        "tests": tests,
        "judged": sha,
        "attribution": owed_state,
        "seat": Value::Null,
        "claim_key": key,
    })]
}

pub(crate) fn claim_owners(episodes: &[Value], lander: &Lander, root: Option<&Path>) -> Vec<Value> {
    let mut owned = Vec::new();
    for e in episodes {
        let seat = e.get("seat").and_then(Value::as_str).filter(|s| !s.trim().is_empty());
        if seat.is_some() {
            owned.push(e.clone());
            continue;
        }
        let Some(key) = e.get("claim_key").and_then(Value::as_str).filter(|k| !k.is_empty()) else { continue };
        let Some(root) = root else { continue };
        if let Some((holder, claim)) = active_claim(lander, root, key) {
            let mut owned_e = e.clone();
            if let Some(o) = owned_e.as_object_mut() {
                o.insert("seat".into(), json!(holder));
                o.insert("claim".into(), json!(claim));
            }
            owned.push(owned_e);
        }
    }
    owned
}

pub(crate) fn active_claim(lander: &Lander, root: &Path, key: &str) -> Option<(String, String)> {
    if key.is_empty() || key.len() > 64 || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return None;
    }
    let top = train_root(root, lander.fleet_home());
    let common = common_gitdir(&top)?;
    let token = realpath(&top).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let resource = format!("worktree:{token}:{key}");
    let doc: Value = lander.claims_file().ok().and_then(|book| fleetd_infra::fs::read_regular(&book).ok()).and_then(|raw| fleetd_infra::json::decode(&raw).ok())?;
    let grant = doc.get(&resource).and_then(Value::as_object)?;
    if !fleetd_infra::claimsbook::live(doc.get(&resource)?, super::now()) {
        return None;
    }
    let resource_repo = grant.get("repo").and_then(Value::as_str)?;
    if realpath(Path::new(resource_repo)) != realpath(&common) {
        return None;
    }
    let config = common.join("config");
    let record = |k: &str| config_values(&config, &format!("branch.lane/{key}.{k}")).pop();
    let holder = grant.get("holder").and_then(Value::as_str).filter(|h| seat_ok(h))?;
    if record("fabLeaseHolder").as_deref() != Some(holder) {
        return None;
    }
    let lease = grant.get("lease").and_then(Value::as_str).filter(|l| !l.is_empty())?;
    let lease_prefix: String = lease.chars().take(8).collect();
    if record("fabLeaseId").as_deref() != Some(lease_prefix.as_str()) {
        return None;
    }
    let generation = grant.get("generation").and_then(Value::as_i64).filter(|g| *g >= 0)?;
    if record("fabLeaseGeneration").and_then(|g| g.parse::<i64>().ok()) != Some(generation) {
        return None;
    }
    if !grant.get("fence").and_then(Value::as_i64).is_some_and(|f| f > 0) {
        return None;
    }
    Some((holder.to_owned(), key.to_owned()))
}
