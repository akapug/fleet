//! Offline keeper writer for the site take-in seam. No network or credential loading here.
use super::*;
use std::collections::BTreeSet;

#[cfg(test)]
mod tests;

const PART_ROWS: usize = 100;
const PART_BYTES: usize = 4 * 1024 * 1024;
const PARTS: &str = "move-parts.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveAction { Look, Apply, GiveUp, Back }

pub struct MoveInventory {
    pub agents: Vec<String>,
    pub rooms: Vec<String>,
    pub fleets: Vec<String>,
    pub missing_keys: Vec<String>,
}

/// The site's read-only look. The destination project and its admission come from the site.
pub struct MoveLook {
    pub project: String,
    pub taken_agents: Vec<String>,
    pub older_fleets: Vec<String>,
}

#[derive(Debug)]
pub enum MoveOutcome {
    Look { project: String, blockers: Vec<String> },
    PressRequired(String),
    Moved(String),
    Reopened(String),
}

/// Signed exactly as packages/shared-types/src/computer-signed.ts:takeInWords expects.
/// The seed is supplied by the caller; the stand-in uses a fabricated seed only.
pub struct SignedTakeIn {
    pub origin: String,
    pub path: String,
    pub key: String,
    pub time: String,
    pub signature: String,
    pub body: String,
}

pub enum MoveAuthorization {
    AwaitingPress { word: String },
    TicketConfirmed,
}

/// A trusted destination stand-in, not a URL-to-transport factory. In particular a
/// success in `request` must be a response from this origin, not a caller assertion.
pub trait MoveSite {
    fn look(&mut self, origin: &str, inventory: &MoveInventory) -> Result<MoveLook>;
    /// The word request is known; there is no live API for checking the ticket.
    fn authorization(&mut self, request: &SignedTakeIn) -> Result<MoveAuthorization>;
    fn request(&mut self, request: &SignedTakeIn) -> Result<Value>;
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Transfer {
    machine: String,
    payload_hash: String,
    hash: String,
    rows: usize,
    parts: usize,
    next: usize,
    abandoning: bool,
    rooms: Vec<String>,
    agents: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    parts: Vec<Value>,
    followers: Vec<Value>,
}

fn rejected(why: impl Into<String>) -> ChatError { ChatError::InvalidInput(why.into()) }

fn origin(url: &str) -> bool {
    // Intentionally only the fabricated destination namespace. Changing this is not
    // enough to enable a live command: the site still needs a real adapter/contract.
    url.strip_prefix("https://").and_then(|host| host.strip_suffix(".invalid")).is_some_and(|host| {
        !host.is_empty() && host.split('.').all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
    })
}

fn project_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The safe subset of JS JSON.stringify(JSON.parse(bytes)), used both on the wire
/// and for the site's receipt hash. Index keys precede the other keys. Fractional
/// values and unsafe integers cannot pass this seam without a lossless contract.
fn wire_json(value: &Value) -> Result<String> {
    struct Js<'a>(&'a Value);
    impl Serialize for Js<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            use serde::ser::{Error, SerializeMap, SerializeSeq};
            match self.0 {
                Value::Number(n) => {
                    const MAX: u64 = (1 << 53) - 1;
                    let number = n.as_i64().filter(|i| i.unsigned_abs() <= MAX).or_else(|| {
                        n.as_f64().filter(|v| n.is_f64() && v.abs() <= MAX as f64 && v.fract() == 0.0).map(|v| v as i64)
                    }).ok_or_else(|| S::Error::custom("take-in JSON requires safe integral numbers"))?;
                    serializer.serialize_i64(number)
                }
                Value::Object(map) => {
                    let mut entries: Vec<_> = map.iter().collect();
                    // Stable for non-index keys, retaining the order we emit on the wire.
                    entries.sort_by_key(|(k, _)| k.parse::<u32>().ok().filter(|i| i.to_string() == **k).unwrap_or(u32::MAX));
                    let mut out = serializer.serialize_map(Some(entries.len()))?;
                    for (k, v) in entries { out.serialize_entry(k, &Js(v))?; }
                    out.end()
                }
                Value::Array(items) => {
                    let mut out = serializer.serialize_seq(Some(items.len()))?;
                    for item in items { out.serialize_element(&Js(item))?; }
                    out.end()
                }
                other => other.serialize(serializer),
            }
        }
    }
    Ok(serde_json::to_string(&Js(value))?)
}

