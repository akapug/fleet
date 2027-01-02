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
    pub needs_press: bool,
    pub taken_agents: Vec<String>,
}

#[derive(Debug)]
pub enum MoveOutcome {
    Look { project: String, blockers: Vec<String>, notices: Vec<String> },
    PressRequired { link: String, notices: Vec<String> },
    Moved { id: String, notices: Vec<String> },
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
    fn look(&mut self, origin: &str, inventory: &MoveInventory, move_id: &str, sign: &dyn Fn(&str) -> Result<SignedTakeIn>) -> Result<MoveLook>;
    /// Only a clean signed look may confirm a ticket. A word only asks for a press.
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
    // Older snapshots cannot prove which lines were able to come back.
    #[serde(default)]
    pub(super) returnable: Option<BTreeMap<String, String>>,
    // Keep the locked look's reasons locally, even after the retry shelf is gone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    notices: Vec<String>,
    rooms: Vec<String>,
    agents: Vec<String>,
    /// The computer of each Fleet this room had let in, as it was closed: [`Move::sign`] vouches for them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) computers: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    // Local only: covered by payload_hash, never a field of part() or the site receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grants_at: Option<u64>,
    // Local format marker: older keepers could omit every call due to activity.
    #[serde(default)]
    resets_counters: bool,
    parts: Vec<Value>,
    followers: Vec<Value>,
}

fn rejected(why: impl Into<String>) -> ChatError { ChatError::InvalidInput(why.into()) }

