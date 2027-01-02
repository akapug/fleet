//! The project lock orders the last post and the freeze. No room is unconfigured;
//! even an earlier keeper sees a rules number it cannot write under.
use super::*;

mod take_in;
pub use take_in::{valid_move_route, MoveAction, MoveAuthorization, MoveInventory, MoveLook, MoveOutcome, MoveSite, SignedTakeIn};

pub(super) const FIELD: &str = "keeper_move";
pub(super) const GUARD: &str = "move.guard";
// Reserved for a closed keeper snapshot, never a row or a rules-engine version.
const CLOSED_CORE: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destination {
    pub old_address: String,
    pub new_address: String,
    pub new_project: String,
    pub ids: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase { Frozen, Moved }

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    phase: Phase,
    move_id: String,
    previous_core: u64,
    destination: Destination,
    /// Site approver for an existing owner caller grant, never a historical author ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_is: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer: Option<take_in::Transfer>,
}

fn refuse() -> ChatError { ChatError::InvalidInput("shared room move is missing, invalid or no longer current".into()) }

/// Accept one opaque person token, not a callers list, wildcard, or non-person identity.
fn site_owner_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        && !id.eq_ignore_ascii_case("everyone")
        && !id.split_once(':').is_some_and(|(sort, _)| {
            ["agent", "guest", "fleet", "service"].iter().any(|kind| sort.eq_ignore_ascii_case(kind))
        })
}

impl Move {
    fn validate(&self) -> Result<()> {
        let d = &self.destination;
        let valid = |s: &str| !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control());
        if self.previous_core > fleetd_room::CORE || !crypto::is_lower_hex(&self.move_id, 32)
            || !valid(&d.old_address) || !valid(&d.new_address) || !valid(&d.new_project)
            || d.old_address == d.new_address || d.ids.iter().any(|(a,b)| !valid(a) || !valid(b))
            || self.owner_is.as_ref().is_some_and(|id| !matches!(self.phase, Phase::Moved) || !site_owner_id(id)) {
            return Err(refuse());
        }
        Ok(())
    }

    fn read(doc: &StateDoc) -> Result<Self> {
        if doc.project.as_ref().map(|p| p.core) != Some(CLOSED_CORE) { return Err(refuse()); }
        let state: Self = serde_json::from_value(doc.rest.get(FIELD).ok_or_else(refuse)?.clone())?;
        state.validate()?;
        Ok(state)
    }

    fn sign(&self, project: &str, follower: &str, seed: &[u8; 32]) -> Result<Value> {
        let d = &self.destination;
        let mut word = json!({"phase":self.phase, "move_id":self.move_id, "old_project":project,
            "old_address":d.old_address, "new_address":d.new_address, "new_project":d.new_project,
            "follower":follower, "at":now_ms(), "ids":d.ids});
        if let Some(owner) = &self.owner_is { word["owner_is"] = json!(owner); }
        if let Some(met) = self.transfer.as_ref().map(|t| &t.computers).filter(|met| !met.is_empty()) { word["computers"] = json!(met); }
        sign_word(word, seed)
    }
}

fn sign_word(word: Value, seed: &[u8; 32]) -> Result<Value> {
    let canonical = fleetd_infra::json::encode_compact_sorted(&word)?;
    let bytes = [b"fleet-room-move/1\n".as_slice(), canonical.as_bytes()].concat();
    Ok(json!({"v":1, "word":word, "sig":crypto::hex_encode(&crypto::ed25519_sign(seed, &bytes))}))
}

pub(super) fn closed(doc: &StateDoc) -> Result<Option<String>> {
    if !doc.rest.contains_key(FIELD) { return Ok(None); }
    let state = Move::read(doc)?;
    Ok(Some(match state.phase {
        Phase::Frozen => "being moved, not stored, send again".into(),
        Phase::Moved => format!("moved to {} (project {}), not stored here", state.destination.new_address, state.destination.new_project),
    }))
}

