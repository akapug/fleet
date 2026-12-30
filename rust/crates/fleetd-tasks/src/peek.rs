//! A room a pane is bound to is kept, and so is one whose panes did not read: the pane census is the pane host's own
//! (`retire::Panes`).
//!
//! Not carried: the hooks-path pin on a fresh room (the lane claim does not pin either), and the caller's own pid chain
//! (the front hands a duty no peer pid, so a caller working inside the room counts as an occupant).

use crate::retire::{self, Cx, Keep, Panes, Want};
use crate::settings::Settings;
use crate::verbs::Say;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::pyjson::{self, PyJson};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const AREA: &str = "peeks";
const HOLDS: &str = ".holds";
const ACTIVITY: &str = ".activity";
const USAGE: &str = "usage: fab work peek <committish> [--repo PATH] [--seat S] [--json] | fab work peek --drop <path-or-committish> [--repo PATH] [--seat S]\nOpens a commit in a folder of its own to look at; it holds no lane.\nexample: fab work peek origin/main";
const POLL: Duration = Duration::from_millis(5);

pub fn run(st: &Settings, state: &Path, args: &[String], cwd: &str, panes: Panes) -> Say {
    // Asking how it is typed is not a mistake: answer with the usage and code 0, before any word is taken as a flag.
    if args.iter().any(|word| word == "--help" || word == "-h") {
        return say(USAGE, "");
    }
    let (mut repo, mut drop, mut json, mut seat, mut position) = (None, None, false, None, Vec::new());
    let mut words = args.iter();
    while let Some(word) = words.next() {
        let slot = match word.as_str() {
            "--repo" => Some(&mut repo),
            "--drop" => Some(&mut drop),
            "--seat" => Some(&mut seat),
            _ => None,
        };
        let next = words.as_slice().first().filter(|v| !v.is_empty() && !v.starts_with('-'));
        match (slot, next) {
            (Some(slot), Some(value)) if slot.is_none() => {
                *slot = Some(value.clone());
                words.next();
            }
            _ if word == "--json" && !json => json = true,
            _ if !word.starts_with('-') => position.push(word.clone()),
            _ => return Say::default().fail(2, USAGE),
        }
    }
    if (drop.is_some() && !position.is_empty()) || (drop.is_none() && position.len() != 1) {
        return Say::default().fail(2, USAGE);
    }
    let start = Path::new(cwd).join(repo.as_deref().unwrap_or(cwd));
    let Some(root) = crate::work::checkout_root(&start) else {
        return Say::default().fail(1, &format!("fab work: UNKNOWN — {} is not inside a shared non-bare checkout; room retained", start.display()));
    };
    let cx = Cx::new(st, state);
    if let Some(target) = drop {
        let (rc, lines) = drop_room(&cx, &root, &Path::new(cwd).join(&target), &target, panes);
        return if rc == 0 { say(&lines.join("\n"), "") } else { Say::default().fail(rc, &lines.join("\n")) };
    }
    match peek(&cx, &root, &position[0]) {
        Err(error) if json => Say::default().fail(1, &pyjson::dumps_spaced(&PyJson::obj([("error", PyJson::str(&error))]))),
        Err(error) => Say::default().fail(1, &error),
        Ok(room) => {
            let mut notes = String::new();
            if let (Some(reused), false) = (&room.reused, json) {
                let occupancy = match &reused.occupancy {
                    Occupancy::Unread => "occupancy UNKNOWN".to_owned(),
                    // The census read and found nobody; the census's own answer names pid and unit when there is one.
                    Occupancy::Empty => "occupancy: none; this is not proof the room is yours".to_owned(),
                    Occupancy::Held(held) => format!("occupancy: {held}; this is not proof the room is yours"),
                };
                notes = format!("fab work: this peek room ALREADY EXISTED — you are a GUEST; no lease, branch or lock protects it.\nfab work: {occupancy}{}",
                    if reused.dirty { "; DIRTY or unreadable checkout" } else { "" });
            }
            let out = if json { pyjson::dumps_spaced(&room.json()) } else { format!("{}\t{}", room.path.display(), room.sha) };
            say(&out, &notes)
        }
    }
}

