//! Once an hour a thread of its own rolls up the object store of the project its engine stands for, past the bound its packs or loose objects grew over.
//!
//! One engine rolls up ONE store: its own project's. Own store only, and no store is rolled twice in an hour.
//!
//! The pass is cheap until a store is owed a roll-up: it counts the pack files and one fan-out folder's entries
//! (`objects/17`, times the 256 folders a full count would read), and runs git only past the bounds. A failure is
//! one line and nothing more. It holds only the store's `fabd-compact.lock`, which the door never takes, so a
//! roll-up and a landing may run on one store at once.

use crate::kinds::Oid;
use crate::log::{self, Event};
use fleetd_infra::gitstore;
use std::collections::HashMap;
use std::path::Path;
use std::thread::{Builder, Scope};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Once an hour.
const EVERY: Duration = Duration::from_secs(3_600);
const MAX_PACKS: usize = gitstore::MAX_PACKS;
/// Loose objects, by the `objects/17` estimate: about this many is a roll-up.
const MAX_LOOSE: usize = 10_000;
const ROLL_UP: Duration = Duration::from_secs(600);

/// A day in milliseconds.
const DAY_MS: u64 = 86_400_000;
/// The bound of one git call the tidy makes (a read of `refs/asked`, one `update-ref --stdin`): a tidy that hangs must
/// not hang the engine's hour. A hand-in fetch of one tip is well under it.
const GIT_WALL: Duration = Duration::from_secs(60);
/// A look text of land-rooms lives this long before the engine takes it away. A look's words are for the landing it
/// fed: a week past it nobody reads them, and the room keeps one file per look, so they pile up. The words of a
/// refusal younger than this stay, as the row asks.
const ROOMS_KEEP_MS: u64 = 7 * DAY_MS;
const ASKED_KEEP_MS: u64 = 14 * DAY_MS;

/// One sweep: this engine's own store, when it is owed a roll-up. A failure is one line and nothing more.
pub fn pass(store: &Path, say: &(dyn Fn(&str) + Sync)) {
    let packs = gitstore::pack_count(store);
    let loose = gitstore::loose_objects(store);
    if packs <= MAX_PACKS && loose <= MAX_LOOSE {
        return;
    }
    match gitstore::roll_up(store, "git", ROLL_UP) {
        Ok(Some(after)) => say(&format!("{} rolled its packs up: {packs} packs and ~{loose} loose objects -> {after} packs", store.display())),
        Ok(None) => {}
        Err(err) => say(&format!("rolling up {} failed: {err}", store.display())),
    }
}

/// The hourly thread, on the scope of the engine that spawned it so it ends with it. `store` is the `.git` of the
/// one project this engine stands for. `rooms` is the land-rooms folder of this project's engine (its `.git/land-rooms`
/// when the settings name no other); `log` is this project's landing log, the one that says what landed and what was
/// refused. Nice: it yields a contended core to the door (`isolation::background`, the level every background thread
/// here takes), and the git it runs inherits that. `wait` wakes immediately on stop.
pub fn forever<'scope, 'env>(
    s: &'scope Scope<'scope, 'env>,
    store: &'env Path,
    rooms: &'env Path,
    log: &'env Path,
    over: &'env (dyn Fn() -> bool + Sync),
    wait: &'env (dyn Fn(Duration) + Sync),
    say: &'env (dyn Fn(&str) + Sync),
) {
    let spawned = Builder::new().name("store-roll-up".into()).spawn_scoped(s, move || {
        fleetd_infra::isolation::background();
        // The marks of landed tips: read once at the start, then once in 24 passes. The log is 158 MB and 243,000 rows,
        // and the marks it speaks of turn 14 days old, so an hourly read was a whole log an hour for nothing. The look
        // texts may stay hourly: they are files of one room, not the log.
        let mut passes = 0u32;
        while !over() {
            pass(store, say);
            if passes % 24 == 0 {
                tidy(rooms, log, store, say);
            }
            passes = passes.wrapping_add(1);
            if over() {
                return;
            }
            wait(EVERY);
        }
    });
    if let Err(err) = spawned {
        say(&format!("the store roll-up did not start: {err}"));
    }
}

