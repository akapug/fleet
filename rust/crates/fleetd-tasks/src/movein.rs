//! It holds the front's `writer.lock` and the lock of each ledger, proves every record of all of them, and only then binds
//! them to the files that stand here, the task record last. Stopped in between, the same call goes on: what is bound already
//! proves again and is left alone. A folder a Fleet ran in since it came here is refused ([`fleetd_infra::fs::Place`]).

use crate::fence::{self, Doc, Fence};
use crate::record::{closed, Expect, Record};
use crate::settings::Settings;
use fleetd_infra::fs::chain::{self, Carried};
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Value};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// The other books a chain seals, under the folder's `.state`. The lane order and the dispatches stand elsewhere.
const STATE_BOOKS: [&str; 4] = ["seat-mood.jsonl", "seat-mood.jsonl.1", "notary-unmasked.jsonl", "burndown/days.jsonl"];

/// The words on the row that says a folder was moved.
pub const TITLE: &str = "This Fleet's folder was moved here";
/// The row still to write: laid down after the proof and before the first ledger is bound, gone once the row is in.
pub const OWED: &str = "moved-in.json";
/// What stands in a `writer.lock` this act made for itself.
const OWN_LOCK: &[u8] = b"moved-in\n";

/// Tells apart the names two calls of one process make their lock under.
static DRAFTS: AtomicU64 = AtomicU64::new(0);

/// The front's lock, held to the end. A pack brings none; the one made here goes again, held to the last, or the first
/// start would take the folder for one whose identities were lost.
struct Turn { lock: LockGuard, path: PathBuf, own: bool }

impl Turn {
    fn take(front: &Path) -> io::Result<Turn> {
        let path = front.join("writer.lock");
        fleetd_infra::fs::create_private_dirs(front)?;
        // One to be made is written and locked under a name of its own, and only then linked to the lock's name.
        let draft = front.join(format!(".writer.lock.{}.{}", std::process::id(), DRAFTS.fetch_add(1, Ordering::Relaxed)));
        // fail-open-allow: this writes; every error of it goes to the match below
        let made = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&draft).and_then(|mut file| file.write_all(OWN_LOCK))
            .and_then(|()| LockGuard::try_existing(&draft))
            .and_then(|lock| std::fs::hard_link(&draft, &path).map(|()| lock));
        let gone = std::fs::remove_file(&draft);
        let lock = match made {
            Ok(lock) => gone.map(|()| lock)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => LockGuard::try_existing(&path)?,
            Err(e) => return Err(e),
        };
        let own = read_regular(&path)? == OWN_LOCK;
        Ok(Turn { lock, path, own })
    }

    /// Both moving in and preparing a blanked copy write sidecars. Neither may touch a running or previously used destination.
    fn unused(front: &Path) -> Result<(Self, Option<fleetd_infra::fs::Place>), String> {
        let unlocked = |e: io::Error| match e.kind() {
            io::ErrorKind::WouldBlock => "a Fleet runs in this folder; nothing was changed".to_owned(),
            _ => format!("{}: {e}; nothing was changed", front.join("writer.lock").display()),
        };
        let turn = Self::take(front).map_err(unlocked)?;
        let signed = turn.lock.signed();
        if let Some(signed) = &signed {
            if turn.lock.place(&turn.path).map_err(unlocked)?.is(signed) {
                return Err("a Fleet already ran in this folder since it came here; nothing was changed. Copy the folder again, and run this before Fleet starts there".into());
            }
        }
        Ok((turn, signed))
    }

    fn alone(&self) -> io::Result<()> {
        if self.lock.names(&self.path)? { Ok(()) } else { Err(io::Error::other("a Fleet started here meanwhile")) }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        // A name another has taken since is that one's lock, not ours to remove.
        if self.own && self.lock.names(&self.path).unwrap_or(false) { let _ = std::fs::remove_file(&self.path); }
    }
}