fn say(out: &str, err: &str) -> Say {
    let mut said = Say::default();
    said.out(out);
    if !err.is_empty() {
        said.err(err);
    }
    said
}

struct Reused {
    occupancy: Occupancy,
    dirty: bool,
}

/// What the census said about a reused room.
enum Occupancy {
    /// The census did not read.
    Unread,
    /// The census read the room and found nobody in it.
    Empty,
    Held(String),
}

struct Room {
    path: PathBuf,
    sha: String,
    reused: Option<Reused>,
}

impl Room {
    fn json(&self) -> PyJson {
        let mut doc = PyJson::obj([("path", PyJson::str(&self.path.to_string_lossy())), ("sha", PyJson::str(&self.sha)), ("reused", PyJson::Bool(self.reused.is_some()))]);
        if let Some(r) = &self.reused {
            let occupants = match &r.occupancy {
                Occupancy::Unread => PyJson::Null,
                Occupancy::Empty => PyJson::Array(vec![]),
                Occupancy::Held(held) => PyJson::Array(vec![PyJson::str(held)]),
            };
            doc.set("occupants", occupants);
            doc.set("occupancy", PyJson::str(match r.occupancy { Occupancy::Unread => "unmeasured", _ => "measured" }));
            doc.set("dirty", PyJson::Bool(r.dirty));
        }
        doc
    }
}

fn area(root: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wt", root.display())).join(AREA)
}

fn resolve(cx: &Cx, root: &Path, word: &str) -> Result<String, String> {
    let spec = format!("{word}^{{commit}}");
    let ran = cx.git.call(root, &["rev-parse", "--verify", "--end-of-options", &spec], crate::git::How { read: true, unset: &crate::vcs::SELECTION_ENV, ..Default::default() });
    let sha = ran.out.trim();
    if ran.ok() && sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(sha.to_owned());
    }
    Err(if ran.err.is_empty() { "rev-parse returned no full commit oid".into() } else { ran.err })
}

/// The peek area's activity lock: reuse and removal share it, so a drop never acts on evidence a reuse just refreshed.
fn activity(cx: &Cx, root: &Path) -> Result<fleetd_infra::fs::LockGuard, String> {
    let lock = area(root).join(ACTIVITY);
    let deadline = Instant::now()
        .checked_add(cx.st.ledger.lock_wait)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
    fleetd_infra::fs::LockGuard::exclusive_until(&lock, deadline, POLL)
        .map_err(|e| fleetd_infra::fs::lock_refusal(&lock, &e, "peek activity lock unavailable: another peek holds it"))
}

