//! Keyed machine DMs and room notices from the front's own services, served by duty 9. Duty 4's land notices (`RoomPost`
//! / `ActClose`) and duty 5's BNW watch (a marked row past its window wakes its holder, fleetd_bones::bnw) each write
//! through the chat store. The front owns every duty, so it is the one place that joins them.
//!
//! These services run here and hold no seat key, so each message is a keyed machine row from a subsystem sender
//! (fleetd_chat::store::SUBSYSTEMS), signed by the front's machine key so the reader can check it; its key is the
//! delivery's, so a retry writes nothing new.

use fleetd_chat::error::ChatError;
use fleetd_chat::store::{dm_room, ChatStore};
use fleetd_gates::land::ports::{ActClose, GreenHeads, RoomPost};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The machine sender a land's conflict DM is written from (VERIFY).
const LAND: &str = "auto-land";
/// The machine sender the bones kernel's wakes are written from (STATUS).
pub(crate) const BONES: &str = "bones";
const AUTOSWITCH: &str = "autoswitch";
const SEAT_EVENTS: &str = "seat-events";

pub(crate) const SILENT_DROP: &str = "silent-drop";

/// Duty 10's account switch rows: (room, text, dm, key). A named `dm` writes into that seat's DM lane, else into `room`.
pub type Say = Arc<dyn Fn(&str, &str, Option<&str>, Option<&str>) -> Result<(), String> + Send + Sync>;

/// Whether a keyed row stands. The store refuses a written key with other words, which is right for a double post; a clock
/// that begins again with an empty memory asks with words that have moved since, and its reader HAS the row: told.
/// Every other refusal is a row nobody got.
fn told<T>(answer: fleetd_chat::error::Result<T>) -> Result<(), String> {
    match answer {
        Ok(_) | Err(ChatError::KeyReused(_)) => Ok(()),
        Err(why) => Err(why.to_string()),
    }
}

struct MachineTell {
    store: ChatStore,
    sender: &'static str,
}

impl MachineTell {
    fn post_room(&self, room: &str, text: &str, key: Option<&str>) -> Result<(), String> {
        let seed = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| format!("the machine key does not read: {e}"))?;
        told(fleetd_chat::post::machine_row(&self.store, room, self.sender, text, seed.as_ref(), key))
    }

    fn post(&self, to: &str, text: &str, key: Option<&str>) -> Result<(), String> {
        let lane = self.store.resolve_dm_target(&dm_room(to)).map_err(|e| e.to_string())?;
        self.post_room(&lane, text, key)
    }
}

/// Signs orders for a standing land process with the key this front signs its agreements with.
pub fn seal(state_root: &Path) -> Arc<fleetd_gates::land::stand::Seal> {
    let root = state_root.to_path_buf();
    Arc::new(move |text| {
        let seed = fleetd_chat::machinekey::ensure(&root).map_err(|e| e.to_string())?;
        Ok(fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::ed25519_sign(&seed, text)))
    })
}

/// Duty 4's room post door for red-cap asks over the same chat store.
pub fn room_post(chat_dir: &Path, state_root: &Path) -> Arc<dyn RoomPost> {
    Arc::new(MachineTell { store: ChatStore::new(chat_dir, state_root), sender: LAND })
}

/// Duty 9's close of a landed change's open [ACT] refusal rows, over the same chat store. Each open refusal row
/// the engine posted for `lane` in `room` — `[ACT] @seat fleet land, project: not landed: <lane> (<tip>): ...`,
/// sender [`LAND`] — and each row saying the lane went out of main is acked done with the landed sha through fleetd-chat's own ack op, the record
/// `fleet chat ack ID done --sha SHA` writes: in-process, never a spawned program, never overwriting an existing
/// ack by `seat`, and never touching another lane, another project, another sender, or TakenOut/Hunted alerts.
pub fn act_close(chat_dir: &Path, state_root: &Path, global: &Path) -> Arc<dyn ActClose> {
    Arc::new(ActCloseDoor { chat_dir: chat_dir.to_path_buf(), state_root: state_root.to_path_buf(), global: global.to_path_buf() })
}

const ACT_CLOSE_ROOM_CAP: usize = 32;
const ACT_CLOSE_MAX_BYTES: usize = 4 << 20;
const ACT_CLOSE_PROBE_BYTES: u64 = 64;

#[derive(Clone)]
struct LandActRow {
    id: String,
    ts: String,
    seat: String,
    text: String,
}

#[derive(Default)]
struct CachedActRoom {
    dev: u64,
    ino: u64,
    off: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
    rows: Vec<LandActRow>,
    bytes: usize,
}

impl CachedActRoom {
    fn recompute_bytes(&mut self, path_len: usize) {
        let rows_b: usize = self
            .rows
            .iter()
            .map(|r| std::mem::size_of::<LandActRow>() + r.id.capacity() + r.ts.capacity() + r.seat.capacity() + r.text.capacity())
            .sum();
        let slack_b = self.rows.capacity().saturating_sub(self.rows.len()) * std::mem::size_of::<LandActRow>();
        self.bytes = std::mem::size_of::<Self>()
            + path_len
            + self.head_probe.capacity()
            + self.tail_probe.capacity()
            + rows_b
            + slack_b;
    }
}

#[derive(Default)]
struct ActCloseCache {
    /// Most-recently-used at the back; bounded by `ACT_CLOSE_ROOM_CAP` and `ACT_CLOSE_MAX_BYTES`.
    /// Keyed by `(room_path, sender)` so `auto-land` and `bones` readers share one bounded cache without colliding.
    rooms: Vec<((PathBuf, &'static str), CachedActRoom)>,
    total_bytes: usize,
}

impl ActCloseCache {
    fn take(&mut self, path: &Path, sender: &'static str) -> Option<CachedActRoom> {
        let idx = self.rooms.iter().position(|((p, s), _)| p == path && *s == sender)?;
        let (_, room) = self.rooms.remove(idx);
        self.total_bytes = self.total_bytes.saturating_sub(room.bytes);
        Some(room)
    }

    fn put(&mut self, path: PathBuf, sender: &'static str, room: CachedActRoom) {
        self.take(&path, sender);
        if room.bytes > ACT_CLOSE_MAX_BYTES {
            return;
        }
        while self.rooms.len() >= ACT_CLOSE_ROOM_CAP
            || self.total_bytes.saturating_add(room.bytes) > ACT_CLOSE_MAX_BYTES
        {
            let (_, evicted) = self.rooms.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(room.bytes);
        self.rooms.push(((path, sender), room));
    }
}

fn act_close_cache() -> &'static Arc<Mutex<ActCloseCache>> {
    static CACHE: OnceLock<Arc<Mutex<ActCloseCache>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Arc::new(Mutex::new(ActCloseCache::default()))
    })
}

fn read_room_probes(file: &std::fs::File, off: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let n = off.min(ACT_CLOSE_PROBE_BYTES) as usize;
    if n == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut head = vec![0u8; n];
    file.read_exact_at(&mut head, 0)?;
    if off <= ACT_CLOSE_PROBE_BYTES {
        return Ok((head.clone(), head));
    }
    let mut tail = vec![0u8; n];
    file.read_exact_at(&mut tail, off - n as u64)?;
    Ok((head, tail))
}

fn parse_act_row(raw: &[u8], sender: &str) -> Option<LandActRow> {
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        return None;
    }
    if !raw.windows(sender.len()).any(|w| w == sender.as_bytes()) {
        return None;
    }
    let text_line = std::str::from_utf8(raw).ok()?;
    let row = serde_json::from_str::<fleetd_chat::types::ChatRow>(text_line).ok()?;
    if row.from != sender {
        return None;
    }
    let text = row.text?;
    if !text.starts_with("[ACT] ") {
        return None;
    }
    let seat = addressed(&text)?.to_owned();
    let id = row.id?;
    Some(LandActRow { id, ts: row.ts, seat, text })
}

fn sender_act_rows(store: &ChatStore, room: &str, sender: &'static str) -> Result<Vec<LandActRow>, String> {
    let resolved = store.resolve_dm_target(room).map_err(|e| e.to_string())?;
    let path = store.room_path(&resolved);
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut file = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) { // fail-open-allow: missing room file has no open [ACT] rows (matches fleetd_chat::read::open_room)
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            act_close_cache().lock().unwrap_or_else(|e| e.into_inner()).take(&path, sender);
            return Ok(Vec::new());
        }
        Err(e) => return Err(e.to_string()),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let prior = act_close_cache().lock().unwrap_or_else(|e| e.into_inner()).take(&path, sender);
    let mut cached = match prior {
        Some(c) if (c.dev, c.ino) == (meta.dev(), meta.ino()) && c.off <= meta.len() => {
            let (h, t) = read_room_probes(&file, c.off).map_err(|e| e.to_string())?;
            if h == c.head_probe && t == c.tail_probe {
                c
            } else {
                CachedActRoom { dev: meta.dev(), ino: meta.ino(), ..CachedActRoom::default() }
            }
        }
        _ => CachedActRoom { dev: meta.dev(), ino: meta.ino(), ..CachedActRoom::default() },
    };
    let mut trailing = Vec::new();
    if meta.len() > cached.off {
        let start = cached.off;
        file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
        let mut new_off = start;
        fleetd_infra::lines::Lines::new(&file, start)
            .for_each(|line| {
                let long = if line.over_long {
                    match fleetd_infra::lines::read_span(&file, line.at, line.len) {
                        Ok(bytes) => Some(bytes),
                        Err(_) => {
                            if line.terminated {
                                new_off = line.at + line.len;
                            }
                            return;
                        }
                    }
                } else {
                    None
                };
                let raw = long.as_deref().map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
                if let Some(act) = parse_act_row(raw, sender) {
                    if line.terminated {
                        cached.rows.push(act);
                    } else {
                        trailing.push(act);
                    }
                }
                if line.terminated {
                    new_off = line.at + line.len;
                }
            })
            .map_err(|e| e.to_string())?;
        if new_off != cached.off {
            let (head, tail) = read_room_probes(&file, new_off).map_err(|e| e.to_string())?;
            cached.off = new_off;
            cached.head_probe = head;
            cached.tail_probe = tail;
            cached.recompute_bytes(path.as_os_str().len());
        }
    }
    let mut out = cached.rows.clone();
    out.extend(trailing);
    act_close_cache().lock().unwrap_or_else(|e| e.into_inner()).put(path, sender, cached);
    Ok(out)
}