/// Take over the folder `global`, whose front keeps its state in `front`. Err: why not, and what was left as it was.
/// native-only: the act on the native ledger itself, with no server; routed rows live in other files, which it leaves alone
pub fn move_in(global: &Path, front: &Path) -> Result<String, String> {
    if !global.is_dir() { return Err(format!("{} is no folder of a Fleet; nothing was changed", global.display())); }
    let settings = Settings::load(global)?;
    let (turn, signed) = Turn::unused(front)?;
    let unproved = |why: String| format!("{why}; nothing was changed");
    let task_book = global.join(&settings.ledger_file);
    let questions = [&settings.decisions_file, &settings.asks_file].into_iter().map(|name| book(&global.join(name), &settings));
    let questions = questions.collect::<Result<Vec<_>, _>>().map_err(unproved)?;
    let tasks = book(&task_book, &settings).map_err(unproved)?;
    let rest = STATE_BOOKS.iter().map(|name| global.join(".state").join(name))
        .chain([global.join("lanes-order.jsonl"), fleetd_infra::fabhome::for_global(global).join("_global/dispatches.jsonl")]);
    let rest = rest.map(|path| book(&path, &settings)).collect::<Result<Vec<_>, _>>().map_err(unproved)?;
    let (mut fence, doc) = fenced(&task_book, tasks.as_ref()).map_err(unproved)?;

    // The task record last.
    let books = || rest.iter().chain(&questions).flatten().chain(&tasks);
    let fenced_here = match (&doc, &tasks) {
        (Some(doc), Some(book)) => Path::new(&doc.after.path) == task_book && doc.after.identity[..2] == fence::identity(&book.meta)[..2],
        _ => true,
    };
    let Some(first) = books().next() else { return Ok("this folder keeps no tasks, questions or other sealed book; nothing was changed".into()) };
    // One that was copied along from a folder where the act had stopped names that folder.
    let (owed_path, to) = (global.join(OWED), json!([global, first.meta.dev(), first.meta.ino()]));
    let owed = match read_regular(&owed_path) {
        Ok(text) => Some(serde_json::from_slice::<Value>(&text).map_err(|e| unproved(format!("{}: {e}", owed_path.display())))?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(unproved(format!("{}: {e}", owed_path.display()))),
    };
    let owed = owed.filter(|owed| owed["to"] == to).map(|mut owed| owed["moved"].take());
    if fenced_here && owed.is_none() && !books().any(Carried::elsewhere) {
        return Ok("its books stand here already; nothing was changed".into());
    }
    // An earlier call that stopped knew where the folder came from: its words stand.
    let moved = owed.unwrap_or_else(|| {
        // The cursor names path and file together, also where an earlier call has bound the chain already.
        let cursor = doc.as_ref().filter(|_| !fenced_here).map(|d| &d.after);
        let was = cursor.map(|at| (at.identity[0] as u64, at.identity[1] as u64))
            .or_else(|| books().rev().find(|b| b.elsewhere()).map(|b| b.was));
        let path = cursor.map(|at| at.path.clone()).or(signed.map(|s| s.path));
        json!({"at": fleetd_infra::time::now_epoch(), "path": path, "device": was.map(|w| w.0), "inode": was.map(|w| w.1)})
    });
    let proved = books().map(|b| b.count).sum::<u64>();

    let alone = || turn.alone();
    let text = json!({"to": to, "moved": moved}).to_string();
    replace_atomic(&owed_path, text.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| unproved(format!("{}: {e}", owed_path.display())))?;
    let stopped = |why: String| format!("stopped in between: {why}. Run the same command again");
    for book in books() { book.settle(alone).map_err(stopped)?; }
    if let (Some(doc), Some(book), false) = (&doc, &tasks, fenced_here) {
        let now = fence::identity(&book.meta);
        let mut next = doc.raw.clone();
        next["after"]["path"] = json!(task_book);
        next["after"]["identity"] = json!(now);
        next["volume"] = json!(book.volume);
        next["chain_head"] = json!(book.head);
        fence.publish(doc, &task_book, now, &next).map_err(stopped)?;
    }
    drop((rest, questions, tasks));

    // The ordinary open, with every check it has, is what says that the record opens; the row goes in as any other does.
    let mut record = Record::open(global, settings).map_err(stopped)?;
    let open = record.locked(|r| {
        let id = format!("task/moved-{}", (moved["at"].as_f64().unwrap_or(0.0) * 1000.0) as u64);
        if r.full(&id)?.is_none() {
            r.publish(row(&id, &moved, global).as_object().cloned().unwrap_or_default(), Expect::Absent)?;
        }
        Ok(r.items_where(|row| !closed(row)).len())
    }).map_err(stopped)?;
    std::fs::remove_file(&owed_path).map_err(|e| stopped(format!("{}: {e}", owed_path.display())))?;
    Ok(format!("moved in: {open} open tasks; all {proved} records of its books were proved"))
}

/// The ledger at `path`, proved; None where the folder keeps none. One that is gone from beside its chain was lost.
fn book(path: &Path, settings: &Settings) -> Result<Option<Carried>, String> {
    let size = std::fs::symlink_metadata(path).map(|m| m.len());
    let empty = match &size {
        Ok(size) => *size == 0,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    };
    if empty && std::fs::symlink_metadata(chain::chain_path(path)).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let said = |why: String| format!("{}: {why}", path.display());
    chain::carried(path, Instant::now() + settings.ledger.lock_wait, settings.ledger.lock_poll).map(Some).map_err(said)
}

/// The cursor beside the task record, proved against it.
fn fenced(path: &Path, tasks: Option<&Carried>) -> Result<(Fence, Option<Doc>), String> {
    let mut fence = Fence::carried(path)?;
    let doc = fence.read()?;
    match &doc {
        Some(doc) => covers(doc, tasks, path)?,
        // Rows and seals cut together are seen by the cursor alone.
        None if tasks.is_some() => return Err(format!("{}: its custody cursor is gone from beside it", path.display())),
        None => {}
    }
    Ok((fence, doc))
}

/// `fleetd blanked-book`: `copy` holds the tasks and questions of the folder `proved` with secret values blanked. Every
/// record of `proved` is proved first, and `copy` may differ from it in nothing but asterisks inside its words; only then
/// are its chains and its cursor made anew, so that [`move_in`] takes it. What Fleet runs on is never one of the two.
pub fn blanked_book(proved: &Path, copy: &Path) -> Result<String, String> {
    let settings = Settings::load(proved)?;
    if !copy.is_dir() { return Err(format!("{} is not a copy folder", copy.display())); }
    // blanked-book takes folders, not the caller's environment. The front can be here (explicit state root)
    // or under fleetd-front (default). Keep both names until the last publication.
    let (direct, _) = Turn::unused(copy)?;
    let (nested, _) = Turn::unused(&copy.join("fleetd-front"))?;
    let names = [&settings.ledger_file, &settings.decisions_file, &settings.asks_file];
    let books = names.iter().map(|name| book(&proved.join(name), &settings)).collect::<Result<Vec<_>, _>>()?;
    let (_, doc) = fenced(&proved.join(names[0]), books[0].as_ref())?;
    let (mut made, mut blanked, mut all) = (Vec::new(), 0, 0);
    for (name, book) in names.iter().zip(&books) {
        let at = copy.join(name);
        let Some(book) = book else { continue };
        let said = |why: String| format!("{}: {why}", at.display());
        let was = read_regular(&proved.join(name)).map_err(|e| said(e.to_string()))?;
        let dest = std::fs::symlink_metadata(&at).map_err(|e| said(e.to_string()))?;
        if (dest.dev(), dest.ino()) == book.was {
            return Err(said("the destination is the original book; only a copy is blanked".into()));
        }
        let now = read_regular(&at).map_err(|e| said(e.to_string()))?;
        // What is compared below is what was proved.
        if fleetd_infra::crypto::sha256_hex(&was) != book.digest { return Err(said("the proved copy changed meanwhile".into())); }
        blanked += only_blanked(&was, &now).map_err(said)?;
        all += now.iter().filter(|b| **b == b'\n').count();
        let (chain, head) = book.resealed(&now).map_err(said)?;
        made.push((chain::chain_path(&at), chain));
        if let (true, Some(doc)) = (*name == names[0], &doc) {
            made.push((copy.join(format!("{name}.custody.json")), doc.over(&fleetd_infra::crypto::sha256_hex(&now), &head).into_bytes()));
        }
    }
    for (path, bytes) in made {
        fleetd_infra::fs::replace_atomic_checked(&path, &bytes, ReplaceOptions { mode: 0o600 }, || {
            direct.alone()?;
            nested.alone()
        }).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(format!("{blanked} of {all} rows are blanked; all were proved first, and the copy is sealed anew as it reads now"))
}

/// How many rows of `now` had words blanked. Err where it differs from `was` in anything else.
fn only_blanked(was: &[u8], now: &[u8]) -> Result<usize, String> {
    if was.len() != now.len() { return Err("the blanked copy has another length".into()); }
    let mut rows = 0;
    let (mut old, mut new) = (was.split(|b| *b == b'\n'), now.split(|b| *b == b'\n'));
    for n in 1.. {
        let (a, b) = match (old.next(), new.next()) { (None, None) => break, (a, b) => (a.unwrap_or_default(), b.unwrap_or_default()) };
        if a == b { continue; }
        let row = |line: &[u8]| serde_json::from_slice::<Value>(line).map_err(|_| format!("row {n} does not read once it is blanked"));
        let (old, new) = (row(a)?, row(b)?);
        let stars = a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a == b || *b == b'*');
        if !stars || !same_shape(&old, &new) || ["id", "kind", "ev", "state"].iter().any(|key| old[key] != new[key]) {
            return Err(format!("row {n} is changed in more than blanked words"));
        }
        rows += 1;
    }
    Ok(rows)
}

fn same_shape(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => a.len() == b.len() && a.iter().all(|(key, a)| b.get(key).is_some_and(|b| same_shape(a, b))),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_shape(a, b)),
        (Value::String(_), Value::String(_)) => true,
        _ => a == b,
    }
}