fn peek(cx: &Cx, root: &Path, word: &str) -> Result<Room, String> {
    let sha = resolve(cx, root, word).map_err(|err| format!("fab work: peek cannot resolve '{word}' — {err}"))?;
    let place = area(root);
    std::fs::create_dir_all(&place).map_err(|e| format!("fab work: cannot create peek area {} — {}", place.display(), crate::text::strerror(&e)))?;
    let _held = activity(cx, root).map_err(|why| format!("fab work: {why}"))?;
    let path = place.join(&sha[..12]);
    let listed = cx.git.call(root, &["worktree", "list", "--porcelain", "-z"], crate::git::How { raw: true, read: true, ..Default::default() });
    let rooms = crate::board::worktrees(&listed).map_err(|e| format!("fab work: peek identity UNKNOWN; room retained: {e}"))?;
    let Some(row) = rooms.iter().find(|w| Path::new(&w.path) == path) else {
        let added = cx.git.run(root, &["worktree", "add", "--detach", &path.to_string_lossy(), &sha]);
        let why = if added.ok() { index_issue(&cx.git, &path).map(|i| format!("worktree created but {i}; room retained")) } else { Some(added.err.clone()).filter(|e| !e.is_empty()).or(Some(format!("rc {}", added.code))) };
        return match why {
            Some(why) => Err(format!("fab work: worktree add --detach refused — {why}")),
            None => Ok(Room { path, sha, reused: None }),
        };
    };
    let common = crate::vcs::common_of(root).map(|(_, c)| c);
    let issue = match (crate::vcs::common_of(&path), &common) {
        (Some((_, mine)), Some(theirs)) if &mine == theirs => crate::board::checkout_issue(&path, &mine),
        (Some(_), Some(_)) => Some("peek belongs to another common store".into()),
        _ => Some("the room's git directory does not read".into()),
    };
    if let Some(issue) = issue {
        return Err(format!("fab work: peek identity UNKNOWN; room retained: {issue}"));
    }
    let head = Some(cx.git.run(&path, &["rev-list", "-1", "HEAD"]))
        .filter(|r| r.ok() && r.out.len() == 40 && r.out.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|r| r.out);
    if row.branch.is_some() || head.as_deref() != Some(sha.as_str()) {
        return Err(format!("fab work: peek room {} exists but is no longer a clean peek of {} (branch={} HEAD={}) — inspect it, or `fab work peek --drop {}` first",
            path.display(), &sha[..12], row.branch.as_deref().unwrap_or("detached"), head.as_deref().map_or("unreadable", |h| &h[..12]), &sha[..12]));
    }
    if let Some(issue) = index_issue(&cx.git, &path) {
        return Err(format!("fab work: peek room {} exists but {issue} — inspect it, or `fab work peek --drop {}` first", path.display(), &sha[..12]));
    }
    touch(&path).map_err(|e| format!("fab work: cannot refresh peek activity {} — {e}", path.display()))?;
    let occupancy = match retire::occupants(&path) {
        Ok(Some(held)) => Occupancy::Held(held),
        Ok(None) => Occupancy::Empty,
        Err(_) => Occupancy::Unread,
    };
    let status = cx.git.run(&path, &["status", "--porcelain"]);
    let dirty = !status.ok() || !status.out.is_empty();
    Ok(Room { path, sha, reused: Some(Reused { occupancy, dirty }) })
}

/// Read only the 12-byte DIRC header of `<gitdir>/index` to obtain its entry count without reading the full index.
fn index_entry_count(room: &Path) -> Option<u32> {
    use std::io::Read;
    let (gitdir, _) = crate::vcs::common_of(room)?;
    // fail-open-allow: missing/unreadable/exotic index header falls back to `git ls-files` below.
    let mut file = fleetd_infra::fs::open_no_follow(&gitdir.join("index"), std::fs::OpenOptions::new().read(true), true).ok()?;
    let mut hdr = [0u8; 12];
    file.read_exact(&mut hdr).ok()?;
    if &hdr[..4] != b"DIRC" {
        return None;
    }
    let ver = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    if !(2..=4).contains(&ver) {
        return None;
    }
    Some(u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]))
}

pub fn index_issue(git: &crate::git::Git, room: &Path) -> Option<String> {
    if !crate::git::has_git_bin_override() {
        // `git ls-files --unmerged` loads and validates the full index just like `git ls-files` while printing 0 B
        // on healthy rooms (avoiding ~680 KiB of tracked filename stdout per `work.claim` / `work.peek`).
        let check = git.run(room, &["ls-files", "--unmerged"]);
        if !check.ok() {
            return Some(format!("the room's index will not read ({})", if check.err.is_empty() { check.code.to_string() } else { check.err }));
        }
        if !check.out.is_empty() {
            return None;
        }
        match index_entry_count(room) {
            Some(n) if n > 0 => return None,
            Some(0) => {
                let head = git.run(room, &["ls-tree", "--name-only", "HEAD"]);
                if !head.ok() || !head.out.is_empty() {
                    return Some("the room has no index (0 files)".into());
                }
                return None;
            }
            _ => {}
        }
    }
    let listed = git.run(room, &["ls-files"]);
    if !listed.ok() {
        return Some(format!("the room's index will not read ({})", if listed.err.is_empty() { listed.code.to_string() } else { listed.err }));
    }
    if listed.out.is_empty() {
        let head = git.run(room, &["ls-tree", "-r", "--name-only", "HEAD"]);
        if !head.ok() || !head.out.is_empty() {
            return Some("the room has no index (0 files)".into());
        }
    }
    None
}