struct ActCloseDoor {
    chat_dir: PathBuf,
    state_root: PathBuf,
    global: PathBuf,
}

impl ActClose for ActCloseDoor {
    fn close(&self, room: &str, project: &str, lane: &str, sha: &str, by: &str) -> Result<(), String> {
        let store = ChatStore::new(&self.chat_dir, &self.state_root).with_settings_root(&self.global);
        let settings = fleetd_chat::settings::Settings::new(&self.global);
        let rows = sender_act_rows(&store, room, LAND)?;
        let (acks, ack_fault) = fleetd_chat::pending::ack_map_shared(&store, room);
        if let Some(why) = ack_fault {
            return Err(why);
        }
        let acker = fleetd_chat::ackop::Acker { store: &store, settings: &settings };
        let mark = format!("fleet land, {project}:");
        let mut failed = Vec::new();
        for row in rows {
            let Some(after_mark) = row
                .text
                .strip_prefix("[ACT] @")
                .and_then(|s| s.strip_prefix(&row.seat))
                .map(str::trim_start)
                .and_then(|s| s.strip_prefix(&mark))
            else {
                continue;
            };
            let back = after_mark.trim_start().split_once(" went out of ").is_some_and(|(out, _)| no_newer(out, lane));
            if !back && !refusal_for_lane(after_mark, lane) { continue }
            if already_acked(&store, &acks, &row.id, &row.seat) { continue }
            let args = [row.id.clone(), "done".to_owned(), "--sha".to_owned(), sha.to_owned()];
            let (_lines, notes, rc) = acker.render(&args, &row.seat, None, None);
            if rc != 0 { failed.push(format!("{}: {}", row.id, notes.join(" "))) }
        }
        if let Err(why) = self.close_cures(&store, &acker, lane, sha, by) {
            failed.push(why);
        }
        if let Err(why) = self.close_landed_refusal_notices(&store, &acker, room, project, lane, sha) {
            failed.push(why);
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }

    fn close_reads(&self, room: &str, seat: &str, sha: &str) -> Result<(), String> {
        let store = ChatStore::new(&self.chat_dir, &self.state_root).with_settings_root(&self.global);
        let settings = fleetd_chat::settings::Settings::new(&self.global);
        let rows = sender_act_rows(&store, room, LAND)?;
        let (acks, ack_fault) = fleetd_chat::pending::ack_map_shared(&store, room);
        if let Some(why) = ack_fault {
            return Err(why);
        }
        let acker = fleetd_chat::ackop::Acker { store: &store, settings: &settings };
        // The ask is addressed to this reader; match by canonical name so aliases work.
        let mine: Vec<String> = fleetd_chat::ackop::mine_names(&store, seat)
            .iter()
            .filter_map(|n| fleetd_chat::names::canonical(n))
            .collect();
        let mut failed = Vec::new();
        for row in rows {
            // The row is addressed to a seat; skip if not this reader.
            let Some(to) = addressed(&row.text) else { continue };
            let to_canon = fleetd_chat::names::canonical(to);
            let is_mine = to_canon.as_ref().is_some_and(|c| mine.iter().any(|m| m == c));
            if !is_mine { continue }
            let Some(pos) = row.text.find("fleet land read ") else { continue };
            let after = &row.text[pos + "fleet land read ".len()..];
            let Some(asked_sha) = after.split_whitespace().next() else { continue };
            let asked_sha = asked_sha.trim_end_matches(|c: char| !c.is_ascii_hexdigit());
            if asked_sha.len() < 7 { continue }
            // Prefix match: asked is prefix of reader's sha, OR reader's sha is prefix of asked.
            let matches = sha.starts_with(asked_sha) || asked_sha.starts_with(sha);
            if !matches { continue }
            if already_acked(&store, &acks, &row.id, &row.seat) { continue }
            let args = [row.id.clone(), "done".to_owned(), "--sha".to_owned(), sha.to_owned()];
            let (_lines, notes, rc) = acker.render(&args, &row.seat, None, None);
            if rc != 0 { failed.push(format!("{}: {}", row.id, notes.join(" "))) }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }

    /// `green` is one look at the project's log: when each test that is red there began, and when each last answered
    /// green. A test in neither, or a log that could not be read, is no green: nothing ends then.
    fn close_reds(&self, room: &str, project: &str, green: &GreenHeads) -> Result<(), String> {
        let store = ChatStore::new(&self.chat_dir, &self.state_root).with_settings_root(&self.global);
        let settings = fleetd_chat::settings::Settings::new(&self.global);
        let rows = sender_act_rows(&store, room, LAND)?;
        let (acks, ack_fault) = fleetd_chat::pending::ack_map_shared(&store, room);
        if let Some(why) = ack_fault {
            return Err(why);
        }
        let acker = fleetd_chat::ackop::Acker { store: &store, settings: &settings };
        let mut failed = Vec::new();
        for row in rows {
            let Some((test, asked)) = red_asked(&row.text, &row.ts) else { continue };
            if !row.text.contains(&format!("fleet land, {project}:")) {
                continue;
            }
            // Red now is red, also with a green since: a hunt answers green on the commits before the guilty one.
            if green.red.iter().any(|(named, _)| named == test) {
                continue;
            }
            let Some((_, greened)) = green.green.iter().find(|(named, _)| named == test) else { continue };
            if *greened < asked {
                continue;
            }
            if already_acked(&store, &acks, &row.id, &row.seat) {
                continue;
            }
            let args = [row.id.clone(), "done".to_owned()];
            let (_lines, notes, rc) = acker.render(&args, &row.seat, Some("main is green again"), None);
            if rc != 0 { failed.push(format!("{}: {}", row.id, notes.join(" "))) }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }
}

fn red_asked<'a>(text: &'a str, ts: &str) -> Option<(&'a str, u64)> {
    let (test, _) = text.split_once(" makes the test ")?.1.split_once(" red and is still on ")?;
    let test = test.trim();
    let asked = fleetd_infra::time::parse_ts_epoch(ts)? as u64;
    (!test.is_empty()).then_some((test, asked))
}

impl ActCloseDoor {
    fn close_cures(&self, store: &ChatStore, acker: &fleetd_chat::ackop::Acker<'_>, lane: &str, sha: &str, by: &str) -> Result<(), String> {
        if by.is_empty() {
            return Ok(());
        }
        let Ok(dm) = store.resolve_dm_target(&dm_room(by)) else { return Ok(()) };
        let rows = sender_act_rows(store, &dm, BONES)?;
        let (acks, ack_fault) = fleetd_chat::pending::ack_map_shared(store, &dm);
        if let Some(why) = ack_fault {
            return Err(why);
        }
        let mut failed = Vec::new();
        for row in rows {
            let red_on = row.text.split_once("cure-a-red: ").and_then(|(_, t)| t.split_once("your red on ")).and_then(|(_, t)| t.split_once(" at "));
            let ours = red_on.is_some_and(|(on, _)| no_newer(on.strip_prefix("main: went out: ").unwrap_or(on), lane));
            if !ours || already_acked(store, &acks, &row.id, &row.seat) { continue }
            let args = [row.id.clone(), "done".to_owned(), "--sha".to_owned(), sha.to_owned()];
            let (_lines, notes, rc) = acker.render(&args, &row.seat, None, None);
            if rc != 0 { failed.push(format!("{}: {}", row.id, notes.join(" "))) }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }

    fn close_landed_refusal_notices(
        &self,
        store: &ChatStore,
        acker: &fleetd_chat::ackop::Acker<'_>,
        room: &str,
        project: &str,
        lane: &str,
        sha: &str,
    ) -> Result<(), String> {
        if project.is_empty() || lane.is_empty() {
            return Ok(());
        }
        let granter = fleetd_seats::duty::project_lead(&self.global, project)
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
            .or_else(|| read_integrator_seat(&self.global));
        let Some(granter) = granter else { return Ok(()) };
        let dm = match store.resolve_dm_target(&dm_room(&granter)) {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
        let rows = sender_act_rows(store, &dm, BONES)?;
        if rows.is_empty() {
            return Ok(());
        }
        let (acks, ack_fault) = fleetd_chat::pending::ack_map_shared(store, &dm);
        if let Some(why) = ack_fault {
            return Err(why);
        }
        let team_tag = format!("(team:{project})");
        let lane_tag = format!("(lane: {lane})");
        let mut candidates: Vec<(LandActRow, String, bool)> = Vec::new();
        for row in rows {
            if !row.seat.eq_ignore_ascii_case(&granter) || already_acked(store, &acks, &row.id, &row.seat) {
                continue;
            }
            let Some(after) = row
                .text
                .strip_prefix("[ACT] @")
                .and_then(|s| s.strip_prefix(&row.seat))
                .map(str::trim_start)
            else {
                continue;
            };
            let Some((refused_seat, rest)) = parse_refusal_notice_body(after) else {
                continue;
            };
            if !has_team_tag(rest, &team_tag) {
                continue;
            }
            let lane_direct = rest.contains(&lane_tag);
            let refused_seat = refused_seat.to_owned();
            candidates.push((row, refused_seat, lane_direct));
        }
        if candidates.is_empty() {
            return Ok(());
        }
        let room_rows = if candidates.iter().any(|(_, _, direct)| !direct) {
            fleetd_chat::read::read_room_all(store, room).unwrap_or_default()
        } else {
            Vec::new()
        };
        let short = &sha[..sha.len().min(12)];
        let why = format!("change {lane} landed at {short}");
        let mut failed = Vec::new();
        for (row, refused_seat, lane_direct) in candidates {
            let matched = lane_direct
                || room_rows.iter().any(|r| {
                    r.from.eq_ignore_ascii_case(&refused_seat)
                        && r.text.as_deref().is_some_and(|txt| text_mentions_lane(txt, lane))
                });
            if !matched {
                continue;
            }
            let args = [row.id.clone(), "done".to_owned()];
            let (_lines, notes, rc) = acker.render(&args, &row.seat, Some(&why), None);
            if rc != 0 {
                failed.push(format!("{}: {}", row.id, notes.join(" ")));
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }
}

fn read_integrator_seat(global: &Path) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(&global.join("settings.json")).ok()?;
    let doc: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("seats.integrator_seat")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_refusal_notice_body(after_recipient: &str) -> Option<(&str, &str)> {
    let (seat, rest) = after_recipient.split_once(" was refused on ")?;
    let seat = seat.trim();
    (!seat.is_empty() && !seat.contains(char::is_whitespace)).then_some((seat, rest))
}

fn has_team_tag(rest: &str, team_tag: &str) -> bool {
    rest.match_indices(team_tag).any(|(idx, _)| {
        let after = &rest[idx + team_tag.len()..];
        after.is_empty() || after.starts_with([' ', '\n', '\r'])
    })
}

fn text_mentions_lane(text: &str, lane: &str) -> bool {
    text.split_whitespace().any(|tok| {
        let clean = tok.trim_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | ')' | '(' | '`' | '"' | '\''));
        clean == lane
    })
}

pub(crate) type CloseRefusals = Arc<dyn Fn(&str, &str, &str, &str) -> Result<(), String> + Send + Sync>;

pub(crate) fn refusal_notice_close(chat_dir: &Path, state_root: &Path, global: &Path) -> CloseRefusals {
    let (chat_dir, state_root, global) = (chat_dir.to_path_buf(), state_root.to_path_buf(), global.to_path_buf());
    Arc::new(move |granter: &str, caller: &str, said_at: &str, why: &str| {
        if granter.is_empty() || caller.is_empty() {
            return Ok(());
        }
        let store = ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
        let settings = fleetd_chat::settings::Settings::new(&global);
        let resolved = match store.resolve_dm_target(&dm_room(granter)) {
            Ok(r) => r,
            Err(_) => return Ok(()),
        };
        let rows = sender_act_rows(&store, &resolved, BONES)?;
        if rows.is_empty() {
            return Ok(());
        }
        let (acks, ack_fault) = fleetd_chat::pending::ack_map_shared(&store, &resolved);
        if let Some(fault) = ack_fault {
            return Err(fault);
        }
        let acker = fleetd_chat::ackop::Acker { store: &store, settings: &settings };
        let mut failed = Vec::new();
        for row in rows {
            if !row.seat.eq_ignore_ascii_case(granter) || row.ts.as_str() > said_at || already_acked(&store, &acks, &row.id, &row.seat) {
                continue;
            }
            let Some(after) = row
                .text
                .strip_prefix("[ACT] @")
                .and_then(|s| s.strip_prefix(&row.seat))
                .map(str::trim_start)
            else {
                continue;
            };
            if !parse_refusal_notice_body(after).is_some_and(|(refused, _)| refused.eq_ignore_ascii_case(caller)) {
                continue;
            }
            let args = [row.id.clone(), "done".to_owned()];
            let (_lines, notes, rc) = acker.render(&args, &row.seat, Some(why), None);
            if rc != 0 {
                failed.push(format!("{}: {}", row.id, notes.join(" ")));
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    })
}

/// The seat an `[ACT] @seat ...` row is for.
fn addressed(text: &str) -> Option<&str> {
    text.strip_prefix("[ACT] @")?.split_whitespace().next().filter(|s| !s.is_empty())
}

/// Whether the body after `fleet land, <project>:` is a refusal row whose subject lane is `lane`:
/// `not landed: <lane> (<tip>): ...` (`words::say` / `words::say_replaced`). Never matches another
/// lane's conflict tail `(changed there by <lane>)`, lookalike names (`lane~2`), or TakenOut/Hunted alerts.
fn refusal_for_lane(after_mark: &str, lane: &str) -> bool {
    if lane.is_empty() { return false }
    let Some(rest) = after_mark.trim_start().strip_prefix("not landed: ") else { return false };
    rest.strip_prefix(lane).is_some_and(|tail| tail.starts_with(" ("))
}

/// Whether `asked` names the landed lane at this landing or an earlier one of it (`lane`, `lane~2`, ...).
fn no_newer(asked: &str, landed: &str) -> bool {
    let parts = |id: &str| id.split_once('~').map_or((id.to_owned(), 1), |(lane, n)| (lane.to_owned(), n.parse::<u64>().unwrap_or(u64::MAX)));
    let (a, l) = (parts(asked), parts(landed));
    !l.0.is_empty() && a.0 == l.0 && a.1 <= l.1
}

/// Whether `seat` (or any of its recut/rename aliases) has already recorded an ack on `id`.
fn already_acked(store: &ChatStore, acks: &fleetd_chat::pending::AckMap, id: &str, seat: &str) -> bool {
    let Some(toks) = acks.get(id) else { return false };
    fleetd_chat::ackop::mine_names(store, seat)
        .iter()
        .any(|n| fleetd_chat::names::canonical(n).as_deref().is_some_and(|c| toks.contains_str(c)))
}

pub fn mood_ask_close(chat_dir: &Path, state_root: &Path, global: &Path) -> fleetd_seats::moodsub::CloseMoodAsk {
    let (chat_dir, state_root, global) = (chat_dir.to_path_buf(), state_root.to_path_buf(), global.to_path_buf());
    Arc::new(move |recipient: &str, seat: &str, why: &str| {
        let store = ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
        let settings = fleetd_chat::settings::Settings::new(&global);
        let room = dm_room(recipient);
        let resolved = store.resolve_dm_target(&room).map_err(|e| e.to_string())?;
        let rows = sender_act_rows(&store, &resolved, BONES)?;
        if rows.is_empty() {
            return Ok(());
        }
        let (acks, ack_fault) = fleetd_chat::pending::ack_map_shared(&store, &resolved);
        if let Some(fault) = ack_fault {
            return Err(fault);
        }
        let acker = fleetd_chat::ackop::Acker { store: &store, settings: &settings };
        let mut failed = Vec::new();
        for row in rows {
            if !row.seat.eq_ignore_ascii_case(recipient) {
                continue;
            }
            let Some(after_recipient) = row
                .text
                .strip_prefix("[ACT] @")
                .and_then(|s| s.strip_prefix(&row.seat))
            else {
                continue;
            };
            if !is_mood_ask_reminder(after_recipient, seat) {
                continue;
            }
            if already_acked(&store, &acks, &row.id, &row.seat) {
                continue;
            }
            let args = [row.id.clone(), "done".to_owned()];
            let (_lines, notes, rc) = acker.render(&args, &row.seat, Some(why), None);
            if rc != 0 {
                failed.push(format!("{}: {}", row.id, notes.join(" ")));
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    })
}

/// Whether the body after `[ACT] @<recipient>` is a `moodsub` unanswered-ask reminder for `@<seat>` (either the
/// per-occasion obligation tell or the daily ask row). Never matches `mood-low`, `mood-blocker`, `mood-pain`, breach
/// notices, or a prefix-lookalike seat name (`@a1` vs `@a10`).
fn is_mood_ask_reminder(after_recipient: &str, seat: &str) -> bool {
    if seat.is_empty() {
        return false;
    }
    let Some(rest) = after_recipient.trim_start().strip_prefix("seat mood: @") else {
        return false;
    };
    let Some((named, tail)) = rest.split_once(' ') else {
        return false;
    };
    if !named.eq_ignore_ascii_case(seat) {
        return false;
    }
    tail.starts_with("is live but its mood check-in is stale") || tail.starts_with("asked ")
}

pub fn liveseen_close(chat_dir: &Path, state_root: &Path, global: &Path) -> fleetd_tasks::resident::liveseen::CloseAsks {
    bones_asks_close(chat_dir, state_root, global, |after| after.starts_with(fleetd_tasks::resident::liveseen::ASK_WORDS))
}

pub fn notwhole_close(chat_dir: &Path, state_root: &Path, global: &Path) -> fleetd_tasks::resident::liveseen::CloseAsks {
    // EXACTLY the not-whole opener (`notwhole::ASK_WORDS`): "your row" alone also opens liveseen's
    // "your rows are live at ", and an ask of the wrong pass acked done is a live check never answered.
    bones_asks_close(chat_dir, state_root, global, |after| after.starts_with(fleetd_tasks::resident::notwhole::ASK_WORDS))
}

pub fn seatdots_close(chat_dir: &Path, state_root: &Path, global: &Path) -> fleetd_seats::seatdots::CloseAsks {
    bones_asks_close(chat_dir, state_root, global, fleetd_seats::seatdots::stuck_page)
}

/// What duty 14 knows of the seats it gives a red of main to, and of their rows: an ack by the seat is its word that it has it.
pub fn main_reds(chat_dir: &Path, state_root: &Path, global: &Path, keeper: fleetd_actuators::resident::Keeper, away: fleetd_bones::holder::Away) -> fleetd_actuators::cure_up::Desk {
    let ours = |after: &str| after.starts_with(fleetd_actuators::cure_up::OPENS);
    let marked = |mark: &str| format!("{}{mark}:", fleetd_actuators::cure_up::OPENS);
    let close = bones_asks_close(chat_dir, state_root, global, ours);
    let (chat_dir, state_root, global) = (chat_dir.to_path_buf(), state_root.to_path_buf(), global.to_path_buf());
    fleetd_actuators::cure_up::Desk {
        keeper,
        away,
        said: Arc::new(move |seat: &str, mark: &str| {
            let store = ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
            let room = store.resolve_dm_target(&dm_room(seat)).map_err(|e| e.to_string())?;
            let (acks, fault) = fleetd_chat::pending::ack_map_shared(&store, &room);
            if let Some(fault) = fault {
                return Err(fault);
            }
            let ids: Vec<String> = sender_act_rows(&store, &room, BONES)?.into_iter().filter(|row| row.seat.eq_ignore_ascii_case(seat) && row.text.contains(&marked(mark)) && already_acked(&store, &acks, &row.id, seat)).map(|row| row.id).collect();
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let (acts, fault) = fleetd_chat::pending::ack_acts(&store, &room);
            if let Some(fault) = fault {
                return Err(fault);
            }
            let mine = fleetd_chat::ackop::mine_names(&store, seat);
            let word = |act: &fleetd_chat::render::Row, key: &str| act.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
            let his = |act: &&fleetd_chat::render::Row| mine.iter().any(|n| fleetd_chat::names::recipient_matches(n, &word(act, "from"))) && fleetd_chat::render::ack_ids(act).iter().any(|id| ids.contains(id));
            let said: Vec<String> = acts.iter().filter(his).map(|act| word(act, "text")).collect();
            Ok(if said.is_empty() { vec![String::new()] } else { said })
        }),
        close: Arc::new(move |seat: &str, mark: &str, why: &str| close(seat, &|text: &str, _: &str| text.contains(&marked(mark)).then(|| why.to_owned()))),
    }
}

/// The one door a pass's own `[ACT]` asks close through: each open ask in `seat`'s DM from [`BONES`] whose words after
/// `[ACT] @<seat> ` `opens` says are its own, that `over` says is over, is acked done with its why through fleetd-chat's
/// own ack op — in-process, never a spawned program, never over an ack `seat` or an alias already wrote, and never
/// touching another sender's or another pass's words.
fn bones_asks_close(chat_dir: &Path, state_root: &Path, global: &Path, opens: fn(&str) -> bool) -> fleetd_tasks::resident::liveseen::CloseAsks {
    let (chat_dir, state_root, global) = (chat_dir.to_path_buf(), state_root.to_path_buf(), global.to_path_buf());
    Arc::new(move |author: &str, over: &fleetd_tasks::resident::liveseen::Over<'_>| {
        let store = ChatStore::new(&chat_dir, &state_root).with_settings_root(&global);
        let settings = fleetd_chat::settings::Settings::new(&global);
        let room = store.resolve_dm_target(&dm_room(author)).map_err(|e| e.to_string())?;
        let rows = sender_act_rows(&store, &room, BONES)?;
        if rows.is_empty() {
            return Ok(());
        }
        let (acks, ack_fault) = fleetd_chat::pending::ack_map_shared(&store, &room);
        if let Some(fault) = ack_fault {
            return Err(fault);
        }
        let acker = fleetd_chat::ackop::Acker { store: &store, settings: &settings };
        let mut failed = Vec::new();
        for row in rows {
            let ours = row.seat.eq_ignore_ascii_case(author)
                && row.text.strip_prefix("[ACT] @").and_then(|s| s.strip_prefix(&row.seat)).is_some_and(|s| opens(s.trim_start()));
            if !ours || already_acked(&store, &acks, &row.id, &row.seat) {
                continue;
            }
            let Some(why) = over(&row.text, &row.ts) else { continue };
            let args = [row.id.clone(), "done".to_owned()];
            let (_lines, notes, rc) = acker.render(&args, &row.seat, Some(&why), None);
            if rc != 0 {
                failed.push(format!("{}: {}", row.id, notes.join(" ")));
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    })
}

/// Duty 5's wake over the same store, from the `bones` sender.
pub fn bones(chat_dir: &Path, state_root: &Path) -> fleetd_bones::bnw::Tell {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: BONES };
    Arc::new(move |to: &str, text: &str, key: &str| door.post(to, text, Some(key)))
}

pub fn bones_room(chat_dir: &Path, state_root: &Path) -> fleetd_seats::duty::RoomNotice {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: BONES };
    Arc::new(move |room: &str, text: &str, key: &str| door.post_room(room, text, Some(key)))
}

/// The commit names the author at landing. Keep that evidence and the obligation id intact,
/// but resolve the inbox on each attempt, before sealing the ask for exactly that recipient.
pub(super) fn readiness_page(chat_dir: &Path, state_root: &Path, seats: Arc<fleetd_seats::SeatsDuty>) -> fleetd_bones::bnw::Tell {
    let chat = chat_dir.to_path_buf();
    let state = state_root.to_path_buf();
    Arc::new(move |author, body, id| {
        let current = seats.current_name_of()(author).transpose().map_err(|(_, why)| why)?;
        let to = current.as_deref().unwrap_or(author);
        let text = fleetd_release::releaselag::render_page(id, to, body);
        release_page(&chat, &state, to, &text, id)
    })
}

/// The two release clocks share the keeper lag sender but require an acknowledged-inbox page. A reused key stays a refusal
/// here: the row that holds it can be a plain one, which no inbox keeps until it is acknowledged.
pub fn release_page(chat_dir: &Path, state_root: &Path, to: &str, text: &str, key: &str) -> Result<(), String> {
    let store = ChatStore::new(chat_dir, state_root);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| format!("the machine key does not read: {e}"))?;
    fleetd_chat::post::machine_page(&store, BONES, to, text, key, seed.as_ref()).map(|_| ()).map_err(|e| e.to_string())
}

/// Duty 10's account switch rows over the same store, from the `autoswitch` sender.
pub fn autoswitch(chat_dir: &Path, state_root: &Path) -> Say {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: AUTOSWITCH };
    Arc::new(move |room: &str, text: &str, dm: Option<&str>, key: Option<&str>| match dm {
        Some(to) => door.post(to, text, key),
        None => door.post_room(room, text, key),
    })
}

/// Duty 10's Codex reset notices over the same store, from the `proxywatch` sender.
pub fn proxywatch_post(chat_dir: &Path, state_root: &Path) -> fleetd_planner::NoticePost {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: "proxywatch" };
    Arc::new(move |room: &str, text: &str, key: &str| door.post_room(room, text, Some(key)))
}

/// Duty 6's friction autopilot room notices over the same store, from the `seat-events` sender.
pub fn friction_post(chat_dir: &Path, state_root: &Path) -> fleetd_hooks::friction::RoomPoster {
    let door = MachineTell { store: ChatStore::new(chat_dir, state_root), sender: SEAT_EVENTS };
    Arc::new(move |room: &str, text: &str, key: &str| door.post_room(room, text, Some(key)))
}

impl RoomPost for MachineTell {
    fn post(&self, room: &str, text: &str, key: &str) -> Result<(), String> {
        self.post_room(room, text, Some(key))
    }

    fn post_dm(&self, seat: &str, text: &str, key: &str) -> Result<(), String> {
        let lane = self.store.resolve_dm_target(&dm_room(seat)).map_err(|e| e.to_string())?;
        self.post_room(&lane, text, Some(key))
    }

    fn post_at(&self, room: &str, text: &str, key: &str, ts: &str) -> Result<(), String> {
        let seed = fleetd_chat::agreement::load_machine_seed(&self.store).map_err(|e| format!("the machine key does not read: {e}"))?;
        let mut opts = fleetd_chat::post::PostOptions { row_key: Some(key.to_owned()), ts_override: Some(ts.to_owned()), sign_seed: seed, ..Default::default() };
        opts.origin = Some("fleetd".into());
        told(fleetd_chat::post::post(&self.store, room, self.sender, text, &opts))
    }

    fn helper_line(&self, seat: &str, helper: &str, key: &str, line: Option<&str>) -> Result<bool, String> {
        fleetd_chat::boundary::helper_line(&self.store, seat, helper, key, line).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn owner_wait_reopening_the_store_delivers_one_row_per_due() {
        use fleetd_chat::store::{dm_room, ChatStore};
        use fleetd_tasks::resident::ownerwait::{Late, LeadOf, pass};
        let root = std::env::temp_dir().join(format!("owner-wait-{}", std::process::id()));
        let chat = root.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(chat.join(".roster.json"), r#"{"project-lead":{}}"#).unwrap();
        let lead: LeadOf = std::sync::Arc::new(|_| Ok("project-lead".into()));
        let page = |due, title: &str| {
            let row = Late { id: "task/42".into(), project: "demo".into(), title: title.into(), due };
            // Rebuild both the pass's memory and its chat handle on every delivery.
            pass(&[row], "Quinn", &mut Default::default(), &lead, &super::bones(&chat, &root)).unwrap();
        };
        let count = || fleetd_chat::read::read_room_all(&ChatStore::new(&chat, &root), &dm_room("project-lead")).unwrap().len();
        page(100.0, "choose");
        page(100.0, "choose");
        page(100.0, "edited title");
        assert_eq!(count(), 1);
        page(200.0, "edited title");
        assert_eq!(count(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readiness_retries_the_same_obligation_at_the_authors_current_inbox() {
        use fleetd_chat::store::{dm_room, ChatStore};
        use std::fs;
        let root = std::env::temp_dir().join(format!("readiness-author-{}", std::process::id()));
        let state = root.join(".state");
        let chat = state.join("chat");
        fs::create_dir_all(&chat).unwrap();
        let seats = std::sync::Arc::new(fleetd_seats::SeatsDuty::new(&root, &state, Some(chat.clone())));
        let page = super::readiness_page(&chat, &state, seats);
        let store = ChatStore::new(&chat, &state);
        let key = "ready-not-live/example";
        let send = || page("old-author", "switch still off", key);
        fs::write(chat.join(".roster.json"), r#"{"new-author":{}}"#).unwrap();
        assert!(send().unwrap_err().contains("recipient UNKNOWN"));
        fs::write(state.join("actors.json"), r#"{"by_name":{"old-author":"a","new-author":"a"},"actors":{"a":{"canonical_name":"new-author"}}}"#).unwrap();
        fs::write(chat.join(".roster.json"), r#"{"another":{}}"#).unwrap();
        assert!(send().unwrap_err().contains("recipient UNKNOWN"));
        fs::write(chat.join(".roster.json"), r#"{"new-author":{}}"#).unwrap();
        send().unwrap();
        send().unwrap();
        page("new-author", "switch still off", key).unwrap();
        assert!(!store.room_path(&dm_room("old-author")).exists());
        let rows = fleetd_chat::read::read_room_all(&store, &dm_room("new-author")).unwrap();
        assert_eq!(rows.len(), 1);
        let row = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(row["dm"], "new-author");
        assert_eq!(row["text"], fleetd_release::releaselag::render_page(key, "new-author", "switch still off"));
        fs::remove_dir_all(root).unwrap();
    }

    /// Driven through the bones DM door over a real store: the duty already told is told, the next one still goes out,
    /// and a store that takes no row is still a failure. The store itself goes on refusing other words under a written
    /// key.
    #[test]
    fn a_key_already_said_with_other_words_is_told_and_the_next_still_goes_out() {
        use fleetd_chat::store::{dm_room, ChatStore};
        let root = std::env::temp_dir().join(format!("g5-landtell-reused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state) = (root.join("chat"), root.join("state"));
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let tell = super::bones(&chat, &state);
        assert_eq!(tell("seat-a", "P1, no first commit", "bones/one"), Ok(()));
        assert_eq!(tell("seat-a", "P2, no first commit", "bones/one"), Ok(()));
        assert_eq!(tell("seat-a", "late", "bones/two"), Ok(()));
        let store = ChatStore::new(&chat, &state);
        let said: Vec<_> = fleetd_chat::read::read_room_all(&store, &dm_room("seat-a")).unwrap().into_iter().map(|r| r.text).collect();
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(format!("{said:?}").contains("P1") && !format!("{said:?}").contains("P2"), "the first words stand: {said:?}");
        let other = fleetd_chat::post::machine_row(&store, &dm_room("seat-a"), super::BONES, "other words", None, Some("bones/one"));
        assert!(matches!(other, Err(fleetd_chat::error::ChatError::KeyReused(_))), "{other:?}");
        std::fs::remove_dir_all(&chat).unwrap();
        std::fs::write(&chat, "not a directory").unwrap();
        tell("seat-a", "late", "bones/three").expect_err("a store that takes no row told nobody");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_bones_room_door_posts_into_the_room_it_is_given() {
        use fleetd_chat::store::{dm_room, ChatStore};
        let root = std::env::temp_dir().join(format!("g5-landtell-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state) = (root.join("chat"), root.join("state"));
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let post = super::bones_room(&chat, &state);
        let key = "boot/lead-failed/boot-one/proj-lead";
        assert_eq!(post("proj-alpha", "[fleet boot] @proj-lead: could not start", key), Ok(()));
        assert_eq!(post("proj-alpha", "[fleet boot] @proj-lead: could not start", key), Ok(()), "the same key and words answer the row on disk");
        let store = ChatStore::new(&chat, &state);
        let room = std::fs::read_to_string(store.room_path("proj-alpha")).unwrap_or_default();
        assert!(room.contains("could not start"), "the row is in the project room: {room:?}");
        let inbox = std::fs::read_to_string(store.room_path(&dm_room("proj-alpha"))).unwrap_or_default();
        assert!(inbox.is_empty(), "nothing was written into a like-named seat's inbox: {inbox:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn act_close_scans_room_incrementally_across_landings() {
        use fleetd_chat::store::ChatStore;
        use std::io::Write as _;

        let root = std::env::temp_dir().join(format!("g5-landtell-actclose-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state) = (root.join("chat"), root.join("state"));
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(chat.join(".roster.json"), r#"{"seat-a":{}}"#).unwrap();

        let store = ChatStore::new(&chat, &state).with_settings_root(&root);
        let room_path = store.room_path("work-room");
        let pad = "x".repeat(1200);
        let append_act = |path: &std::path::Path, id: &str, lane: &str| {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
            let row = serde_json::json!({
                "id": id,
                "ts": "2026-12-23T12:00:00Z",
                "from": super::LAND,
                "text": format!("[ACT] @seat-a fleet land, demo: not landed: {lane} (11111111): conflict"),
            });
            writeln!(f, "{row}").unwrap();
        };

        {
            let mut f = std::fs::File::create(&room_path).unwrap();
            for i in 0..2500u64 {
                let row = serde_json::json!({
                    "id": format!("msg{i:05}"),
                    "ts": "2026-12-23T11:00:00Z",
                    "from": "seat-a",
                    "text": format!("chatter {i} {pad}"),
                });
                writeln!(f, "{row}").unwrap();
            }
        }
        append_act(&room_path, "act00001", "lane/alpha");
        let file_len = std::fs::metadata(&room_path).unwrap().len();
        assert!(file_len > 3_000_000, "fixture too small: {file_len}");

        let door = super::act_close(&chat, &state, &root);
        door.close("work-room", "demo", "lane/alpha", "1111111111111111111111111111111111111111", "")
            .expect("cold close");

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 1..=3 {
            door.close("work-room", "demo", &format!("lane/unrelated-{i}"), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "")
                .expect("warm unrelated close");
        }
        append_act(&room_path, "act00002", "lane/beta");
        door.close("work-room", "demo", "lane/beta", "2222222222222222222222222222222222222222", "")
            .expect("warm appended close");
        door.close("work-room", "demo", "lane/unrelated-4", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "")
            .expect("warm post-append close");
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);

        assert!(
            warm_rchar < 512 * 1024,
            "5 warm ActCloseDoor::close calls over {file_len}-byte room read {warm_rchar} B (must be < 512 KiB)"
        );

        let ack_log = std::fs::read_to_string(store.ack_path("work-room")).unwrap_or_default();
        assert!(ack_log.contains("act00001"), "cold ACT row acked: {ack_log}");
        assert!(ack_log.contains("act00002"), "appended ACT row acked: {ack_log}");

        // Rewrite/truncation must drop stale cached ACT rows and see the new file cleanly.
        std::fs::write(&room_path, "").unwrap();
        append_act(&room_path, "act00003", "lane/gamma");
        door.close("work-room", "demo", "lane/gamma", "3333333333333333333333333333333333333333", "")
            .expect("post-truncate close");
        let ack_after = std::fs::read_to_string(store.ack_path("work-room")).unwrap_or_default();
        assert!(ack_after.contains("act00003"), "post-truncate ACT row acked: {ack_after}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn act_close_only_acks_open_refusals_for_the_landed_lane() {
        use crate::landtell::GreenHeads;
        use fleetd_chat::store::ChatStore;
        let root = std::env::temp_dir().join(format!("g5-landtell-actclose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state, global) = (root.join("chat"), root.join("state"), root.join("global"));
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        fleetd_chat::machinekey::ensure(&state).unwrap();
        std::fs::write(chat.join(".roster.json"), r#"{"ann":{},"bob":{}}"#).unwrap();

        let room = "shop-room";
        let poster = super::room_post(&chat, &state);
        let post = |key: &str, text: &str| poster.post(room, text, key).unwrap();

        post("k-conflict-b", "[ACT] @bob fleet land, shop: not landed: lane/b (11111111): it conflicts with main in a.rs (changed there by lane/a)\nnext: merge main into the branch, commit, and enter again");
        post("k-taken-out", "[ACT] @ann fleet land, shop: lane/a went out of main by 22222222: dee: it is slow. Next: commit the cure on THE SAME branch lane/a and enter it: the door then brings the whole change back with it.");
        post("k-taken-out-test", "[ACT] @ann fleet land, shop: lane/a went out of main by 22222223: the test t/slow is red with it in job_1 on box-a and job_2 on box-b; green without it in job_3 on box-c. Next: commit the cure on THE SAME branch lane/a and enter it: the door then brings the whole change back with it.");
        let post_at = |key: &str, ts: &str, text: &str| poster.post_at(room, text, key, ts).unwrap();
        post_at("land-told/shop/41-1798466110445-a1b2c3d4", "2026-12-28T05:44:00Z", "[ACT] @ann fleet land, shop: lane/a makes the test t/slow red and is still on main. Next: enter its cure, or fleet land undo lane/a WHY");
        // The same ask of another project in this same room, and one of this project whose red stands: both keep theirs.
        post_at("land-told/other/41-1798466110445-b2c3d4e5", "2026-12-28T05:44:00Z", "[ACT] @ann fleet land, other: lane/z makes the test t/slow red and is still on main. Next: enter its cure, or fleet land undo lane/z WHY");
        post_at("land-told/shop/52-1798466110999-c3d4e5f6", "2026-12-28T05:48:00Z", "[ACT] @ann fleet land, shop: lane/b makes the test t/fast red and is still on main. Next: enter its cure, or fleet land undo lane/b WHY");
        post("k-pre-blocked", "[ACT] @ann fleet land, shop: not landed: lane/a (33333333): the type check is red when merged onto main at aaaaaaaa; its own words are in box-a job job_1\nnext: read box-a job job_1, cure it, commit, and enter again");
        post("k-pre-done", "[ACT] @ann fleet land, shop: not landed: lane/a (44444444): the check behind main is red when merged onto main at aaaaaaaa; its own words are in box-a job job_2\nnext: read box-a job job_2, cure it, commit, and enter again");
        post("k-tilde", "[ACT] @ann fleet land, shop: not landed: lane/a~2 (55555555): its failure would be silent or permanent (guard)\nnext: read it first");
        post("k-open-refusal", "[ACT] @ann fleet land, shop: not landed: lane/a (66666666): its failure would be silent or permanent (guard)\nnext: a seat of another family reads it");
        post("k-open-red-refusal", "[ACT] @ann fleet land, shop: not landed: lane/a (88888888): the type check is red when merged onto main at bbbbbbbb; its own words are in box-a job job_3\nnext: read box-a job job_3, cure it, commit, and enter again");
        post("k-open-replaced", "[ACT] @ann fleet land, shop: not landed: lane/a (77777777): a newer commit of this branch is handed in, and this one goes in no more");

        let dm = super::bones(&chat, &state);
        dm("ann", "[ACT] @ann cure-a-red: git apply /p cures your red on lane/a at 111111111111 (t): a patch", "cure-a").unwrap();
        dm("ann", "[ACT] @ann cure-a-red: git apply /p cures your red on lane/ab at 111111111111 (t): a patch", "cure-ab").unwrap();

        let store = ChatStore::new(&chat, &state).with_settings_root(&global);
        let cures = fleetd_chat::read::read_room_all(&store, &fleetd_chat::store::dm_room("ann")).unwrap();
        let cure_of = |needle: &str| cures.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains(needle))).and_then(|r| r.id.clone()).unwrap();
        let (cure, cure_other) = (cure_of("lane/a at"), cure_of("lane/ab at"));
        let rows = fleetd_chat::read::read_room_all(&store, room).unwrap();
        let id_of = |needle: &str| -> String {
            rows.iter()
                .find(|r| r.text.as_deref().is_some_and(|t| t.contains(needle)))
                .and_then(|r| r.id.clone())
                .unwrap_or_else(|| panic!("missing row containing {needle}"))
        };
        let conflict_b = id_of("(11111111)");
        let taken_out = id_of("went out of main by 22222222");
        let taken_out_test = id_of("went out of main by 22222223");
        let hunted = id_of("makes the test t/slow red");
        let hunted_other = id_of("fleet land, other: lane/z makes the test");
        let hunted_standing = id_of("makes the test t/fast red");
        let pre_blocked = id_of("(33333333)");
        let pre_done = id_of("(44444444)");
        let tilde = id_of("(55555555)");
        let open_refusal = id_of("(66666666)");
        let open_red_refusal = id_of("(88888888)");
        let open_replaced = id_of("(77777777)");

        let settings = fleetd_chat::settings::Settings::new(&global);
        let acker = fleetd_chat::ackop::Acker { store: &store, settings: &settings };
        let (_, notes, rc) = acker.render(
            &[pre_blocked.clone(), "blocked".into()],
            "ann",
            Some("waiting on rebase"),
            None,
        );
        assert_eq!(rc, 0, "pre-ack blocked failed: {notes:?}");
        let (_, notes, rc) = acker.render(
            &[pre_done.clone(), "done".into(), "--task".into(), "task/99".into()],
            "ann",
            None,
            None,
        );
        assert_eq!(rc, 0, "pre-ack done --task failed: {notes:?}");

        let door = super::act_close(&chat, &state, &global);
        let sha1 = "abcdef1234567890";
        door.close(room, "shop", "lane/a", sha1, "ann").unwrap();

        let (mut acts, fault) = fleetd_chat::pending::ack_acts(&store, room);
        assert!(fault.is_none(), "unexpected ack fault: {fault:?}");
        acts.extend(fleetd_chat::pending::ack_acts(&store, &fleetd_chat::store::dm_room("ann")).0);
        let acks_for = |rid: &str| -> Vec<&serde_json::Map<String, serde_json::Value>> {
            acts.iter().filter(|a| a.get("ack").and_then(|v| v.as_str()) == Some(rid)).collect()
        };

        assert!(acks_for(&conflict_b).is_empty(), "conflict refusal for lane/b naming (changed there by lane/a) must NOT be acked: {:?}", acks_for(&conflict_b));
        assert_eq!((acks_for(&taken_out).len(), acks_for(&taken_out_test).len()), (1, 1), "lane/a is on main again: its take-out asks end");
        assert_eq!((acks_for(&cure).len(), acks_for(&cure_other).len()), (1, 0), "cure-a-red's ask about the landed lane ends, another lane's stays");
        assert!(acks_for(&hunted).is_empty(), "Hunted alert for lane/a must NOT be acked: {:?}", acks_for(&hunted));
        assert!(acks_for(&tilde).is_empty(), "lane/a~2 refusal must NOT be acked when lane/a lands: {:?}", acks_for(&tilde));

        let blocked_acks = acks_for(&pre_blocked);
        assert_eq!(blocked_acks.len(), 1, "already-blocked refusal must NOT get a duplicate/overwriting ack: {blocked_acks:?}");
        assert_eq!(blocked_acks[0].get("ackstate").and_then(|v| v.as_str()), Some("blocked"));

        let pre_done_acks = acks_for(&pre_done);
        assert_eq!(pre_done_acks.len(), 1, "already-done refusal must NOT get a duplicate/overwriting ack: {pre_done_acks:?}");
        assert_eq!(pre_done_acks[0].get("evidence").and_then(|v| v.get("task")).and_then(|v| v.as_str()), Some("task/99"));

        for (label, rid) in [("open refusal", &open_refusal), ("open red refusal", &open_red_refusal), ("open say_replaced", &open_replaced)] {
            let got = acks_for(rid);
            assert_eq!(got.len(), 1, "{label} should be acked once: {got:?}");
            assert_eq!(got[0].get("from").and_then(|v| v.as_str()), Some("ann"));
            assert_eq!(got[0].get("ackstate").and_then(|v| v.as_str()), Some("done"));
            assert_eq!(got[0].get("evidence").and_then(|v| v.get("sha")).and_then(|v| v.as_str()), Some(sha1));
        }

        // A second landing of the same lane must not duplicate/overwrite the first landing's acks.
        let before_count = fleetd_chat::pending::ack_acts(&store, room).0.len();
        door.close(room, "shop", "lane/a", "fedcba0987654321", "ann").unwrap();
        let (acts_after, fault_after) = fleetd_chat::pending::ack_acts(&store, room);
        assert!(fault_after.is_none(), "unexpected ack fault: {fault_after:?}");
        assert_eq!(acts_after.len(), before_count, "second close must not append duplicate acks: {acts_after:?}");

        let asked = fleetd_infra::time::parse_ts_epoch("2026-12-28T05:44:00Z").unwrap() as u64;
        let greened = asked + 600;
        let named = |green: Vec<(&str, u64)>| GreenHeads { green: green.into_iter().map(|(n, at)| (n.to_owned(), at)).collect(), red: vec![] };
        door.close_reds(room, "shop", &GreenHeads { red: vec![("t/slow".to_owned(), asked + 1)], green: vec![] }).unwrap();
        door.close_reds(room, "shop", &GreenHeads { red: vec![("t/slow".to_owned(), asked - 60)], ..named(vec![("t/slow", greened)]) }).unwrap();
        door.close_reds(room, "shop", &named(vec![("t/slow", asked - 1)])).unwrap();
        door.close_reds(room, "shop", &Default::default()).unwrap();
        door.close_reds(room, "shop", &GreenHeads { red: vec![("t/fast".to_owned(), asked + 240)], green: vec![] }).unwrap();
        let (kept, _) = fleetd_chat::pending::ack_acts(&store, room);
        let kept_for = |rid: &str| kept.iter().filter(|a| a.get("ack").and_then(|v| v.as_str()) == Some(rid)).count();
        assert_eq!(kept_for(&hunted), 0, "a red main still holds keeps its ask: {kept:?}");
        assert_eq!(kept_for(&hunted_other), 0, "another project's row in this room keeps its ask: {kept:?}");
        assert_eq!(kept_for(&hunted_standing), 0, "a red still waiting on its answer keeps its ask: {kept:?}");
        assert_eq!(kept_for(&taken_out), 1, "a row of another kind is never touched: {kept:?}");

        // The green at or after the moment the ask was written ends it, whoever cured it.
        door.close_reds(room, "shop", &named(vec![("t/slow", greened)])).unwrap();
        let (after_reds, fault_reds) = fleetd_chat::pending::ack_acts(&store, room);
        assert!(fault_reds.is_none(), "unexpected ack fault: {fault_reds:?}");
        let acked = |rid: &str| after_reds.iter().filter(|a| a.get("ack").and_then(|v| v.as_str()) == Some(rid)).count();
        assert_eq!(acked(&hunted), 1, "the ask of a red main no longer holds ends: {after_reds:?}");
        assert_eq!(acked(&hunted_other), 0, "another project's row still keeps its ask: {after_reds:?}");
        assert_eq!(acked(&hunted_standing), 0, "a red that stands still keeps its ask: {after_reds:?}");
        assert_eq!(acked(&taken_out), 1, "a row of another kind is never touched: {after_reds:?}");
        assert_eq!(acked(&pre_blocked), 1, "a refusal ask of another kind is never touched: {after_reds:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: a not-whole close over a store holding one live-check ask acks nothing of it.
    #[test]
    fn notwhole_close_acks_no_live_check_ask() {
        use fleetd_chat::store::{dm_room, ChatStore};
        let root = std::env::temp_dir().join(format!("g5-landtell-notwholeclose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state, global) = (root.join("chat"), root.join("state"), root.join("global"));
        for d in [&chat, &state, &global] { std::fs::create_dir_all(d).unwrap(); }
        fleetd_chat::machinekey::ensure(&state).unwrap();
        std::fs::write(chat.join(".roster.json"), r#"{"keeper":{}}"#).unwrap();
        let tell = super::bones(&chat, &state);
        tell("keeper", "[ACT] @keeper your rows are live at 2026-12-26T13:00Z (release 0123456789):\n- task/1 (t) sha a1b2c3d4e5: x", "bones/liveseen/keeper@0123456789").unwrap();
        tell("keeper", "[ACT] @keeper still not whole: 1 row of yours, filed more than an hour ago: task/2 (the row) filed 12:00: no criterion. Done is each of them reading whole: its own criterion met and quoted, and a --ref naming the path the work touched. When every row you filed is whole this ask closes itself.", "bones/not-whole-ask/keeper@bones/not-whole/task/2@992800").unwrap();

        let store = ChatStore::new(&chat, &state).with_settings_root(&global);
        let room = dm_room("keeper");
        let rows = fleetd_chat::read::read_room_all(&store, &room).unwrap();
        let live = rows.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains("your rows are live"))).and_then(|r| r.id.clone()).unwrap();
        let owes = rows.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains("still not whole"))).and_then(|r| r.id.clone()).unwrap();
        let close = super::notwhole_close(&chat, &state, &global);
        // Even when the door is told the ask is over, it acks the not-whole ask alone: never the live check.
        for _ in 0..2 {
            close("keeper", &|_, _| Some("bones: every row this ask names is whole".into())).unwrap();
        }
        let (acts, fault) = fleetd_chat::pending::ack_acts(&store, &room);
        assert!(fault.is_none(), "{fault:?}");
        let acked: Vec<Option<String>> = acts.iter().map(|a| a.get("ack").and_then(|v| v.as_str()).map(str::to_owned)).collect();
        assert_eq!(acked, [Some(owes.clone())], "the live-check ask {live} is not acked by a not-whole close: {acts:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: without mood_ask_close a sent [ACT] mood-ask reminder stays open after the seat checks in, or wrongly acks another seat or mood-low row
    #[test]
    fn mood_ask_close_only_acks_sent_ask_reminders_for_the_checked_in_seat() {
        use fleetd_chat::store::{dm_room, ChatStore};
        let root = std::env::temp_dir().join(format!("g5-landtell-moodaskclose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state, global) = (root.join("chat"), root.join("state"), root.join("global"));
        for d in [&chat, &state, &global] { std::fs::create_dir_all(d).unwrap(); }
        fleetd_chat::machinekey::ensure(&state).unwrap();
        std::fs::write(chat.join(".roster.json"), r#"{"keeper":{},"a1":{},"a10":{}}"#).unwrap();

        let tell = super::bones(&chat, &state);
        for (k, msg) in [
            ("mood/ask/a1/1000", "[ACT] @keeper seat mood: @a1 is live but its mood check-in is stale; asked 2 times, no answer. Obligation mood-ask/a1/1000"),
            ("mood/askrow/a1/2026-12-26", "[ACT] @keeper seat mood: @a1 asked 2 times for its mood, no answer; 0 refusals in 1d."),
            ("mood/askrow/a10/2026-12-26", "[ACT] @keeper seat mood: @a10 asked 2 times for its mood, no answer; 0 refusals in 1d."),
            ("mood/low/a1/2000", "[ACT] @keeper seat mood: @a1 rated 3/5 (slow); no owned row exists. Obligation mood-low/a1"),
            ("mood/blocker/a1/2000", "[ACT] @keeper seat mood: @a1 check-in carries a blocker or pain (stuck). Obligation mood-blocker/a1"),
        ] {
            tell("keeper", msg, k).unwrap();
        }

        let store = ChatStore::new(&chat, &state).with_settings_root(&global);
        let room = dm_room("keeper");
        let rows = fleetd_chat::read::read_room_all(&store, &room).unwrap();
        let id_of = |needle: &str| rows.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains(needle))).and_then(|r| r.id.clone()).unwrap();
        let closer = super::mood_ask_close(&chat, &state, &global);
        closer("keeper", "a1", "@a1 answered its asks").unwrap();

        let (acts, fault) = fleetd_chat::pending::ack_acts(&store, &room);
        assert!(fault.is_none(), "{fault:?}");
        let acks_for = |needle: &str| {
            let rid = id_of(needle);
            acts.iter().filter(|a| a.get("ack").and_then(|v| v.as_str()) == Some(rid.as_str())).count()
        };
        assert_eq!(acks_for("Obligation mood-ask/a1/1000"), 1);
        assert_eq!(acks_for("@a1 asked 2 times"), 1);
        assert_eq!(acks_for("@a10 asked 2 times"), 0);
        assert_eq!(acks_for("Obligation mood-low/a1"), 0);
        assert_eq!(acks_for("Obligation mood-blocker/a1"), 0);

        // Idempotent: a second call appends nothing.
        let before = acts.len();
        closer("keeper", "a1", "@a1 answered again").unwrap();
        assert_eq!(fleetd_chat::pending::ack_acts(&store, &room).0.len(), before);

        tell("keeper", "[ACT] @keeper your rows are live at 2026-12-26T13:00Z (release 0123456789):\n- task/1 (t) sha a1b2c3d4e5: x", "bones/liveseen/keeper@0123456789").unwrap();
        let rows = fleetd_chat::read::read_room_all(&store, &room).unwrap();
        let own = rows.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains("your rows are live"))).and_then(|r| r.id.clone()).unwrap();
        let asks = super::liveseen_close(&chat, &state, &global);
        let before = fleetd_chat::pending::ack_acts(&store, &room).0.len();
        asks("keeper", &|_, _| None).unwrap();
        assert_eq!(fleetd_chat::pending::ack_acts(&store, &room).0.len(), before, "an ask still owed stays");
        for _ in 0..2 {
            asks("keeper", &|_, _| Some("bones: each row this ask names is answered or closed: task/1".into())).unwrap();
        }
        let acts = fleetd_chat::pending::ack_acts(&store, &room).0;
        let new: Vec<_> = acts[before..].iter().map(|a| a.get("ack").and_then(|v| v.as_str())).collect();
        assert_eq!(new, [Some(own.as_str())], "one ack, on the live-row ask alone");

        tell("keeper", "[ACT] @keeper 1 sign(s) on the Agents page are still there after 2 tries, and are not tried again until they have been gone: seat-a beacon is red: dead (tried: nothing)", "bones/seat-dots/stuck/seat-a/beacon/1/1").unwrap();
        tell("keeper", "[ACT] @keeper the guest seat-b is not heard from: x. Please look (`fleet seat check seat-b`); this ends by itself.", "bones/seat-dots/silent/seat-b").unwrap();
        let rows = fleetd_chat::read::read_room_all(&store, &room).unwrap();
        let signs = rows.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains("still there after"))).and_then(|r| r.id.clone()).unwrap();
        let guest = rows.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains("the guest seat-b"))).and_then(|r| r.id.clone()).unwrap();
        let closes = super::seatdots_close(&chat, &state, &global);
        let before = fleetd_chat::pending::ack_acts(&store, &room).0.len();
        closes("keeper", &|_, _| None).unwrap();
        assert_eq!(fleetd_chat::pending::ack_acts(&store, &room).0.len(), before, "a sign still standing keeps its ask open");
        for _ in 0..2 {
            closes("keeper", &|_, _| Some("bones: every sign this ask names is gone (seat-a/beacon since 12:00Z)".into())).unwrap();
        }
        let acts = fleetd_chat::pending::ack_acts(&store, &room).0;
        let new: Vec<_> = acts[before..].iter().map(|a| a.get("ack").and_then(|v| v.as_str())).collect();
        assert_eq!(new, [Some(signs.as_str())], "one ack, on the sign ask alone: {guest} stays open");

        let desk = super::main_reds(&chat, &state, &global, std::sync::Arc::new(|| None), std::sync::Arc::new(|_| None));
        for mark in ["aaaaaaaaaaaa", "bbbbbbbbbbbb"] {
            tell("keeper", &format!("[ACT] @keeper {}{mark}: suite:x.rs::a", fleetd_actuators::cure_up::OPENS), mark).unwrap();
        }
        let has = |mark: &str| !(desk.said)("keeper", mark).unwrap().is_empty();
        assert!(!has("aaaaaaaaaaaa"));
        let id = fleetd_chat::read::read_room_all(&store, &room).unwrap().iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains("aaaaaaaaaaaa"))).and_then(|r| r.id.clone()).unwrap();
        let settings = fleetd_chat::settings::Settings::new(&global);
        let (_, said, rc) = fleetd_chat::ackop::Acker { store: &store, settings: &settings }.render(&[id], "keeper", None, None);
        assert!(rc == 0 && has("aaaaaaaaaaaa") && !has("bbbbbbbbbbbb"), "an ack with no more words is enough: {said:?}");
        (desk.close)("keeper", "bbbbbbbbbbbb", "main is green again").unwrap();
        assert!(has("bbbbbbbbbbbb"), "the closed row is no longer owed");
        // The word is what the seat itself writes into its ack; another seat's ack of the row is refused and says nothing.
        tell("keeper", &format!("[ACT] @keeper {}cccccccccccc: suite:x.rs::a", fleetd_actuators::cure_up::OPENS), "c").unwrap();
        let id = fleetd_chat::read::read_room_all(&store, &room).unwrap().iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains("cccccccccccc"))).and_then(|r| r.id.clone()).unwrap();
        let ack = |seat: &str, note: Option<&str>| fleetd_chat::ackop::Acker { store: &store, settings: &settings }.render(std::slice::from_ref(&id), seat, note, None).2;
        assert_ne!(ack("seat-b", Some("take cccccccccccc")), 0);
        assert_eq!((ack("keeper", None), (desk.said)("keeper", "cccccccccccc").unwrap()), (0, vec![String::new()]));
        assert_eq!((ack("keeper", Some("take cccccccccccc")), (desk.said)("keeper", "cccccccccccc").unwrap()), (0, vec![String::new(), "take cccccccccccc".to_owned()]));
        assert!((desk.said)("seat-b", "cccccccccccc").unwrap().is_empty());

        let r2 = std::env::temp_dir().join(format!("refusal-notice-close-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&r2);
        let (c2, s2, g2) = (r2.join("chat"), r2.join("state"), r2.join("global"));
        for d in [&c2, &s2, &g2] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(c2.join(".roster.json"), r#"{"lead-seat":{},"seat-out":{},"other-seat":{}}"#).unwrap();
        std::fs::write(g2.join("settings.json"), r#"{"seats.integrator_seat":"lead-seat"}"#).unwrap();
        let (st2, t2) = (ChatStore::new(&c2, &s2).with_settings_root(&g2), super::bones(&c2, &s2));
        t2("lead-seat", "[ACT] @lead-seat seat-out was refused on `cli.run` (team:proj-alpha)\nTo grant: `x`", "refusal/1").unwrap();
        t2("lead-seat", "[ACT] @lead-seat seat-out was refused on `cli.run` (team:other-proj) (lane: lane/out-other)", "refusal/2").unwrap();
        t2("lead-seat", "[ACT] @lead-seat other-seat was refused on `cli.run` (team:proj-alpha) (lane: lane/other-fix)", "refusal/3").unwrap();
        std::fs::write(c2.join("proj-room.jsonl"), format!("{}\n", serde_json::json!({"id":"h1","ts":"2026-12-27T09:07:00Z","from":"seat-out","text":"[ACT] @lead-seat LAND deadbeef lane/out-fix-1227"}))).unwrap();
        super::act_close(&c2, &s2, &g2).close("proj-room", "proj-alpha", "lane/out-fix-1227", "112233445566", "seat-out").unwrap();
        let dm_lead = dm_room("lead-seat");
        let lead_rows = fleetd_chat::read::read_room_all(&st2, &dm_lead).unwrap();
        let has_ack = |needle: &str| {
            let rid = lead_rows.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains(needle))).and_then(|r| r.id.clone()).unwrap();
            fleetd_chat::pending::ack_acts(&st2, &dm_lead).0.iter().any(|a| a.get("ack").and_then(|v| v.as_str()) == Some(rid.as_str()))
        };
        assert!(has_ack("(team:proj-alpha)\n") && !has_ack("(team:other-proj)") && !has_ack("other-seat was refused"));
        super::refusal_notice_close(&c2, &s2, &g2)("lead-seat", "seat-out", "2026-12-27T00:00:00Z", "declined").unwrap();
        assert!(!has_ack("(team:other-proj)"), "an ask made after the word is a new one");
        super::refusal_notice_close(&c2, &s2, &g2)("lead-seat", "seat-out", "9999", "declined").unwrap();
        assert!(has_ack("(team:other-proj)") && !has_ack("other-seat was refused"));
        let _ = std::fs::remove_dir_all(&r2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn close_reads_matches_prefix_sha_either_way() {
        use fleetd_chat::store::ChatStore;
        let root = std::env::temp_dir().join(format!("g5-landtell-closereads-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (chat, state, global) = (root.join("chat"), root.join("state"), root.join("global"));
        for d in [&chat, &state, &global] { std::fs::create_dir_all(d).unwrap(); }
        fleetd_chat::machinekey::ensure(&state).unwrap();
        std::fs::write(chat.join(".roster.json"), r#"{"reader":{}}"#).unwrap();

        let room = "shop-room";
        let poster = super::room_post(&chat, &state);
        // The ask row prints 12 signs of the commit (as areas.rs:question does).
        poster.post(room, "[ACT] @reader fleet land read abc123def456 --area app \"...\"", "ask/1").unwrap();
        poster.post(room, "[ACT] @reader fleet land read 999888777666 WORDS", "ask/2").unwrap();
        // The door's own ask line (next.rs:447): "first-rank read (rule)" appears before the real
        // "fleet land read TIP", so a naive first-"read" match yields "(rule" and never closes.
        poster.post(room, "[ACT] @reader first-rank read (pair), shop: lane/x (abc123def456) (lane tip abc123def456, landed abc123def456) by ann landed flagged unread (guard) — run: fleet land read abc123def456 WORDS", "ask/3").unwrap();

        let closer = super::act_close(&chat, &state, &global);
        // Reader reads the whole sha whose first 12 signs match the ask.
        let full = format!("abc123def456{}", "0".repeat(28));
        closer.close_reads(room, "reader", &full).unwrap();

        let store = ChatStore::new(&chat, &state).with_settings_root(&global);
        let (acts, fault) = fleetd_chat::pending::ack_acts(&store, room);
        assert!(fault.is_none(), "{fault:?}");
        let rows = fleetd_chat::read::read_room_all(&store, room).unwrap();
        let id_of = |needle: &str| rows.iter().find(|r| r.text.as_deref().is_some_and(|t| t.contains(needle))).and_then(|r| r.id.clone()).unwrap();
        let ask1 = id_of("abc123def456");
        let ask2 = id_of("999888777666");
        let ask3 = id_of("first-rank read (pair)");
        let acked = |id: &str| acts.iter().any(|a| a.get("ack").and_then(|v| v.as_str()) == Some(id));
        assert!(acked(&ask1), "12-sign ask closed by whole-sha read");
        assert!(!acked(&ask2), "unrelated ask stays open");
        assert!(acked(&ask3), "first-rank read ask closed: the word after \"fleet land read\", not the first \"read\"");
        let _ = std::fs::remove_dir_all(&root);
    }
}