/// The cursor covers exactly the bytes that were proved.
fn covers(doc: &Doc, tasks: Option<&Carried>, path: &Path) -> Result<(), String> {
    let said = |why: &str| Err(format!("{}: {why}", path.display()));
    let Some(book) = tasks else { return said("the record is gone from beside its custody cursor") };
    let head = doc.raw.get("chain_head").and_then(Value::as_str);
    if doc.pending.is_some() {
        return said("the Fleet it was copied from was in the middle of a write");
    }
    if doc.after.offset != book.meta.len() || doc.after.sha256 != book.digest || head.is_some_and(|head| head != book.head) {
        return said("its custody cursor covers other bytes: rows are missing or were changed");
    }
    // Once the chain is bound here it no longer says where it came from; until then both must name one file.
    let named = (doc.after.identity[0] as u64, doc.after.identity[1] as u64);
    if book.elsewhere() && named != book.was { return said("its custody cursor and its append chain are of two different files"); }
    Ok(())
}

/// The one line that stays: a closed task, since every reader of the record knows those.
fn row(id: &str, moved: &Value, here: &Path) -> Value {
    let now = fleetd_infra::time::now_epoch();
    let word = |key: &str| moved[key].as_str().map_or_else(|| moved[key].to_string(), str::to_owned);
    let why = format!("moved from {} (device {}, inode {}) to {}; every record was proved first",
        word("path"), word("device"), word("inode"), here.display());
    json!({
        "id": id, "kind": "task", "state": "done", "ev": "add", "by": "fleetd", "owner": "UNOWNED", "title": TITLE, "note": why,
        "at": now, "created": moved["at"], "moved": moved, "closed": {"at": now, "by": "fleetd", "why": why},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-turn-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        fleetd_infra::fs::create_private_dirs(&dir).unwrap();
        dir
    }

    /// danger: lost-data: the act must not delete the lock a running fleetd holds under the same name.
    #[test]
    fn a_lock_that_is_no_longer_the_one_made_here_stays() {
        let front = folder("replaced");
        let turn = Turn::take(&front).unwrap();
        let path = front.join("writer.lock");
        std::fs::remove_file(&path).unwrap();
        let running = LockGuard::try_exclusive(&path).unwrap();
        drop(turn);
        assert!(running.names(&path).unwrap(), "the running Fleet's lock was deleted");
        std::fs::remove_dir_all(&front).unwrap();
    }

    /// danger: lost-data: the name is never there unlocked, so no start and no second act gets in between.
    #[test]
    fn the_lock_it_makes_is_held_from_the_moment_it_has_its_name() {
        let front = folder("race");
        let (path, done) = (front.join("writer.lock"), std::sync::atomic::AtomicBool::new(false));
        let got = std::thread::scope(|s| {
            let other = s.spawn(|| {
                let mut got = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) { got += u32::from(LockGuard::try_existing(&path).is_ok()); }
                got
            });
            for _ in 0..2000 { drop(Turn::take(&front)); }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            other.join().unwrap()
        });
        assert_eq!(got, 0, "another took the lock the act had made");
        assert!(std::fs::read_dir(&front).unwrap().next().is_none(), "something was left behind");
        std::fs::remove_dir_all(&front).unwrap();
    }
}