/// A reuse is activity: the room's mtime is its idle clock.
fn touch(path: &Path) -> Result<(), String> {
    let dir = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(|e| crate::text::strerror(&e))?;
    let now = std::time::SystemTime::now();
    dir.set_times(std::fs::FileTimes::new().set_accessed(now).set_modified(now)).map_err(|e| crate::text::strerror(&e))
}

fn drop_room(cx: &Cx, root: &Path, candidate: &Path, target: &str, panes: Panes) -> (i32, Vec<String>) {
    let place = area(root);
    let path = if candidate.parent() == Some(place.as_path()) && room_name(candidate).is_some() {
        candidate.to_path_buf()
    } else {
        match resolve(cx, root, target) {
            Ok(sha) => place.join(&sha[..12]),
            Err(err) => {
                let keep = Keep::Unknown(format!("peek --drop takes a peek room path or a resolvable commit — {err}"));
                return (1, vec![format!("fab work: {}", retire::kept_line(root, candidate, &keep, None))]);
            }
        }
    };
    if !place.is_dir() {
        let next = retire::next_command(root, candidate, "observation", None);
        return (1, vec![format!("fab work: no peek container at {} — nothing to drop; next: {next}", place.display())]);
    }
    let _held = match activity(cx, root) {
        Ok(held) => held,
        Err(why) => return (1, vec![format!("fab work: {}", retire::kept_line(root, &path, &Keep::Unknown(why), None))]),
    };
    let phantom = retire::absent(&path);
    let mut observe = || -> Result<retire::Snap, Keep> {
        if phantom != retire::absent(&path) {
            return Err(Keep::Unknown("peek checkout existence changed before retirement".into()));
        }
        checks(cx, root, &path, panes)?;
        custody(&path, phantom)?;
        retire::snapshot(cx, root, &path, &Want { kind: "peek", phantom, lease_lock: None })
    };
    let mut last = |_: &retire::Snap| Ok(());
    let mut remove = |snap: &retire::Snap| if snap.phantom { remove_record(snap) } else { retire::remove_room(cx, root, snap, None, false) };
    let done = retire::retire(cx, root, &path, &mut observe, &mut last, &mut remove);
    if done.retired {
        clear_holds(&place, &path);
        return (if done.receipt_ok { 0 } else { 1 }, done.lines);
    }
    (1, done.lines)
}