fn signed(origin: &str, path: String, seed: &[u8; 32], body: &Value) -> Result<SignedTakeIn> {
    let body = wire_json(body)?;
    if body.len() > PART_BYTES { return Err(rejected("take-in part exceeds the site's byte limit")); }
    let time = (now_ms() / 1000).to_string();
    let words = format!("fleet-take-in/1\n{origin}\nPOST\n{path}\n{time}\n{}", crypto::sha256_hex(body.as_bytes()));
    Ok(SignedTakeIn {
        origin: origin.into(), path, time, body,
        key: crypto::hex_encode(&crypto::ed25519_public_key(seed)),
        signature: crypto::hex_encode(&crypto::ed25519_sign(seed, words.as_bytes())),
    })
}

fn press_link(request: &SignedTakeIn, project: &str, word: &str, seed: &[u8; 32]) -> Result<String> {
    let (until, seal) = word.split_once('.').ok_or_else(refuse)?;
    if until.len() != 13 || !until.bytes().all(|b| b.is_ascii_digit()) || !crypto::is_lower_hex(seal, 64) { return Err(refuse()); }
    let origin = &request.origin;
    let record = format!("fleet-hub-record/1\n{project}\ntake-in {origin}\n{word}");
    let signature = crypto::hex_encode(&crypto::ed25519_sign(seed, record.as_bytes()));
    // These fields were all checked against URL-safe alphabets, including the word.
    Ok(format!("{origin}/auth/take-in?project={project}&key={}&word={word}&signature={signature}", request.key))
}

impl Payload {
    fn receipt(&self) -> Result<(String, usize)> {
        let mut hashes = Vec::with_capacity(self.parts.len());
        let mut rows = 0;
        for file in &self.parts {
            let map = file.as_object().filter(|map| !map.contains_key("ids")).ok_or_else(|| rejected("take-in file must not supply ids"))?;
            rows += map.get("messages").and_then(Value::as_array).map_or(0, Vec::len);
            hashes.push(crypto::sha256_hex(wire_json(file)?.as_bytes()));
        }
        Ok((crypto::sha256_hex(hashes.join("\n").as_bytes()), rows))
    }

    fn part(&self, id: &str, part: usize) -> Value {
        let last = self.parts.len();
        let mut body = json!({"move": id, "part": part, "of": last, "file": self.parts[part - 1]});
        if part == last { body["followers"] = json!(self.followers); }
        body
    }
}

fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    replace_atomic(path, bytes, ReplaceOptions { mode: 0o600 })
        .map_err(|e| ChatError::Io(std::io::Error::other(format!("replace keeper move file: {e}"))))?;
    Ok(())
}

