//! A gc step's input witness (gen3 fleetd/gcloop.py Owner.witness): a digest of what the step's verdicts read, so a
//! scheduled pass skips a step whose inputs read as they did at its last run (gc_loop.rs `skip`), for at most
//! `gcloop.max_skip_s`. None is unknown, and an unknown witness runs the step.
//!
//! WHICH STEPS HAVE ONE. The retention table, retire-rooms and pack-index, as gen3 digests them. The others answer None and
//! run every pass: ledger-verify (equal metadata is no proof of content, gen3's own rule); work-gc, whose verdicts are cached room
//! by room against their own witnesses in duty 8 (fleetd_tasks::workgc); trash-reap, whose pass also keeps the disk's fill
//! history and writes the reviewed manifest; and the steps that only read and report.
//!
//! WHAT A DIGEST READS, AND NO MORE. Names, not directory stamps: every cursor write renames a temp file into
//! state/cursor, which moves the directory's mtime and no verdict. Of a directory other writers share, only the names a
//! finder reads. Of the live sessions, only those a cursor or a latch here names. The roster by its seats and the sessions
//! each remembers (the file is rewritten at every presence beat), the retired index by stamp, a budgeted file by whether
//! it is over its bound. A verdict that moves with the clock alone waits at most `gcloop.max_skip_s`.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde_json::{json, Value};

use crate::gc_retain::{latch_key, latch_match, orphan_lock_aged, room_key_path, seat_key, sessions_of, slug, Ctx, ADOPTING_PREFIX,
    CURSOR_MARK, RENAME_JOURNAL, RETIRED_INDEX, TXN_PREFIX};

/// The digest of `step`'s inputs, None when it has none or one did not read. `live` (whether the step would move anything) is
/// an input too: a gate turned on since the last run must run the step.
pub fn of(step: &str, ctx: &Ctx, live: bool, idle_days: Option<f64>) -> Option<String> {
    let parts = match step {
        "retention" => retention(ctx)?,
        "retire-rooms" => retire_rooms(ctx, idle_days)?,
        "pack-index" => {
            let repos = crate::gc_work::repos(ctx.settings, &ctx.global_dir, &ctx.fab_global).ok()?;
            crate::gc_packs::witness(&repos.roots, &crate::gc_loop::run_git).ok()?
        }
        _ => return None,
    };
    let text = json!([step, live, ctx.setting("gc.protected_paths"), parts]).to_string();
    Some(fleetd_infra::crypto::sha256_hex(text.as_bytes())[..24].to_owned())
}

/// The sorted names in `dir` that `keep` takes, temp files never; Null when the directory is absent.
fn names(dir: &Path, mut keep: impl FnMut(&str) -> bool) -> Value {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Value::Null,
        Err(e) => return json!(format!("unreadable: {e}")),
    };
    let mut got: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.ends_with(".tmp") && keep(n)).collect();
    got.sort();
    json!(got)
}

/// A file's identity, mtime and size; Null when it is absent.
fn stamp(path: &Path) -> Value {
    match fs::metadata(path) {
        Ok(md) => json!([md.dev(), md.ino(), md.mtime(), md.mtime_nsec(), md.size()]),
        Err(e) if e.kind() == ErrorKind::NotFound => Value::Null,
        Err(e) => json!(format!("unreadable: {e}")),
    }
}

/// A budgeted file's identity and whether it is over `bound`: an append moves no verdict until it crosses the bound.
fn over(path: &Path, bound: Option<u64>) -> Value {
    match fs::metadata(path) {
        Ok(md) => json!([md.dev(), md.ino(), bound.is_none_or(|b| md.size() > b)]),
        Err(_) => stamp(path),
    }
}

/// Each rostered seat's key and, for the retention table, the sessions its row remembers.
fn roster(ctx: &Ctx, sessions: bool) -> Option<Value> {
    let mut out: Vec<(String, Vec<String>)> = ctx.roster_rows().ok()?.iter().map(|(seat, row)| {
        let held = row.as_object().filter(|_| sessions).map(sessions_of).unwrap_or_default();
        (seat_key(seat), held.into_iter().collect())
    }).collect();
    out.sort();
    Some(json!(out))
}