fn origin(url: &str) -> bool {
    // Intentionally only the fabricated destination namespace. Changing this is not
    // enough to enable a live command: caller policy and site activation are separate.
    url.strip_prefix("https://").is_some_and(|host| {
        host.len() <= 253 && host.ends_with(".invalid") && host.split('.').all(|label| {
            (1..=63).contains(&label.len()) && !label.starts_with('-') && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
    })
}

/// Validate both ends before a caller prepares the offline keeper or a site adapter.
pub fn valid_move_route(project: &str, old: &str, to: &str, target: &str) -> bool {
    project_id(project) && target_parts(target).is_some() && origin(old) && origin(to) && old != to
}

// Site groups.id (shared-types/group-ids.ts) is not a local project or channel id.
fn target_parts(id: &str) -> Option<(&str, &str)> {
    let (owner, slug) = id.strip_prefix("proj:")?.split_once('/')?;
    let segment = |s: &str| project_id(s) && !s.bytes().any(|b| b.is_ascii_uppercase());
    (segment(owner) && segment(slug)).then_some((owner, slug))
}

// Both segments are unreserved. Only the two fixed separators need escaping.
fn target_component(id: &str) -> Option<String> {
    let (owner, slug) = target_parts(id)?;
    Some(format!("proj%3A{owner}%2F{slug}"))
}

impl SignedTakeIn {
    /// computerAsks signs URL.pathname, before the room door decodes the id.
    pub fn project_path(id: &str) -> Option<String> {
        Some(format!("/v1/take-in/{}", target_component(id)?))
    }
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
    let project = target_component(project).ok_or_else(refuse)?;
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
        if !project_id(project) || !self.projects().iter().any(|p| p == project) { return Err(refuse()); }
        let path = self.state_file(project);
        let machine = crypto::hex_encode(&crypto::ed25519_public_key(seed));
        let mut planned = None;
        if matches!(action, MoveAction::Look | MoveAction::Apply) {
            let (doc, _, _) = read_snapshot(&path)?;
            if action == MoveAction::Look || !doc.rest.contains_key(FIELD) {
                let id = if doc.rest.contains_key(FIELD) { Move::read(&doc)?.move_id } else { crypto::hex_encode(&crypto::random_bytes::<16>()?) };
                let (look, Grants { mut blockers, notices, .. }, _) = self.move_look(project, to, state_root, doc.project.as_ref(), &machine, site, &id, seed)?;
                if !valid_move_route(project, old, to, &look.project) { return Err(refuse()); }
                if action == MoveAction::Look && look.needs_press { blockers.push("destination owner approval required".into()); }
                if action == MoveAction::Look || !blockers.is_empty() {
                    return Ok(MoveOutcome::Look { project: look.project, blockers, notices });
                }
                if look.needs_press {
                    return authorize(site, to, &look, seed, &notices)?.ok_or_else(refuse);
                }
                planned = Some((id, look.project));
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
            let (id, new_project) = planned.ok_or_else(refuse)?;
            let (look, Grants { blockers, followers, notices }, grants_at) = self.move_look(project, to, state_root, Some(source), &machine, site, &id, seed)?;
            if look.project != new_project { return Err(refuse()); }
            if !blockers.is_empty() { return Ok(MoveOutcome::Look { project: new_project, blockers, notices }); }
            if let Some(press) = authorize(site, to, &look, seed, &notices)? { return Ok(press); }
            let reads = doc.read_up_to.iter().flat_map(|(room, marks)| marks.iter().map(move |(who, n)| (room.clone(), who.clone(), *n))).collect::<Vec<_>>();
            let mut file = fleetd_room::back(source, &rows, &doc.looks, &reads, (0, u64::MAX));
            // A carried file can have a mark from an older home. It never belongs here.
            if let Some(messages) = file["messages"].as_array_mut() {
                for message in messages.iter_mut().filter_map(Value::as_object_mut) { message.remove("mark_json"); }
            }
            // The site takes a mark only of somebody the keeper may bring, and refuses the whole file for one other.
            // No Fleet, guest or service of this home has a name there; a follower reads on from its own mark.
            if let Some(marks) = file["read_marks"].as_array_mut() {
                marks.retain(|mark| mark["user_id"].as_str().is_some_and(|who| !["fleet:", "guest:", "service:"].iter().any(|sort| who.starts_with(sort))));
            }
            let payload = Payload { grants_at: Some(grants_at), resets_counters: true, parts: fleetd_room::split(&file, PART_ROWS).map_err(rejected)?, followers };
            let (hash, rows) = payload.receipt()?;
            let parts = payload.parts.len();
            if parts == 0 { return Err(refuse()); }
            for part in 1..=parts {
                if wire_json(&payload.part(&id, part))?.len() > PART_BYTES { return Err(rejected("take-in part exceeds the site's byte limit")); }
            }
            let payload_bytes = serde_json::to_vec(&payload)?;
            let computers: BTreeMap<String, String> = payload.followers.iter().filter_map(|f| Some((f["name"].as_str()?.into(), f["key"].as_str()?.into()))).collect();
            // move_look just checked the exact admission and its poll under the book lock.
            let returnable = {
                let tracker = self.change_tracker.lock().unwrap_or_else(|e| e.into_inner());
                computers.keys().filter(|id| *id != LOCAL_FLEET_ID).map(|id| {
                    let poll = tracker.polls.get(&(project.to_owned(), id.clone()))?;
                    poll.can_return.then(|| (id.clone(), poll.peer.move_mark()))
                }).collect()
            };
            let moving = Move {
                phase: Phase::Frozen, move_id: id, previous_core: source.core,
                destination: Destination { old_address: old.into(), new_address: to.into(), new_project, ids: BTreeMap::new() },
                owner_is: None,
                transfer: Some(Transfer { machine, notices, computers, returnable, payload_hash: crypto::sha256_hex(&payload_bytes), hash, rows, parts, next: 1, abandoning: false,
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
        let route = SignedTakeIn::project_path(&moving.destination.new_project).ok_or_else(refuse)?;
        let ask = |site: &mut dyn MoveSite, body| {
            let request = signed(to, route.clone(), seed, &body)?;
            site.request(&request).map_err(|e| match e {
                // The freeze gives no new link, but the first one's page takes a new press.
                ChatError::InvalidInput(why) if action != MoveAction::GiveUp && why.ends_with("the press is a day old: press again") => rejected(format!(
                    "{why}: open the first link of this move again, press there, then `fleet room move {project} --to {to} --apply` goes on with the same move. Without that link: the same command with --give-up, then the move from the start")),
                e => e,
            })
        };
        let id = moving.move_id.clone();
        let moved = matches!(moving.phase, Phase::Moved);
        if matches!(action, MoveAction::GiveUp | MoveAction::Back) {
            if moved != (action == MoveAction::Back) { return Err(refuse()); }
            if moved {
                let t = moving.transfer.as_ref().ok_or_else(refuse)?;
                let Some(marks) = t.returnable.as_ref().filter(|_| !t.abandoning) else {
                    return Err(rejected("Cannot take this move back until the lines can return. Keep using the room at the site."));
                };
                let peers = fleets::move_peers(state_root, project).map_err(rejected)?;
                if peers.len() != marks.len() || peers.len() != t.computers.keys().filter(|id| *id != LOCAL_FLEET_ID).count()
                    || peers.iter().any(|(peer, key, full)| !full || key.is_none() || key.as_ref() != t.computers.get(&peer.id)
                        || marks.get(&peer.id) != Some(&peer.move_mark())) {
                    return Err(rejected("The joined Fleets have changed. Keep using the room at the site."));
                }
                let answer = ask(site, json!({"move":id,"back":true,"hash":t.hash,"rows":t.rows}))?;
                let back = &answer["back"];
                if answer["ok"] != true || answer["move"] != id || back["move"] != id || back["hash"] != t.hash
                    || back["rows"].as_u64() != Some(t.rows as u64) || back["at"].as_u64().unwrap_or(0) == 0 {
                    return Err(rejected("The site did not confirm this exact return. The old room stays closed; try --back again."));
                }
                // Publish these with the reopened snapshot, not before. A retry after a lost HTTPS answer
                // sees the same fence. No site response or caller-supplied address goes to a follower.
                let mut proofs = Map::new();
                for name in t.computers.keys() {
                    let index = marks.get(name).unwrap_or(name);
                    proofs.insert(index.clone(), sign_word(json!({"phase":"returned","move_id":id,"old_project":project,
                        "old_address":old,"new_address":to,"new_project":moving.destination.new_project,
                        "follower":name,"at":back["at"]}), seed)?);
                }
                doc.rest.insert(format!("returned_{id}"), Value::Object(proofs));
            } else {
                moving.transfer.as_mut().ok_or_else(refuse)?.abandoning = true;
                publish_move(self, &path, &mut doc, &moving)?;
                let answer = ask(site, json!({"move":id,"give_up":true}))?;
                if answer["ok"] != true || answer["move"] != id || answer["given_up"] != true {
                    return Err(rejected("no durable move-bound fence; old home stays closed"));
                }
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
        let notices = transfer.notices.clone();
        if moved {
            if transfer.abandoning { return Err(rejected("an earlier back request was recorded; the old home stays closed until the lines can return")); }
            remove_shelf(&shelf)?;
            return Ok(MoveOutcome::Moved { id, notices });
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
            // A pre-seats shelf only promised readers. Compare that exact format for
            // the entire move or none of it; send the hashed payload, never today's grants.
            let legacy = !payload.resets_counters && payload.grants_at.is_none() && !payload.followers.is_empty() && payload.followers.iter().all(|row| {
                row.as_object().is_some_and(|map| map.len() == 3 && ["key", "name", "rooms"].iter().all(|k| map.contains_key(*k)))
            });
            let source = doc.project.as_ref().ok_or_else(refuse)?;
            let (_, Grants { blockers, followers: current_grants, .. }) = if legacy {
                reader_grants(state_root, source, &transfer.machine)?
            } else {
                // A backwards clock cannot expire a limit. Never age a grant on retry.
                if payload.grants_at.is_some_and(|at| at == 0 || at > now_ms()) { return Err(refuse()); }
                if payload.resets_counters && payload.grants_at.is_none() { return Err(refuse()); }
                let (inventory, mut grants) = move_grants(state_root, source, &transfer.machine, payload.grants_at)?;
                // An old busy shelf may have withheld all calls. Compare the narrower
                // scope only in that case; never accept a partial list or edit the shelf.
                if !payload.resets_counters && payload.followers.iter().all(|f| f.get("call").is_none())
                    && (!source.calls.is_empty() || source.work.values().any(|w| w.steps > 0)) {
                    for row in &mut grants.followers { row.as_object_mut().ok_or_else(refuse)?.remove("call"); }
                }
                (inventory, grants)
            };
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
        Ok(MoveOutcome::Moved { id, notices })
    }

    /// The open questions of which a move leaves an earlier asker unheard: `fleetd_room::back` carries the return to who
    /// wrote the asking row and to nobody before him.
    fn cut_chains(&self, project: &str, source: &Project) -> Result<usize> {
        let waited: Vec<_> = source.work.values().filter(|w| !w.back.is_empty()).collect();
        if waited.is_empty() { return Ok(0); }
        let mut indexes = self.indexes.lock().unwrap_or_else(|e| e.into_inner());
        let idx = indexes.entry(project.into()).or_default();
        self.sync_project(project, idx)?;
        let locs: Vec<_> = waited.iter().filter_map(|w| idx.by_n.get(&w.n).copied()).collect();
        let authors: BTreeMap<u64, String> = self.read_entry_locs(idx, &locs)?.into_iter().map(|row| (row.n, row.actor.id)).collect();
        Ok(waited.iter().filter(|w| w.back.len() > 1 || w.back.last() != authors.get(&w.n)).count())
    }

    fn move_look(&self, project: &str, to: &str, state_root: &Path, source: Option<&Project>, machine: &str, site: &mut dyn MoveSite, id: &str, seed: &[u8; 32]) -> Result<(MoveLook, Grants, u64)> {
        let source = source.filter(|p| p.setup.id == project).ok_or_else(|| rejected("the keeper project has no readable snapshot"))?;
        let grants_at = now_ms();
        if grants_at == 0 { return Err(refuse()); }
        let (inventory, mut grants) = move_grants(state_root, source, machine, Some(grants_at))?;
        let names: BTreeSet<_> = inventory.agents.iter().collect();
        if names.len() > 500 || names.iter().any(|n| n.is_empty() || n.contains(':') || matches!(n.as_str(), "owner" | "fleet")) {
            return Err(rejected("take-in requires at most 500 distinct bare agent names"));
        }
        let sign = |destination: &str| {
            let path = SignedTakeIn::project_path(destination).ok_or_else(refuse)?;
            signed(to, path, seed, &json!({"move":id,"look":true,"names":names}))
        };
        let look = site.look(to, &inventory, id, &sign)?;
        if target_parts(&look.project).is_none() { return Err(refuse()); }
        grants.blockers.extend(look.taken_agents.iter().map(|a| match source.setup.agents.list.iter().find(|held| held.id == *a) {
            Some(held) => format!("agent name taken: {a} of Fleet {}", held.fleet_id),
            None => format!("agent name taken: {a}"),
        }));
        // Only this keeper has met its followers. Unknown and stale polls block freeze too.
        // One without an agent has its own line, and that one alone.
        grants.blockers.extend(self.move_unready(project)?.into_iter().filter(|(fleet, _)| source.setup.agents.list.iter().any(|a| a.fleet_id == *fleet)).map(|(_, line)| line));
        let cut = self.cut_chains(project, source)?;
        if cut > 0 {
            grants.notices.push(format!("{cut} open question(s) went on from one agent to the next, and the first asker will not hear the answer after the move: wait until they are answered, or the first asker reads it in the room himself"));
        }
        Ok((look, grants, grants_at))
    }
}

fn authorize(site: &mut dyn MoveSite, to: &str, look: &MoveLook, seed: &[u8; 32], notices: &[String]) -> Result<Option<MoveOutcome>> {
    let word = signed(to, "/auth/take-in/word".into(), seed, &json!({"project":look.project}))?;
    match site.authorization(&word)? {
        MoveAuthorization::AwaitingPress { word: challenge } => Ok(Some(MoveOutcome::PressRequired { link: press_link(&word, &look.project, &challenge, seed)?, notices: notices.to_vec() })),
        MoveAuthorization::TicketConfirmed if !look.needs_press => Ok(None),
        MoveAuthorization::TicketConfirmed => Err(refuse()),
    }
}

struct Grants {
    blockers: Vec<String>,
    notices: Vec<String>,
    followers: Vec<Value>,
}

fn reader_grants(state_root: &Path, source: &Project, machine: &str) -> Result<(MoveInventory, Grants)> {
    let peers = fleets::move_admissions(state_root, &source.setup.id).map_err(rejected)?;
    let agents = &source.setup.agents.list;
    let rooms = &source.setup.rooms.list;
    let inventory = MoveInventory {
        agents: agents.iter().map(|a| a.id.clone()).collect(),
        rooms: rooms.iter().map(|r| r.id.clone()).collect(),
        fleets: peers.iter().map(|(fleet, _, _)| fleet.clone()).collect(),
        missing_keys: peers.iter().filter(|(_, key, _)| key.is_none()).map(|(fleet, _, _)| fleet.clone()).collect(),
    };
    let has_agent = |fleet: &str| agents.iter().any(|a| a.fleet_id == fleet);
    let mut blockers: Vec<_> = inventory.missing_keys.iter().filter(|f| has_agent(f)).map(|f| format!("no computer key: {f}")).collect();
    // No permission widening: the visit adapter cannot preserve a time limit,
    // a narrower read grant, a private room, or a guest's room list.
    if rooms.is_empty() { blockers.push("the project has no room to move".into()); }
    blockers.extend(rooms.iter().filter(|r| r.only.is_some() || r.meld.is_some()).map(|r| format!("room {} is private: a private room cannot move", r.id)));
    if !source.setup.guests.list.is_empty() { blockers.push("the project has guests: their limited passes cannot move".into()); }
    let visiting: BTreeSet<_> = agents.iter().filter(|a| a.visit.is_some()).map(|a| a.fleet_id.as_str()).collect();
    blockers.extend(visiting.into_iter().map(|fleet| format!(
        "Fleet {fleet} is here on a visit, which cannot move: wait until it is over, or fleet room dismiss {fleet} --project {}", source.setup.id)));
    let follower = |key: &str, name: &str| json!({"key":key,"name":name,"rooms":inventory.rooms});
    let mut keys = BTreeSet::from([machine.to_owned()]);
    let mut followers = Vec::new();
    if agents.iter().any(|a| a.fleet_id == LOCAL_FLEET_ID) { followers.push(follower(machine, LOCAL_FLEET_ID)); }
    for (fleet, key, full_history) in peers {
        if !has_agent(&fleet) {
            blockers.push(format!("Fleet {fleet} has no agent in this room any more: fleet room dismiss {fleet} --project {}, or let it bring one back", source.setup.id));
        } else if !full_history {
            blockers.push(format!("no full-history grant for Fleet {fleet}"));
        } else if let Some(key) = key {
            if keys.insert(key.clone()) { followers.push(follower(&key, &fleet)); }
            else { blockers.push(format!("computer key is shared by Fleet {fleet} and another follower")); }
        }
    }
    Ok((inventory, Grants { blockers, followers, notices: vec![] }))
}

fn move_grants(state_root: &Path, source: &Project, machine: &str, grants_at: Option<u64>) -> Result<(MoveInventory, Grants)> {
    let (inventory, mut grants) = reader_grants(state_root, source, machine)?;
    let Grants { blockers, notices, followers } = &mut grants;
    let agents = &source.setup.agents.list;
    // Every standing agent must have exactly one home. In particular a peer in
    // the book cannot impersonate the keeper, or a listed person (whose plan
    // and work permission are checked separately by SharedRooms on each post).
    let homes: BTreeSet<_> = followers.iter().filter_map(|f| f["name"].as_str()).collect();
    let team = &source.setup.audience;
    let people: BTreeSet<_> = team.owners.iter().chain(&team.members).chain(&team.viewers)
        .map(|id| fleetd_room::word_key(id)).collect();
    let unsupported = |id: &str| !project_id(id) || id.len() > 100 || people_list::is_id(id)
        || people.contains(&fleetd_room::word_key(id));
    for fleet in inventory.fleets.iter().filter(|f| f.eq_ignore_ascii_case(LOCAL_FLEET_ID) || unsupported(f)) {
        blockers.push(format!("the name of Fleet {fleet} cannot move: it is this Fleet's own, a person's, or not of letters, digits, - and _"));
    }
    let (mut ids, mut homeless) = (BTreeSet::new(), BTreeSet::new());
    for a in agents {
        let fleet = a.fleet_id.as_str();
        if !homes.contains(fleet) { homeless.insert(fleet); }
        let why = if !ids.insert(fleetd_room::word_key(&a.id)) { "another agent here has the same name" }
            else if unsupported(&a.id) { "its name is a person's, or not of letters, digits, - and _" }
            else if a.reads_answers { "it runs on no Fleet" }
            else { continue };
        blockers.push(format!("agent {} of Fleet {fleet} cannot move: {why}", a.id));
    }
    // A Fleet of the book without a home has its own line already (reader_grants).
    blockers.extend(homeless.into_iter().filter(|fleet| !inventory.fleets.iter().any(|f| f == fleet)).map(|fleet| format!(
        "Fleet {fleet} has agents in this room but is not let in: fleet room dismiss {fleet} --project {}, or admit it again", source.setup.id)));
    if source.moving.is_some() { blockers.push("another move of this room stands open".into()); }
    if !blockers.is_empty() { return Ok((inventory, grants)); }

    // Counts restart at the site. A person's quiet mark or custom limit is
    // different: the carry file cannot express it, so withhold calls instead.
    use fleetd_room::{AGENT_CALLS_IN_A_ROW, OTHER_CALLS, Role, WHO_MAY_CALL};
    let cross_fleet = homes.len() > 1;
    let mut reasons = Vec::new();
    if source.quiet.values().any(|until| *until == 0 || grants_at.is_none_or(|now| *until > now)) {
        reasons.push("a quiet mark is still active");
    }
    if source.rules.value(&AGENT_CALLS_IN_A_ROW) != AGENT_CALLS_IN_A_ROW.default {
        reasons.push("the limit on consecutive agent calls is customized");
    }
    if source.rules.value(&OTHER_CALLS) != OTHER_CALLS.default {
        reasons.push("the limit on other calls is customized");
    }
    let targets: BTreeSet<_> = source.setup.calls().into_values().flatten().collect();
    for follower in followers {
        let fleet = follower["name"].as_str().ok_or_else(refuse)?;
        let seats: BTreeSet<_> = agents.iter().filter(|a| a.fleet_id == fleet).map(|a| &a.id).collect();
        let call: Vec<_> = targets.iter().filter(|id| !seats.contains(*id)).collect();
        if !call.is_empty() && cross_fleet {
            let mut why = reasons.clone();
            if !fleetd_room::people::may_call(source.rules.value(&WHO_MAY_CALL), Role::Fleet, false, fleet) {
                why.push("the room's calling rule excludes this Fleet");
            }
            if why.is_empty() { follower["call"] = json!(call); }
            else { notices.push(format!("Fleet {fleet} will lose calls to other Fleets after the move: {}.", why.join("; "))); }
        }
        follower["seats"] = json!(seats);
    }
    Ok((inventory, grants))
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
    // The receipt names outside rooms, not the bare channel ids in the file.
    // Encode the frozen destination once so no other spelling or project can match.
    let project = crypto::base64_encode(moving.destination.new_project.as_bytes());
    let prefix = format!("{}.chan_", project.trim_end_matches('=').replace('+', "-").replace('/', "_"));
    if unique.len() != ids.len()
        || transfer.rooms.iter().any(|room| !ids.get(room).and_then(|to| to.strip_prefix(&prefix)).is_some_and(project_id))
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