impl ChatStore {
    /// A local binding only yields to a line for a room in the confirmed keeper snapshot.
    /// Missing, unreadable and frozen snapshots all leave the binding in force.
    pub fn moved_room_destination(&self, room: &str, project: &str) -> Option<Destination> {
        if project_for(&self.settings(), room).as_deref() != Some(project) { return None; }
        let path = shared_project_dir(self, project).join(STATE_FILE);
        let (doc, _, _) = read_snapshot(&path).ok()?;
        let setup = &doc.project.as_ref()?.setup;
        if setup.id != project || !setup.rooms.list.iter().any(|r| r.id == room) { return None; }
        let state = Move::read(&doc).ok()?;
        matches!(state.phase, Phase::Moved).then_some(state.destination)
    }
}

impl SharedRooms {
    pub(super) fn signed_move(&self, fleet: &fleets::Fleet, poll: &fleets::AdmittedFollower<'_>) -> Result<Option<Value>> {
        let _lock = self.project_lock(&fleet.project)?;
        let (doc, _, _) = read_snapshot(&self.state_file(&fleet.project))?;
        if let Some(id) = &poll.returning {
            // An offline line can be more than one move behind. Never offer a different move instead.
            if !poll.can_return || doc.project.as_ref().is_none_or(|p| p.setup.id != fleet.project) { return Ok(None); }
            let index = if fleet.id == LOCAL_FLEET_ID { fleet.id.clone() } else { fleet.move_mark() };
            return Ok(doc.rest.get(&format!("returned_{id}")).and_then(|proofs| proofs.get(&index)).cloned());
        }
        if !doc.rest.contains_key(FIELD) { return Ok(None); }
        let state = Move::read(&doc)?;
        if doc.project.as_ref().is_none_or(|p| p.setup.id != fleet.project) { return Err(refuse()); }
        if let Some(t) = state.transfer.as_ref().filter(|t| t.returnable.is_some()) {
            // A downgrade after the locked look must not take a line away without a way back.
            if !poll.can_return || poll.machine.as_ref() != t.computers.get(&fleet.id)
                || (fleet.id != LOCAL_FLEET_ID && t.returnable.as_ref().and_then(|m| m.get(&fleet.id)) != Some(&fleet.move_mark())) {
                return Ok(None);
            }
        }
        let seed = crate::agreement::load_machine_seed(&self.store)?.ok_or_else(|| ChatError::InvalidInput("no machine key for the move".into()))?;
        state.sign(&fleet.project, &fleet.id, &seed).map(Some)
    }
}

/// danger: refusal: a statement for one follower must not serve a different one.
#[test]
fn signature_binds_the_decision_and_follower() {
    let state = Move {
        phase: Phase::Moved, move_id: "a".repeat(32), previous_core: fleetd_room::CORE, owner_is: None, transfer: None,
        destination: Destination { old_address: "https://old.invalid".into(), new_address: "https://new.invalid".into(),
            new_project: "other".into(), ids: BTreeMap::from([("alpha".into(), "chan_one".into())]) },
    };
    let seed = [19; 32];
    let signed = state.sign("acme", "peer", &seed).unwrap();
    let sig = crypto::hex_decode_lower(signed["sig"].as_str().unwrap()).unwrap().try_into().unwrap();
    let verify = |word: &Value| {
        let bytes = format!("fleet-room-move/1\n{}", fleetd_infra::json::encode_compact_sorted(word).unwrap());
        crypto::ed25519_verify(&crypto::ed25519_public_key(&seed), bytes.as_bytes(), &sig)
    };
    assert!(verify(&signed["word"]));
    assert!(signed["word"].get("owner_is").is_none());
    for field in ["phase", "move_id", "old_project", "old_address", "new_address", "new_project", "follower", "at", "ids"] {
        let mut word = signed["word"].clone();
        assert!(!word[field].is_null());
        word[field] = Value::Null;
        assert!(!verify(&word));
    }
}