fn checks(cx: &Cx, root: &Path, path: &Path, panes: Panes) -> Result<(), Keep> {
    let held = holds(cx, root, path);
    if !held.is_empty() {
        return Err(Keep::Refused("live-work", format!("fab work: {} is HELD by {} — kept; the last holder's drop removes it", path.display(), held.join(", "))));
    }
    let listed = cx.git.call(root, &["worktree", "list", "--porcelain", "-z"], crate::git::How { raw: true, read: true, ..Default::default() });
    let rooms = crate::board::worktrees(&listed).map_err(Keep::Unknown)?;
    if !rooms.iter().any(|w| Path::new(&w.path) == path) {
        return Err(Keep::Unknown(format!("fab work: {} is not a registered peek room — nothing dropped", path.display())));
    }
    match retire::occupants(path) {
        Err(_) => Err(Keep::Unknown(format!("fab work: occupancy of {} is UNKNOWN (process census unreadable) — kept; drop again once the census reads", path.display()))),
        Ok(Some(why)) => {
            let mut lines = vec![format!("fab work: {} is OCCUPIED ({why}) — kept. Each process below is live work, and its line says who acts on it; drop again once the room is empty:", path.display())];
            lines.extend(crate::board::occupants(&[&path.to_string_lossy()]).pids(&path.to_string_lossy()).iter().map(|p| format!("  pid {p} — live work; its owner must move out of the room")));
            Err(Keep::Refused("live-work", lines.join("; ")))
        }
        Ok(_) => match panes().map(|census| census.at(path)) {
            Err(why) => Err(Keep::Unknown(format!("fab work: cannot prove {} is pane-free — {why}", path.display()))),
            Ok(bound) if !bound.is_empty() => Err(Keep::Refused("live-work", format!("fab work: metaharness pane(s) {} are bound to {} — close them before dropping", bound.join(","), path.display()))),
            Ok(_) => Ok(()),
        },
    }
}

fn custody(path: &Path, phantom: bool) -> Result<(), Keep> {
    if !phantom && retire::runs_from(path) {
        return Err(Keep::Unknown("RUNNING this native work owner from the room".into()));
    }
    match retire::occupants(path) {
        Err(_) => Err(Keep::Unknown("occupancy UNKNOWN".into())),
        Ok(Some(why)) => Err(Keep::Unknown(format!("OCCUPIED ({why})"))),
        Ok(_) => Ok(()),
    }
}

fn remove_record(snap: &retire::Snap) -> Result<(), String> {
    let away = snap.common.join(format!("worktree-retired-{}", fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().map_err(|e| e.to_string())?)));
    std::fs::rename(&snap.admin, &away).map_err(|e| crate::text::strerror(&e))?;
    if !retire::absent(&away.join("locked")) {
        let _ = std::fs::rename(&away, &snap.admin);
        return Err("worktree record locked while retiring".into());
    }
    std::fs::remove_dir_all(&away).map_err(|e| crate::text::strerror(&e))
}

fn holds_dir(root: &Path, path: &Path) -> PathBuf {
    area(root).join(HOLDS).join(path.file_name().unwrap_or_default())
}

fn holds(cx: &Cx, root: &Path, path: &Path) -> Vec<String> {
    let dir = holds_dir(root, path);
    let entries = match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![format!("(hold directory unreadable: {})", crate::text::strerror(&e))],
        Ok(entries) => entries,
    };
    let now = crate::clock::now();
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
            Err(e) => return vec![format!("(hold directory unreadable: {})", crate::text::strerror(&e))],
        }
    }
    names.sort();
    let (mut live, mut unknown) = (Vec::new(), Vec::new());
    for name in names {
        let file = dir.join(&name);
        let Ok(meta) = std::fs::symlink_metadata(&file) else {
            unknown.push(format!("(unreadable hold {name})"));
            continue;
        };
        let Ok(bytes) = retire::read_small(&file, cx.st.retire.output_bytes, true) else {
            unknown.push(format!("(unreadable hold {name})"));
            continue;
        };
        let age = meta.modified().ok().and_then(|m| m.elapsed().ok()).map_or(0.0, |d| d.as_secs_f64());
        match hold(&bytes, &name) {
            Some((holder, alive)) if alive(now) => live.push(holder),
            Some(_) => {}
            None if age < cx.st.retire.hold_ttl_s as f64 => unknown.push(format!("(unreadable hold {name})")),
            None => {}
        }
    }
    live.extend(unknown);
    live
}

type Alive = Box<dyn Fn(f64) -> bool>;

