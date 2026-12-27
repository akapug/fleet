//! `fab release follow`: status and the hand rollback of the door's own estate, and the shape of a break-glass row. The pass
//! that puts releases live, and a commit asked for by name first, is `release_follower`.

use crate::{door, CommandOutput, ReleaseError, ReleaseSettings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FollowSettings {
    pub break_glass_default_ttl_secs: u64, pub break_glass_min_ttl_secs: u64,
    pub break_glass_max_ttl_secs: u64, pub break_glass_lock_wait_secs: u64,
    pub break_glass_ledger_filename: String,
}

impl FollowSettings {
    pub const DEFAULT_BREAK_GLASS_DEFAULT_TTL_SECS: u64 = 7200;
    /// Two ticks of the follower: a request that ran out before a tick could see it was lost.
    pub const DEFAULT_BREAK_GLASS_MIN_TTL_SECS: u64 = 2 * crate::release_follower::TICK_S;
    pub const DEFAULT_BREAK_GLASS_MAX_TTL_SECS: u64 = 604_800;
    pub const DEFAULT_BREAK_GLASS_LOCK_WAIT_SECS: u64 = 300;
    pub const DEFAULT_BREAK_GLASS_LEDGER_FILENAME: &'static str = "break-glass.jsonl";
    /// The front's unit: `release.follow.front_unit`'s default.
    pub const DEFAULT_FRONT_UNIT: &'static str = "fleet-fleetd-current.service";
}

impl Default for FollowSettings {
    fn default() -> Self {
        Self {
            break_glass_default_ttl_secs: Self::DEFAULT_BREAK_GLASS_DEFAULT_TTL_SECS, break_glass_min_ttl_secs: Self::DEFAULT_BREAK_GLASS_MIN_TTL_SECS,
            break_glass_max_ttl_secs: Self::DEFAULT_BREAK_GLASS_MAX_TTL_SECS, break_glass_lock_wait_secs: Self::DEFAULT_BREAK_GLASS_LOCK_WAIT_SECS,
            break_glass_ledger_filename: Self::DEFAULT_BREAK_GLASS_LEDGER_FILENAME.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakGlassRequest {
    pub sha: String, pub actor: String, pub reason: String, pub ttl_secs: Option<u64>,
    /** It goes now, a voice call or none. */ #[serde(default)] pub now: bool,
    /// What proved `actor` ([`admit_break_glass`]); each of its rows carries it.
    #[serde(default)] pub proof: Option<String>,
}

impl BreakGlassRequest {
    pub(crate) fn proof_extra(&self) -> BTreeMap<String, serde_json::Value> {
        let mut extra = if self.now { [("now".to_owned(), serde_json::Value::Bool(true))].into() } else { BTreeMap::new() };
        extra.extend(self.proof.iter().map(|p| ("proof".to_owned(), serde_json::json!(p))));
        extra
    }
}

/// Take the caller `proof` names as `req`'s actor: break glass is made for the hour the front does not answer, so the proof is the front's attested caller or the caller's own key against the identity store, never a flag's word.
pub fn admit_break_glass(global: &Path, req: &mut BreakGlassRequest, proof: Option<&fleetd_infra::breakglass::Proof>) -> Result<(), String> {
    let proof = proof.ok_or("the caller carries no proved identity, and break glass takes no name on trust")?;
    if proof.caller.name.trim().is_empty() || proof.caller.principal_id.as_deref().is_none_or(|p| p.trim().is_empty()) {
        return Err("the caller carries no proved identity, and break glass takes no name on trust".to_owned());
    }
    use fleetd_infra::owner_wait::{is_owner_name, owner_names};
    let names = owner_names(crate::release_follower::fleet_setting(global, "chat.owner_names").as_ref());
    if proof.caller.seated && is_owner_name(&names, &proof.caller.name) {
        return Err(format!("{} is a name of the owner, and a seat's key is not his: he presses Break glass on the console's Landed page, signed in", proof.caller.name.trim()));
    }
    if is_owner_name(&names, &proof.caller.name) && !owner_proved(global, proof) {
        return Err(format!("{} is a name of the owner, and only his own login proves it: he presses Break glass on the console's Landed page, signed in, or runs it with the administrator's key", proof.caller.name.trim()));
    }
    req.actor = proof.name_for(&req.actor)?;
    req.proof = Some(proof.by.clone());
    Ok(())
}

/// The positive evidence that a caller claiming an owner name IS the owner's login: the console's signed-in page attested the press, or the proved key's public half is the administrator's own (`admin-key.json`, the enrolled owner key — `fleetd_infra::breakglass::estate_admin_public_key`).
fn owner_proved(global: &Path, proof: &fleetd_infra::breakglass::Proof) -> bool {
    proof.by == fleetd_infra::breakglass::SIGNED_IN_PAGE
        || proof.caller.public_key_hex.as_deref().is_some_and(|k| {
            fleetd_infra::breakglass::estate_admin_public_key(global).is_some_and(|admin| k == admin)
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BreakGlassPhase { Intent, Outcome }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakGlassLedgerEntry {
    pub ts: u64, pub phase: BreakGlassPhase, pub sha: String, pub actor: String, pub reason: String,
    pub ttl_secs: u64, pub expires_at: u64, pub succeeded: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub detail: Option<String>,
    #[serde(default, flatten)] pub extra: BTreeMap<String, serde_json::Value>,
}

/// Why break glass refuses a name typed on a command line: the owner's counts only with his signed-in press behind it, which
/// records through [`crate::release_follower::record_break_glass`] itself. None for every other name. His names are
/// [`fleetd_infra::owner_wait::owner_names`].
pub fn typed_owner(global: &Path, actor: &str) -> Option<String> {
    use fleetd_infra::owner_wait::{is_owner_name, owner_names};
    let names = owner_names(crate::release_follower::fleet_setting(global, "chat.owner_names").as_ref());
    is_owner_name(&names, actor).then(|| format!(
        "break glass refused, nothing recorded: {} is the owner's name, and a typed one proves nobody. He presses Break glass on the console's Landed page, signed in", actor.trim()))
}

pub fn live_release_sha(estate_root: &Path, channel: door::Channel, settings: &door::DoorSettings) -> Option<String> {
    door::read_link_sha(&channel.front_link(estate_root, settings)).or_else(|| door::read_link_sha(&channel.current_link(estate_root, settings)))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FollowAction {
    HandRollback { target_sha: String, actor: String, reason: String, proof: String },
    CanaryCheck {
        channel: door::Channel, current_sha: String, rollback_target_sha: String,
        incarnation: String, flip_ts: u64, readings: Vec<crate::canary::ReleaseHealth>,
    },
}

pub fn run_follow_action(estate_root: &Path, action: FollowAction, settings: &ReleaseSettings, now_secs: u64) -> Result<CommandOutput, ReleaseError> {
    match action {
        FollowAction::HandRollback { target_sha, actor, reason, proof } => {
            let outcome = door::hand_rollback(estate_root, door::Channel::Prod, &target_sha, &actor, &reason, &proof, settings, now_secs)?;
            Ok(CommandOutput::ok(format!("hand-rolled back production -> {} (actor={actor}){}", outcome.to_sha, door::RESTART_OWED), Some(serde_json::to_value(&outcome)?)))
        }
        FollowAction::CanaryCheck { channel, current_sha, rollback_target_sha, incarnation, flip_ts, readings } => {
            let outcome = crate::canary::evaluate_and_act(
                estate_root, channel, &current_sha, &rollback_target_sha, &incarnation, flip_ts, &readings, settings, now_secs,
            )?;
            Ok(CommandOutput::ok(format!("canary check: decision={:?} rollback={}", outcome.decision, outcome.rollback_performed), Some(serde_json::to_value(&outcome)?)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::breakglass::{CallerContext, Proof, SIGNED_IN_PAGE};
    use std::path::PathBuf;

    /// A fleet global whose owner is "Pat" (`chat.owner_names`) and whose administrator's enrolled key —
    /// `fleetd-front/admin-key.json`, the owner's own login — has public half `ADMIN`.
    fn global(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("follow-admit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("fleetd-front")).unwrap();
        std::fs::write(dir.join("settings.json"), serde_json::json!({"chat.owner_names": ["Pat"]}).to_string()).unwrap();
        std::fs::write(dir.join("fleetd-front/admin-key.json"),
            serde_json::json!({"public_key_hex": ADMIN, "seed_hex": "00".repeat(64)}).to_string()).unwrap();
        dir
    }

    const ADMIN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const UNIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn proof(name: &str, seated: bool, key: Option<&str>, by: &str) -> Proof {
        Proof { caller: CallerContext { name: name.into(), principal_id: Some("p".into()), seated,
            public_key_hex: key.map(str::to_owned) }, by: by.into() }
    }

    fn req() -> BreakGlassRequest {
        BreakGlassRequest { sha: "s".into(), actor: String::new(), reason: "r".into(), ttl_secs: None, now: false, proof: None }
    }

    #[test]
    fn admit_break_glass_takes_the_owner_only_on_his_own_login() {
        let global = global("shapes");
        // The owner: his name, no seat, and his own key proved offline.
        let mut r = req();
        admit_break_glass(&global, &mut r, Some(&proof("Pat", false, Some(ADMIN), "offline: front down"))).unwrap();
        assert_eq!(r.actor, "Pat");
        // The console's signed-in page is the same proof with no key file.
        let mut r = req();
        admit_break_glass(&global, &mut r, Some(&proof("Pat", false, None, SIGNED_IN_PAGE))).unwrap();
        assert_eq!(r.actor, "Pat");
        // A seat enrolled under the owner's name: a seat's key is not his.
        let mut r = req();
        let why = admit_break_glass(&global, &mut r, Some(&proof("Pat", true, Some(ADMIN), "front"))).unwrap_err();
        assert!(why.contains("a seat's key is not his"), "{why}");
        // An existing unit login under its own name is admitted as itself — it claims nothing of his.
        let mut r = req();
        admit_break_glass(&global, &mut r, Some(&proof("fleet-gc.service", false, Some(UNIT), "offline: front down"))).unwrap();
        assert_eq!(r.actor, "fleet-gc.service");
        // A renamed unit carrying the owner's name on its own key is not him.
        let mut r = req();
        let why = admit_break_glass(&global, &mut r, Some(&proof("Pat", false, Some(UNIT), "offline: front down"))).unwrap_err();
        assert!(why.contains("only his own login proves it"), "{why}");
        // The owner's name attested by a front that carries no key proves nothing either.
        let mut r = req();
        let why = admit_break_glass(&global, &mut r, Some(&proof("Pat", false, None, "front"))).unwrap_err();
        assert!(why.contains("only his own login proves it"), "{why}");
        // An ordinary seat keeps pressing under its own proved name.
        let mut r = req();
        admit_break_glass(&global, &mut r, Some(&proof("seat-b", true, Some(UNIT), "front"))).unwrap();
        assert_eq!(r.actor, "seat-b");
        let _ = std::fs::remove_dir_all(&global);
    }

    /// With no `admin-key.json` the owner branch admits nobody: the file missing is a refusal, never a guess.
    #[test]
    fn admit_break_glass_refuses_the_owner_name_when_no_admin_key_reads() {
        let dir = std::env::temp_dir().join(format!("follow-admit-nokey-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), serde_json::json!({"chat.owner_names": ["Pat"]}).to_string()).unwrap();
        let mut r = req();
        let why = admit_break_glass(&dir, &mut r, Some(&proof("Pat", false, Some(ADMIN), "offline: front down"))).unwrap_err();
        assert!(why.contains("only his own login proves it"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