impl SharedRooms {
    /// The stand-in is explicit. No move, signing or authorization path in this
    /// entry point reads a real machine key, spawns anything, or opens a socket.
    pub fn move_room(
        &self, project: &str, old: &str, to: &str, action: MoveAction, by: &Caller,
        state_root: &Path, seed: &[u8; 32], site: &mut dyn MoveSite,
    ) -> Result<MoveOutcome> {
        if *by != fleets::owner(by.name.clone()) { return Err(ChatError::Unauthorized("only the owner on this console can move a room".into())); }
        if !origin(old) || !origin(to) || old == to { return Err(rejected("room move is restricted to distinct offline .invalid homes")); }
        if action == MoveAction::Back {
            return Err(rejected("--back is unavailable until the lines can return to the old home; nothing was changed"));
        }
        if !project_id(project) || !self.projects().iter().any(|p| p == project) { return Err(refuse()); }
        let path = self.state_file(project);
        let machine = crypto::hex_encode(&crypto::ed25519_public_key(seed));
        if matches!(action, MoveAction::Look | MoveAction::Apply) {
            let (doc, _, _) = read_snapshot(&path)?;
            if action == MoveAction::Look || !doc.rest.contains_key(FIELD) {
                let (look, _) = self.move_look(project, to, state_root, doc.project.as_ref(), &machine, site)?;
                if action == MoveAction::Look || matches!(&look, MoveOutcome::Look { blockers, .. } if !blockers.is_empty()) {
                    return Ok(look);
                }
            }
        }

        self.store.may_write()?;
        // Admission changes already acquire book -> project; do not invert them.
        let _admissions = fleets::lock_move_admissions(state_root).map_err(rejected)?;
        let _lock = self.project_lock(project)?;
        if !self.projects().iter().any(|p| p == project) { return Err(refuse()); }
        let (mut doc, _, _) = read_snapshot(&path)?;
        let shelf = path.with_file_name(PARTS);
        let mut moving = if doc.rest.contains_key(FIELD) {
            let moving = Move::read(&doc)?;
            if doc.project.as_ref().is_none_or(|p| p.setup.id != project) || moving.destination.new_address != to || moving.destination.old_address != old
                || moving.transfer.as_ref().is_none_or(|t| t.machine != machine) {
                return Err(refuse());
            }
            moving
        } else {
            if action != MoveAction::Apply { return Err(refuse()); }
            let (rows, current) = {
                let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
                let idx = indexes.entry(project.into()).or_default();
                self.sync_project(project, idx)?;
                let locs: Vec<_> = idx.by_n.values().copied().collect();
                (self.read_entry_locs(idx, &locs)?, read_state_doc(&path)?.0)
            };
            doc = current;
            let source = doc.project.as_ref().filter(|p| p.setup.id == project).ok_or_else(refuse)?;
            let (look, followers) = self.move_look(project, to, state_root, Some(source), &machine, site)?;
            let MoveOutcome::Look { project: new_project, blockers } = look else { return Err(refuse()); };
            if !blockers.is_empty() { return Ok(MoveOutcome::Look { project: new_project, blockers }); }
            let word = signed(to, "/auth/take-in/word".into(), seed, &json!({"project":new_project}))?;
            if let MoveAuthorization::AwaitingPress { word: challenge } = site.authorization(&word)? {
                return Ok(MoveOutcome::PressRequired(press_link(&word, &new_project, &challenge, seed)?));
            }
            let reads = doc.read_up_to.iter().flat_map(|(room, marks)| marks.iter().map(move |(who, n)| (room.clone(), who.clone(), *n))).collect::<Vec<_>>();
            let mut file = fleetd_room::back(source, &rows, &doc.looks, &reads, (0, u64::MAX));
            // A carried file can have a mark from an older home. It never belongs here.
            if let Some(messages) = file["messages"].as_array_mut() {
                for message in messages.iter_mut().filter_map(Value::as_object_mut) { message.remove("mark_json"); }
            }
            let payload = Payload { parts: fleetd_room::split(&file, PART_ROWS).map_err(rejected)?, followers };
            let (hash, rows) = payload.receipt()?;
            let id = crypto::hex_encode(&crypto::random_bytes::<16>()?);
            let parts = payload.parts.len();
            if parts == 0 { return Err(refuse()); }
            for part in 1..=parts {
                if wire_json(&payload.part(&id, part))?.len() > PART_BYTES { return Err(rejected("take-in part exceeds the site's byte limit")); }
            }
            let payload_bytes = serde_json::to_vec(&payload)?;
            let moving = Move {
                phase: Phase::Frozen, move_id: id, previous_core: source.core,
                destination: Destination { old_address: old.into(), new_address: to.into(), new_project, ids: BTreeMap::new() },
                owner_is: None,
                transfer: Some(Transfer { machine, payload_hash: crypto::sha256_hex(&payload_bytes), hash, rows, parts, next: 1, abandoning: false,
                    rooms: source.setup.rooms.list.iter().map(|room| room.id.clone()).collect(),
                    agents: source.setup.agents.list.iter().map(|agent| agent.id.clone()).collect(), }),
            };
            moving.validate()?;
            // Stage the exact retry bytes, then the guard, then close in one state.json replacement.
            // No part leaves before the durable closed state exists.
            replace(&shelf, &payload_bytes)?;
            replace(&path.with_file_name(GUARD), b"state.json required\n")?;
            doc.project.as_mut().ok_or_else(refuse)?.core = CLOSED_CORE;
            publish_move(self, &path, &mut doc, &moving)?;
            moving
        };

        // A previous process may have seen rename succeed but parent sync fail.
        // Never ask the site to write against only a visible freeze.
        sync_dir(path.parent().ok_or_else(refuse)?)?;
        let route = format!("/v1/take-in/{}", moving.destination.new_project);
        let ask = |site: &mut dyn MoveSite, body| {
            let request = signed(to, route.clone(), seed, &body)?;
            site.request(&request)
        };
        let id = moving.move_id.clone();
        let moved = matches!(moving.phase, Phase::Moved);
        if action == MoveAction::GiveUp {
            if moved { return Err(refuse()); }
            moving.transfer.as_mut().ok_or_else(refuse)?.abandoning = true;
            publish_move(self, &path, &mut doc, &moving)?;
            let answer = ask(site, json!({"move":id,"give_up":true}))?;
            if answer["ok"] != true || answer["move"] != id || answer["given_up"] != true {
                return Err(rejected("no durable move-bound fence; old home stays closed"));
            }
            remove_shelf(&shelf)?;
            doc.project.as_mut().ok_or_else(refuse)?.core = moving.previous_core;
            doc.rest.remove(FIELD);
            replace(&path, &serde_json::to_vec(&doc)?)?;
            self.change.fetch_add(1, Ordering::Release);
            fs::remove_file(path.with_file_name(GUARD))?;
            sync_dir(path.parent().ok_or_else(refuse)?)?;
            return Ok(MoveOutcome::Reopened(id));
        }
        let transfer = moving.transfer.as_ref().ok_or_else(refuse)?;
        if moved {
            if transfer.abandoning { return Err(rejected("an earlier back request was recorded; the old home stays closed until the lines can return")); }
            remove_shelf(&shelf)?;
            return Ok(MoveOutcome::Moved(id));
        }

        // A durable receipt settles what already happened; it is checked against
        // the frozen move, not today's grants or the retry spool.
        let mut final_answer = ask(site, json!({"move":id,"receipt":true}))?;
        if final_answer["ok"] != true || final_answer.get("receipt").is_none() { return Err(refuse()); }
        if final_answer["receipt"].is_null() && final_answer["done"] == false {
            if transfer.abandoning { return Err(rejected("a destination give-up fence was requested; repeat --give-up; old home stays closed")); }
            let bytes = fleetd_infra::fs::read_regular(&shelf)?;
            if crypto::sha256_hex(&bytes) != transfer.payload_hash { return Err(refuse()); }
            let payload: Payload = serde_json::from_slice(&bytes)?;
            if payload.parts.len() != transfer.parts || payload.receipt()? != (transfer.hash.clone(), transfer.rows)
                || !(1..=transfer.parts).contains(&transfer.next) { return Err(refuse()); }
            let (_, blockers, current_grants) = move_grants(state_root, doc.project.as_ref().ok_or_else(refuse)?, &transfer.machine)?;
            if !blockers.is_empty() || payload.followers != current_grants {
                return Err(rejected("follower grants changed; old home stays closed; confirm a destination fence before retrying with new grants"));
            }
            for part in transfer.next..=transfer.parts {
                let answer = ask(site, payload.part(&id, part))?;
                if part == payload.parts.len() {
                    final_answer = answer;
                    break;
                }
                if answer["ok"] != true || answer["done"] != false || answer["move"] != id { return Err(refuse()); }
                moving.transfer.as_mut().ok_or_else(refuse)?.next = part + 1;
                publish_move(self, &path, &mut doc, &moving)?;
            }
        }
        finish_move(self, &path, &mut doc, &mut moving, &final_answer)?;
        remove_shelf(&shelf)?;
        Ok(MoveOutcome::Moved(id))
    }