/// One tidy of what the engine leaves behind of itself, beside the roll-up: the look texts of land-rooms older than
/// [ROOMS_KEEP_MS], and the tip marks (`refs/asked/TIP`) of a tip that LANDED over [ASKED_KEEP_MS] ago, proved by main
/// holding the commit. A tip that still waits, is held read-first, or was refused keeps its mark, so its author may
/// enter it again. Nothing outside the engine's own `.git` is touched, and no ref but `refs/asked` is ever written or
/// taken.
pub fn tidy(rooms: &Path, log: &Path, store: &Path, say: &(dyn Fn(&str) + Sync)) {
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let asked_cut = now_ms.saturating_sub(ASKED_KEEP_MS);
    let mut taken = 0usize;
    let mut failed = 0usize;
    // The look texts: one file per look of a warm room, written under land-rooms (`far.rs` `Far::keep`). A look's words
    // are for the landing it fed; a week past it nobody reads them. `rooms.log` is the room's own running log, not a
    // look text, and is left as it is.
    for path in fleetd_infra::fs::regular_files(rooms).unwrap_or_default() {
        if path.extension().is_some_and(|x| x == "txt") && age_ms(&path).is_some_and(|age| age >= ROOMS_KEEP_MS) {
            match std::fs::remove_file(&path) {
                Ok(()) => taken += 1,
                Err(err) => {
                    failed += 1;
                    say(&format!("a look text could not be taken away ({}): {err}", path.display()));
                }
            }
        }
    }
    match asked_marks(store) {
        Err(why) => say(&format!("the tip marks of {} could not be read: {why}", store.display())),
        Ok(marks) => {
            let settled = settled_tips(log);
            let gone: Vec<&str> = marks
                .iter()
                .map(|tip| tip.as_str())
                .filter(|tip| settled.get(*tip).is_some_and(|at| *at < asked_cut) && on_main(store, tip))
                .collect();
            if !gone.is_empty() {
                match delete_marks(store, &gone) {
                    Ok(()) => taken += gone.len(),
                    Err(why) => {
                        failed += 1;
                        say(&format!("the tip marks of {} could not be taken away: {why}", store.display()));
                    }
                }
            }
        }
    }
    if taken > 0 {
        say(&format!("the tidy took away {taken} of its old look texts and tip marks"));
    }
    if failed > 0 {
        say(&format!("the tidy left {failed} of its old look texts or tip marks"));
    }
}

/// The tips that hold a mark under `refs/asked`, by the ref's own name.
fn asked_marks(store: &Path) -> Result<Vec<Oid>, String> {
    let ran = git(store, &["for-each-ref".as_ref(), "--format=%(refname)".as_ref(), "refs/asked".as_ref()])?;
    let mut tips = Vec::new();
    for line in ran.out_text().lines() {
        let Some(tip) = line.strip_prefix("refs/asked/") else { continue };
        if fleetd_infra::crypto::is_full_sha(tip) {
            if let Ok(oid) = Oid::try_from(tip.to_owned()) {
                tips.push(oid);
            }
        }
    }
    Ok(tips)
}

fn settled_tips(log: &Path) -> HashMap<String, u64> {
    let rows = log::read(log).unwrap_or_default();
    // By change id: the tip its ask named, and whether a landing put it on main.
    let mut asked: HashMap<String, String> = HashMap::new();
    let mut settled: HashMap<String, u64> = HashMap::new();
    for row in &rows {
        match &row.event {
            Event::Asked(c) => {
                asked.insert(c.id.0.clone(), c.tip.as_str().to_owned());
            }
            Event::Landed(l) => {
                if let Some(tip) = asked.get(l.change.0.as_str()) {
                    settled.insert(tip.clone(), row.at_ms);
                }
            }
            _ => {}
        }
    }
    settled
}

/// Whether `store`'s main holds `tip` (a landing can be taken out again, so the log's word alone is not the proof).
/// A store with no `refs/heads/main` proves nothing, and the mark stays: keeping is the safe side. The exit status is
/// the answer, not the spawn: `git` returns Ok even when merge-base says "not an ancestor" with exit 1.
fn on_main(store: &Path, tip: &str) -> bool {
    git(store, &["merge-base".as_ref(), "--is-ancestor".as_ref(), tip.as_ref(), "refs/heads/main".as_ref()]).map(|ran| ran.ok()).unwrap_or(false)
}

/// Takes the marks of `tips` in one `git update-ref --stdin`.
fn delete_marks(store: &Path, tips: &[&str]) -> Result<(), String> {
    let mut stdin = String::new();
    for tip in tips {
        stdin.push_str(&format!("delete refs/asked/{tip}\n"));
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT).arg("-C").arg(store).arg("update-ref").arg("--stdin");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"] {
        cmd.env_remove(name);
    }
    let ran = fleetd_infra::child::bounded(&mut cmd, Some(stdin.as_bytes()), GIT_WALL).map_err(|e| format!("git: {e}"))?;
    if ran.ok() {
        Ok(())
    } else {
        Err(format!("git update-ref failed: {}", ran.err_text().trim()))
    }
}

/// One git call on this engine's own store, with the quiet global options and the env a landing copy must not inherit.
fn git(store: &Path, args: &[&std::ffi::OsStr]) -> Result<fleetd_infra::child::Bounded, String> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT).arg("-C").arg(store).args(args);
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"] {
        cmd.env_remove(name);
    }
    fleetd_infra::child::bounded(&mut cmd, None, GIT_WALL).map_err(|e| format!("git: {e}"))
}

/// A file's age against the wall, in milliseconds. None when it cannot be read.
fn age_ms(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let now = SystemTime::now();
    now.duration_since(modified).map(|d| d.as_millis() as u64).ok()
}