fn retention(ctx: &Ctx) -> Option<Value> {
    let chat = &ctx.chat_dir;
    let (mut sids, mut latches) = (BTreeSet::new(), BTreeSet::new());
    let locks = ctx.chat_state("lock");
    let all = |_: &str| true;
    let listed = json!([
        names(chat, |n| match latch_match(n) {
            Some(key) => {
                latches.insert(key);
                true
            }
            None => n.ends_with(".lock") || n.ends_with(".jsonl") || n.contains(CURSOR_MARK)
                || [".scan.", ".seen.", TXN_PREFIX, ADOPTING_PREFIX].iter().any(|p| n.starts_with(p)),
        }),
        names(&ctx.chat_state("cursor"), |n| {
            if let Some((_, rest)) = n.split_once(CURSOR_MARK).filter(|_| !n.ends_with(".lock")) {
                sids.insert(rest.split_once('.').map(|(_, sid)| sid.chars().take(8).collect::<String>()).unwrap_or_default());
            }
            true
        }),
        // A lock moves a verdict only once it has aged: the operation locks minted on every use move none until then.
        names(&locks, |n| orphan_lock_aged(ctx, &locks.join(n))),
        names(&ctx.chat_state("meld"), all),
        names(&chat.join("state"), |n| n.starts_with(ADOPTING_PREFIX)),
        names(&ctx.state(&[]), |n| n.starts_with("drift-snapshot")),
        names(&ctx.state(&["inject-seen"]), all),
        names(&ctx.state(&["reflex-state"]), all),
        names(&ctx.cache(&[]), |n| n.starts_with("store-cache-") || n.starts_with("keepalive-log")),
        names(&ctx.cache(&["gitfacts"]), all),
        names(&ctx.cache(&["config-backups"]), all),
        names(&ctx.cache(&["skills-trash"]), all),
    ]);
    let budgets = ["gcloop.size_budgets", "gcloop.age_budgets", "gcloop.count_budgets"].map(|k| ctx.setting(k));
    let bound = |stream: &str| budgets[0].get(stream).and_then(Value::as_u64);
    let sized: Vec<Value> = [
        ("inject-ledger", ctx.state(&["inject-ledger.jsonl"])), ("coinages", ctx.state(&["coinages.json"])),
        ("prompt-census", ctx.state(&["prompt-census.json"])), ("keepalive-log", ctx.cache(&["keepalive-log.jsonl"])),
        ("native-usage-history", ctx.cache(&["native-usage-history.jsonl"])), ("mints", ctx.cache(&["mints.jsonl"])),
        ("events", ctx.fab_state("events.jsonl")), ("attest-queue", ctx.fab_state("attest-queue.jsonl")),
    ].iter().map(|(stream, path)| over(path, bound(stream))).collect();
    let live = ctx.live().ok()?;
    let held = live.full.iter().map(|s| latch_key(s)).collect::<BTreeSet<_>>();
    Some(json!([
        listed, roster(ctx, true)?, stamp(&chat.join(RENAME_JOURNAL)), stamp(&ctx.journal_dir().join(RETIRED_INDEX)), sized, budgets,
        sids.intersection(&live.sid8).collect::<Vec<_>>(),
        live.pairs.iter().filter(|(_, sid)| sids.contains(sid)).collect::<Vec<_>>(),
        sids.intersection(&live.anyseat).collect::<Vec<_>>(),
        latches.intersection(&held).collect::<Vec<_>>(),
    ]))
}

/// Only a room past the shorter bound: a new meld or a post to a live one moves no verdict, and the time a young room could
/// first cross a bound is the step's own `due`.
fn retire_rooms(ctx: &Ctx, idle_days: Option<f64>) -> Option<Value> {
    let closed_days = ctx.number("gcloop.finished_meld_idle_days");
    let idle_days = idle_days.unwrap_or_else(|| ctx.number("gcloop.room_idle_days"));
    let young = ctx.now - closed_days.min(idle_days) * crate::gc_rooms::DAY;
    let rooms: Vec<Value> = crate::gc_rooms::list_rooms(&ctx.chat_dir).into_iter().filter(|r| crate::gc_rooms::meld_room(r)).filter_map(|room| {
        let log = room_key_path(&ctx.chat_dir, &slug(&room));
        let fresh = fs::metadata(&log).is_ok_and(|md| md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9 > young);
        (!fresh).then(|| json!([room, stamp(&log)]))
    }).collect();
    Some(json!([rooms, idle_days, closed_days, roster(ctx, false)?]))
}