    fn move_look(&self, project: &str, to: &str, state_root: &Path, source: Option<&Project>, machine: &str, site: &mut dyn MoveSite) -> Result<(MoveOutcome, Vec<Value>)> {
        let source = source.filter(|p| p.setup.id == project).ok_or_else(|| rejected("the keeper project has no readable snapshot"))?;
        let (inventory, mut blockers, followers) = move_grants(state_root, source, machine)?;
        let look = site.look(to, &inventory)?;
        if !project_id(&look.project) { return Err(refuse()); }
        blockers.extend(look.taken_agents.iter().map(|a| format!("agent name taken: {a}")));
        blockers.extend(look.older_fleets.iter().map(|f| format!("older Fleet: {f}")));
        Ok((MoveOutcome::Look { project: look.project, blockers }, followers))
    }
}

fn move_grants(state_root: &Path, source: &Project, machine: &str) -> Result<(MoveInventory, Vec<String>, Vec<Value>)> {
    let peers = fleets::move_admissions(state_root, &source.setup.id).map_err(rejected)?;
    let agents = &source.setup.agents.list;
    let rooms = &source.setup.rooms.list;
    let inventory = MoveInventory {
        agents: agents.iter().map(|a| a.id.clone()).collect(),
        rooms: rooms.iter().map(|r| r.id.clone()).collect(),
        fleets: peers.iter().map(|(fleet, _, _)| fleet.clone()).collect(),
        missing_keys: peers.iter().filter(|(_, key, _)| key.is_none()).map(|(fleet, _, _)| fleet.clone()).collect(),
    };
    let mut blockers: Vec<_> = inventory.missing_keys.iter().map(|f| format!("no computer key: {f}")).collect();
    // No permission widening: the visit adapter cannot preserve a time limit,
    // a narrower read grant, a private room, or a guest's room list.
    if rooms.is_empty() || rooms.iter().any(|r| r.only.is_some() || r.meld.is_some()) || !source.setup.guests.list.is_empty()
        || agents.iter().any(|a| a.visit.is_some()) {
        blockers.push("private-room, guest and limited visit grants are not supported by the offline mover".into());
    }
    let follower = |key: &str, name: &str| json!({"key":key,"name":name,"rooms":inventory.rooms});
    let mut keys = BTreeSet::from([machine.to_owned()]);
    let mut followers = Vec::new();
    if agents.iter().any(|a| a.fleet_id == LOCAL_FLEET_ID) { followers.push(follower(machine, LOCAL_FLEET_ID)); }
    for (fleet, key, full_history) in peers {
        if !full_history || !agents.iter().any(|a| a.fleet_id == fleet) {
            blockers.push(format!("no full-history grant for Fleet {fleet}"));
        } else if let Some(key) = key {
            if keys.insert(key.clone()) { followers.push(follower(&key, &fleet)); }
            else { blockers.push(format!("computer key is shared by Fleet {fleet} and another follower")); }
        }
    }
    Ok((inventory, blockers, followers))
}