fn hold(bytes: &[u8], name: &str) -> Option<(String, Alive)> {
    let doc: Value = fleetd_infra::json::decode(bytes).ok()?;
    let holder = doc.get("holder")?.as_str().filter(|h| !h.is_empty())?.to_owned();
    let finite = |k: &str| doc.get(k).and_then(Value::as_f64).filter(|f| f.is_finite());
    let (ttl, at) = (finite("ttl_s").filter(|t| *t > 0.0)?, finite("at")?);
    let pid = match doc.get("pid") {
        None | Some(Value::Null) => None,
        Some(p) => Some(p.as_u64().filter(|p| *p > 0)?),
    };
    let start = match doc.get("start") {
        None | Some(Value::Null) => None,
        Some(s) => Some(s.as_u64()?),
    };
    if name != format!("{}.json", &sha256_hex(holder.as_bytes())[..32]) {
        return None;
    }
    let alive: Alive = match pid {
        Some(pid) => Box::new(move |_| pid_alive(pid, start)),
        None => Box::new(move |now| now - at < ttl),
    };
    Some((holder, alive))
}

/// Whether a hold's process still runs: its /proc entry, and its start time when the hold recorded one. A process that
/// does not read is no proof it ended.
fn pid_alive(pid: u64, start: Option<u64>) -> bool {
    let stat = match retire::read_small(Path::new(&format!("/proc/{pid}/stat")), 4096, false) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
        Ok(stat) => stat,
    };
    let text = String::from_utf8_lossy(&stat);
    let began = text.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(19)).and_then(|s| s.parse::<u64>().ok());
    start.is_none_or(|want| began.is_none_or(|got| got == want))
}

/// A plain peek room name directly under the peek area (never empty, `.`, `..`, `.holds`, or `.activity`).
fn room_name(path: &Path) -> Option<&std::ffi::OsStr> {
    let name = path.file_name()?;
    if name.is_empty() || name == "." || name == ".." || name == HOLDS || name == ACTIVITY {
        return None;
    }
    Some(name)
}

/// A retired room's holds go with it.
fn clear_holds(place: &Path, path: &Path) {
    let Some(name) = room_name(path) else {
        return;
    };
    let dir = place.join(HOLDS).join(name);
    if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn activity_lock_does_not_panic_on_duration_max() {
        let dir = std::env::temp_dir().join(format!("g5-w3-peek-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        std::fs::create_dir_all(area(&root)).unwrap();
        let mut st = Settings::from_values(&serde_json::Map::new()).unwrap();
        st.ledger.lock_wait = Duration::MAX;
        let cx = Cx::new(&st, &dir);
        let guard = activity(&cx, &root);
        assert!(guard.is_ok(), "{:?}", guard.as_ref().err());
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_holds_refuses_dotdot_and_preserves_other_room_holds() {
        let dir = std::env::temp_dir().join(format!("g5-w3-peek-holds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let place = dir.join("peeks");
        let room_hold = place.join(HOLDS).join("abcd12345678").join("h.json");
        std::fs::create_dir_all(room_hold.parent().unwrap()).unwrap();
        std::fs::write(&room_hold, serde_json::to_vec(&serde_json::json!({})).unwrap()).unwrap();
        clear_holds(&place, &place.join(".."));
        clear_holds(&place, &place.join(HOLDS));
        let kept = room_hold.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(kept, "clear_holds must not wipe .holds on dotdot or container name");
    }
}

#[cfg(test)]
mod help {
    use super::*;

    /// Asking how it is typed is no mistake, and makes no room.
    #[test]
    fn help_of_peek_is_answered_as_help() {
        let root = std::env::temp_dir().join(format!("peek-help-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let st = Settings::load(&root).unwrap();
        for word in ["--help", "-h"] {
            let said = run(&st, &root, &[word.to_owned()], root.to_str().unwrap(), &|| panic!("help asks no pane"));
            assert_eq!(said.code, 0, "{word}");
        }
        assert_eq!(run(&st, &root, &["--nonsense".to_owned()], root.to_str().unwrap(), &|| panic!("no pane")).code, 2);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