fn finish_move(home: &SharedRooms, path: &Path, doc: &mut StateDoc, moving: &mut Move, answer: &Value) -> Result<()> {
    let transfer = moving.transfer.as_ref().ok_or_else(refuse)?;
    let receipt = &answer["receipt"];
    if answer["ok"] != true || answer["done"] != true || receipt["move"] != moving.move_id
        || receipt["hash"] != transfer.hash || receipt["rows"].as_u64() != Some(transfer.rows as u64) {
        return Err(rejected("missing or mismatched durable take-in receipt; old home stays closed"));
    }
    let ids: BTreeMap<String, String> = serde_json::from_value(receipt["ids"].clone())
        .map_err(|_| rejected("site did not return its id map; old home stays closed"))?;
    let unique: BTreeSet<_> = ids.values().collect();
    let keeper_guest = format!("guest:fleet/{}/{}", transfer.machine, fleets::OWNER);
    if unique.len() != ids.len() || transfer.rooms.iter().any(|room| !ids.get(room).is_some_and(|to| to.strip_prefix("chan_").is_some_and(project_id)))
        || ids.iter().any(|(from, to)| {
            !transfer.rooms.contains(from)
                && !(transfer.agents.contains(from) && to == &format!("agent:{from}"))
                && !(from == fleets::OWNER && to == &keeper_guest)
        }) {
        return Err(rejected("site ids do not match the moved rooms and agents; old home stays closed"));
    }
    let owner_is = match receipt.get("owner_is") {
        None => None,
        Some(value) => Some(value.as_str().filter(|id| site_owner_id(id)).ok_or_else(|| {
            rejected("site did not return a valid approver id; old home stays closed")
        })?.to_owned()),
    };
    moving.destination.ids = ids;
    moving.owner_is = owner_is;
    moving.transfer.as_mut().ok_or_else(refuse)?.abandoning = false;
    moving.phase = Phase::Moved;
    moving.validate()?;
    publish_move(home, path, doc, moving)
}

fn remove_shelf(shelf: &Path) -> Result<()> {
    match fs::remove_file(shelf) {
        Ok(()) => sync_dir(shelf.parent().ok_or_else(refuse)?)?,
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => {},
        Err(why) => return Err(why.into()),
    }
    Ok(())
}

fn publish_move(home: &SharedRooms, path: &Path, doc: &mut StateDoc, moving: &Move) -> Result<()> {
    doc.rest.insert(FIELD.into(), serde_json::to_value(moving)?);
    replace(path, &serde_json::to_vec(doc)?)?;
    home.change.fetch_add(1, Ordering::Release);
    Ok(())
}
