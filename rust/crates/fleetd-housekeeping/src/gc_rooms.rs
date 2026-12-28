//! Retire idle meld rooms off the live bus: the resident gc loop's `retire-rooms` step.
//!
//! ARCHIVE FIRST, THEN THE TRASH. Under the room's append lock and the cursor closure (topology, the room's cursor lock,
//! each seat estate with a cursor here, the room's transaction lock), idleness is re-proven, the room's log, its plain
//! siblings, its meld snapshots and its ack records are copied to <journal>/retired-rooms/<key>[.<stamp>]/ and fsynced, the
//! index that stops the restore from bringing the room back is written and fsynced, and only then does each bus copy and
//! each cursor of the room move into the pass's trash. The room's standalone locks stay; `chat-room-locks` takes them.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::gc_retain::{listing, parse_cursor_path, read_json, room_key_path, seat_key, slug, Ctx, PutError, Trash, MELD_MARK, RETIRED_INDEX};

pub const DAY: f64 = 86400.0;
pub const RETIRE_PREFIX: &str = "meld-";
pub const KEEP_PREFIX: &str = "meld-0-standing-";
pub const ARCHIVE_DIR: &str = "retired-rooms";
pub const ACKS_EXT: &str = ".acks.jsonl";
/// A refusal that is the re-proof doing its job, not an error of the pass.
pub const REPROVE_KEPT: [&str; 3] = ["posted to since the scan", "the meld is no longer finished", "room is already gone"];

fn open_regular_read(path: &Path) -> io::Result<File> {
    let f = fleetd_infra::fs::open_no_follow(path, OpenOptions::new().read(true), true)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(f)
}

/// Every object row of a room log; None when it cannot be opened.
pub fn rows(path: &Path) -> Option<Vec<Map<String, Value>>> {
    let f = open_regular_read(path).ok()?;
    let mut out = Vec::new();
    for line in BufReader::new(f).split(b'\n').map_while(Result::ok) {
        if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line)) {
            out.push(m);
        }
    }
    Some(out)
}

pub fn is_pair_room(room: &str) -> bool {
    let lower = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if let Some(rest) = room.strip_prefix("meld-0-pair-") {
        return (1..=48).contains(&rest.len()) && rest.chars().all(|c| lower(c) || c == '-');
    }
    if room.starts_with("meld-") || room.starts_with("dm-") {
        return false;
    }
    let Some((head, n)) = room.rsplit_once('-') else { return false };
    let num = !n.is_empty() && n.len() <= 9 && n.starts_with(|c: char| ('1'..='9').contains(&c)) && n.chars().all(|c| c.is_ascii_digit());
    let first = head.chars().next().is_some_and(lower);
    let last = head.chars().last().is_some_and(lower);
    num && first && last && head.len() <= 16 && head.chars().all(|c| lower(c) || c == '-')
}

pub fn meld_room(room: &str) -> bool {
    room.starts_with(RETIRE_PREFIX) || is_pair_room(room)
}

/// Every party of the newest round closed its side; unknown is not finished.
pub fn finished(rows: &[Map<String, Value>]) -> bool {
    !rows.is_empty() && fleetd_chat::meld::finished(rows.to_vec())
}

/// A standing room stays while both of its pair are seats the roster knows; unreadable or not two members keeps.
pub fn standing_kept(ctx: &Ctx, room: &str) -> bool {
    let key = slug(room);
    let carries = read_json(&ctx.chat_dir.join(format!("{key}.standing-carry.json")));
    let carried: Option<Vec<Value>> = match carries {
        None => None,
        Some(Value::Array(a)) => Some(a),
        Some(_) => return true,
    };
    let got = rows(&room_key_path(&ctx.chat_dir, &key)).unwrap_or_default();
    let pair = fleetd_chat::meld::standing_pair(&got, carried.as_deref());
    if pair.len() != 2 {
        return true;
    }
    let rostered = ctx.rostered_keys();
    let known = |name: &str| {
        let bare = name.trim_start_matches('@');
        if bare.starts_with('-') {
            return false;
        }
        match &rostered {
            None => true,
            Some(keys) if keys.is_empty() => true,
            Some(keys) => keys.contains(&seat_key(bare)),
        }
    };
    pair.iter().all(|p| known(p))
}

/// Room names with a log beside the rooms (DM lanes live under dm/ and are never meld rooms).
pub fn list_rooms(chat_dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = listing(chat_dir).into_iter()
        .filter(|n| n.ends_with(".jsonl") && !n.starts_with('.') && chat_dir.join(n).is_file())
        .map(|n| n[..n.len() - ".jsonl".len()].to_string())
        .collect();
    out.sort();
    out
}

fn mtime_f(md: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9
}

/// One room past a bound: (room, idle seconds, the bound in days, whether its meld finished).
pub type Retirable = (String, f64, f64, bool);

/// The rooms past a bound and the earliest time another room could cross one.
pub fn retirable(ctx: &Ctx, idle_days: f64, closed_days: f64) -> (Vec<Retirable>, Option<f64>) {
    let (mut out, mut due) = (Vec::new(), None::<f64>);
    for room in list_rooms(&ctx.chat_dir) {
        if !meld_room(&room) {
            continue;
        }
        let log = room_key_path(&ctx.chat_dir, &slug(&room));
        let Ok(md) = fs::metadata(&log) else { continue };
        let mtime = mtime_f(&md);
        let idle = ctx.now - mtime;
        if room.starts_with(KEEP_PREFIX) && standing_kept(ctx, &room) {
            continue;
        }
        if idle >= idle_days * DAY {
            out.push((room, idle, idle_days, false));
            continue;
        }
        let crossing = if idle >= closed_days * DAY {
            let read = rows(&log).unwrap_or_default();
            if finished(&read) {
                out.push((room, idle, closed_days, true));
                continue;
            }
            mtime + idle_days * DAY
        } else {
            mtime + closed_days * DAY
        };
        due = Some(due.map_or(crossing, |d| d.min(crossing)));
    }
    (out, due)
}

fn epoch_ts(epoch: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(epoch.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default()
}

fn through(path: &Path, mtime: f64) -> String {
    let mut best: Option<String> = None;
    for row in rows(path).unwrap_or_default() {
        if let Some(Value::String(ts)) = row.get("ts") {
            if best.as_ref().is_none_or(|b| ts > b) {
                best = Some(ts.clone());
            }
        }
    }
    best.unwrap_or_else(|| epoch_ts(mtime))
}

// writes: fleet's own
fn copy_durable(src: &Path, dest: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fleetd_infra::fs::open_no_follow(src, OpenOptions::new().read(true), true)?;
    let src_meta = f.metadata()?;
    if !src_meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "archive source is not a regular file"));
    }
    let src_len = src_meta.len();
    let nonce = fleetd_infra::crypto::random_bytes::<8>()
        .map(|b| fleetd_infra::crypto::hex_encode(&b))
        .map_err(io::Error::other)?;
    let base = dest.file_name().and_then(|n| n.to_str()).unwrap_or("archive");
    let tmp = dest.with_file_name(format!(".{base}.tmp.{nonce}"));
    let wrote = (|| -> io::Result<()> {
        let mut g = fleetd_infra::fs::open_no_follow(
            &tmp,
            OpenOptions::new().write(true).create_new(true).mode(0o600),
            false,
        )?;
        io::copy(&mut f, &mut g)?;
        g.flush()?;
        g.sync_all()
    })();
    if let Err(e) = wrote {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if fs::symlink_metadata(dest)?.len() != src_len {
        return Err(io::Error::other(format!("archive copy of {} is short",
                                            src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())));
    }
    Ok(())
}

// writes: fleet's own
fn record(journal: &Path, room: &str, entry: Value) -> io::Result<()> {
    // Lock the journal directory inode itself rather than a sidecar `.lock` file so concurrent
    // writers serialize without leaving extra files in `journal/` (duty 13 `gc_mounted` parity).
    let _guard = fleetd_infra::fs::LockGuard::dir_until(
        journal,
        std::time::Instant::now() + std::time::Duration::from_secs(10),
        std::time::Duration::from_millis(5),
    )?;
    let path = journal.join(RETIRED_INDEX);
    let mut index = match read_json(&path) {
        Some(Value::Object(m)) if m.get("rooms").is_some_and(Value::is_object) => m,
        _ => {
            let mut m = Map::new();
            m.insert("v".into(), json!(1));
            m.insert("rooms".into(), json!({}));
            m
        }
    };
    if let Some(Value::Object(rooms)) = index.get_mut("rooms") {
        rooms.insert(room.to_string(), entry);
    }
    let body = format!("{}\n", fleetd_infra::pyjson::dumps_value(&Value::Object(index), Some(2), false));
    fleetd_infra::fs::replace_atomic(
        &path,
        body.as_bytes(),
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    )
    .map_err(io::Error::other)
}

fn room_cursors(ctx: &Ctx, key: &str) -> Vec<PathBuf> {
    let dir = ctx.chat_state("cursor");
    listing(&dir).into_iter().filter(|n| n.contains(key))
        .filter_map(|n| parse_cursor_path(&dir.join(&n))).filter(|c| c.room == key).map(|c| c.path).collect()
}

/// What lies beside a room's log and goes with it: its sidecar files, its meld records and its ack log.
fn beside(ctx: &Ctx, key: &str, base: &str) -> (Vec<String>, Vec<String>, Option<PathBuf>) {
    let root = &ctx.chat_dir;
    let mut siblings: Vec<String> = listing(root).into_iter()
        .filter(|n| n.starts_with(&format!("{key}.")) && *n != base && !n.ends_with(".lock")
            && parse_cursor_path(&root.join(n)).is_none() && root.join(n).is_file())
        .collect();
    siblings.sort();
    let mut melds: Vec<String> = listing(&ctx.chat_state("meld")).into_iter()
        .filter(|n| n.contains(MELD_MARK) && n.ends_with(".json") && n.split(MELD_MARK).next() == Some(key))
        .collect();
    melds.sort();
    let acks = ctx.chat_state("ack").join(format!("{key}.jsonl"));
    (siblings, melds, acks.is_file().then_some(acks))
}

/// What one retired room left.
pub struct Retired {
    pub archive: PathBuf,
    pub cursors: usize,
}

/// The chat locks retire-rooms holds: the room's append lock and the cursor closure with estates (duty 9's own).
pub struct Locks<'s> {
    pub store: &'s fleetd_chat::ChatStore,
}

fn chat_err(e: fleetd_chat::ChatError) -> String {
    e.to_string()
}

/// Archive one idle meld room off the live bus. -> Ok(report) or Err(refusal).
pub fn retire_room(ctx: &Ctx, room: &str, trash: &mut Trash, idle_days: f64, closed: bool, locks: &Locks) -> Result<Retired, String> {
    if !meld_room(room) {
        return Err("not a meld room".into());
    }
    if room.starts_with(KEEP_PREFIX) && standing_kept(ctx, room) {
        return Err("a pair's standing room stays open while both of its pair are seats".into());
    }
    let key = slug(room);
    let root = ctx.chat_dir.clone();
    let src = room_key_path(&root, &key);
    if let Some(said) = crate::prune::refusal(&src, Some(ctx.settings.words("gc.protected_paths").as_slice())) {
        return Err(said);
    }
    let _room = locks.store.room_lock(room).map_err(chat_err)?;
    for _ in 0..3 {
        let listed = room_cursors(ctx, &key);
        let _closure = fleetd_chat::cursor::closure(locks.store, &listed, true).map_err(chat_err)?;
        let cursors = room_cursors(ctx, &key);
        let (mut a, mut b) = (cursors.clone(), listed.clone());
        a.sort();
        a.dedup();
        b.sort();
        b.dedup();
        if a != b {
            continue;
        }
        let md = match fs::metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err("room is already gone".into()),
            Err(e) => return Err(format!("{}: {}", crate::py_exc_name(&e), crate::py_os_error(&e, Some(&src.to_string_lossy())))),
        };
        let mtime = mtime_f(&md);
        if ctx.now - mtime < idle_days * DAY {
            return Err("posted to since the scan".into());
        }
        if closed && !finished(&rows(&src).unwrap_or_default()) {
            return Err("the meld is no longer finished".into());
        }
        let base = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mdir = ctx.chat_state("meld");
        let (siblings, melds, acks) = beside(ctx, &key, &base);
        let mut archived: Vec<(PathBuf, String)> = vec![(root.clone(), base.clone())];
        archived.extend(siblings.iter().map(|n| (root.clone(), n.clone())));
        archived.extend(melds.iter().map(|n| (mdir.clone(), n.clone())));
        let thru = through(&src, mtime);
        let journal = ctx.journal_dir();
        let mut dest = journal.join(ARCHIVE_DIR).join(&key);
        if dest.exists() {
            dest = PathBuf::from(format!("{}.{}", dest.display(), crate::gc_retain::stamp_of(ctx.now)));
        }
        let io_err = |e: io::Error| format!("{}: {}", crate::py_exc_name(&e), crate::py_os_error(&e, None));
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dest).map_err(io_err)?;
        for (dir, name) in &archived {
            copy_durable(&dir.join(name), &dest.join(name)).map_err(io_err)?;
        }
        if let Some(a) = &acks {
            copy_durable(a, &dest.join(format!("{key}{ACKS_EXT}"))).map_err(io_err)?;
        }
        fleetd_infra::fs::sync_dir(&dest).map_err(io_err)?;
        let rel = dest.strip_prefix(&journal).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| dest.to_string_lossy().into_owned());
        record(&journal, room, json!({"through": thru, "retired_at": epoch_ts(ctx.now), "archive": rel, "bytes": md.len()})).map_err(io_err)?;
        let stream = "retire-rooms";
        let put = |trash: &mut Trash, p: &Path| -> Result<bool, String> {
            match trash.put(p, stream) {
                Ok(_) => Ok(true),
                Err(PutError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.to_string()),
            }
        };
        let mut moving: Vec<PathBuf> = siblings.iter().map(|n| root.join(n)).collect();
        moving.extend(melds.iter().map(|n| mdir.join(n)));
        moving.push(src.clone());
        for p in &moving {
            put(trash, p)?;
        }
        if let Some(a) = &acks {
            put(trash, a)?;
        }
        let mut moved = 0;
        for p in &cursors {
            if put(trash, p)? {
                moved += 1;
            }
        }
        return Ok(Retired { archive: dest, cursors: moved });
    }
    Err("cursors kept being minted while the locks were taken".into())
}

/// One retire-rooms pass's answer.
#[derive(Default)]
pub struct RunOut {
    pub lines: Vec<String>,
    pub acts: Vec<(String, String)>,
    pub would: Vec<(String, String)>,
    pub errors: usize,
    /// (room, why) for each room that would not retire; the others still did.
    pub failed: Vec<(String, String)>,
    pub due: Option<f64>,
}

fn s(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Days a meld room sits idle before `retire-rooms` archives it.
pub(crate) const ROOM_IDLE_DAYS: f64 = 7.0;
/// Days a finished meld room sits quiet before `retire-rooms` archives it.
pub(crate) const FINISHED_MELD_IDLE_DAYS: f64 = 1.0;

pub fn run(ctx: &Ctx, trash: &mut Trash, apply: bool, locks: &Locks, idle_days: Option<f64>) -> RunOut {
    let idle_days = idle_days.unwrap_or(ROOM_IDLE_DAYS);
    let closed_days = FINISHED_MELD_IDLE_DAYS;
    let (rooms, due) = retirable(ctx, idle_days, closed_days);
    let mut out = RunOut { due, ..RunOut::default() };
    if rooms.is_empty() {
        out.lines.push(format!("fleet chat retire-rooms: no meld room has been idle {} days, and no finished meld quiet {} — nothing to retire",
                               crate::py_g(idle_days), crate::py_g(closed_days)));
        return out;
    }
    if !apply {
        for (room, idle, _bound, done) in &rooms {
            out.would.push(("retire".into(), room.clone()));
            out.lines.push(format!("  would retire  {room}  (idle {}d{})", (idle / DAY).floor() as i64, if *done { ", meld finished" } else { "" }));
            let key = slug(room);
            let base = room_key_path(&ctx.chat_dir, &key).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let (siblings, melds, acks) = beside(ctx, &key, &base);
            let with = siblings.into_iter().chain(melds).map(PathBuf::from).chain(acks).chain(room_cursors(ctx, &key));
            out.lines.extend(with.filter_map(|p| Some(format!("    with it: {}", p.file_name()?.to_string_lossy()))));
        }
        out.lines.push(format!("fleet chat retire-rooms: {} meld room{} would be archived to {} — nothing touched",
                               rooms.len(), s(rooms.len()), ctx.journal_dir().join(ARCHIVE_DIR).display()));
        return out;
    }
    let (mut done, mut cursors) = (0usize, 0usize);
    for (room, _idle, bound, was_finished) in &rooms {
        match retire_room(ctx, room, trash, *bound, *was_finished, locks) {
            Err(why) => {
                if !REPROVE_KEPT.contains(&why.as_str()) {
                    out.errors += 1;
                    out.failed.push((room.clone(), why.clone()));
                }
                out.lines.push(format!("  KEPT     {room}  ({why})"));
            }
            Ok(got) => {
                done += 1;
                cursors += got.cursors;
                out.acts.push(("retire".into(), room.clone()));
                out.lines.push(format!("  retired  {room}  -> {} ({} cursor{})", got.archive.display(), got.cursors, s(got.cursors)));
            }
        }
    }
    out.lines.push(format!("fleet chat retire-rooms: retired {done} room{}, moved {cursors} cursor{} to the trash", s(done), s(cursors)));
    out
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::{Arc, Barrier};

    fn scratch(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "audit11-gc-rooms-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_durable_and_record_refuse_tmp_symlinks() {
        let dir = scratch("symlinks");
        let src = dir.join("room.jsonl");
        let dest = dir.join("archived.jsonl");
        let victim1 = dir.join("victim1.txt");
        let victim2 = dir.join("victim2.txt");
        fs::write(&src, b"{\"id\":1}\n").unwrap();
        fs::write(&victim1, b"SENTINEL1").unwrap();
        fs::write(&victim2, b"SENTINEL2").unwrap();
        symlink(&victim1, PathBuf::from(format!("{}.tmp", dest.display()))).unwrap();
        let idx_path = dir.join(RETIRED_INDEX);
        symlink(&victim2, PathBuf::from(format!("{}.{}.tmp", idx_path.display(), std::process::id()))).unwrap();

        copy_durable(&src, &dest).unwrap();
        assert_eq!(fs::read_to_string(&victim1).unwrap(), "SENTINEL1", "copy_durable must not follow predictable .tmp symlink");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "{\"id\":1}\n");

        record(&dir, "#meld-a", json!({"bytes": 9})).unwrap();
        assert_eq!(fs::read_to_string(&victim2).unwrap(), "SENTINEL2", "record must not follow predictable .<pid>.tmp symlink");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_record_preserves_every_retired_room_entry() {
        let dir = scratch("concurrent-record");
        let n = 8usize;
        let barrier = Arc::new(Barrier::new(n));
        let mut handles = Vec::new();
        for i in 0..n {
            let b = Arc::clone(&barrier);
            let d = dir.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                record(&d, &format!("#meld-room-{i}"), json!({"bytes": i})).expect("concurrent record must succeed");
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let doc = read_json(&dir.join(RETIRED_INDEX)).expect("retired.json must remain valid JSON");
        let rooms = doc.get("rooms").and_then(Value::as_object).expect("rooms object");
        assert_eq!(rooms.len(), n, "concurrent record() must not lose rooms via unlocked read-modify-write or tmp collision");
        assert!(
            !dir.join(format!("{RETIRED_INDEX}.lock")).exists(),
            "record() must not leave a lock file inside journal/",
        );
        let mut entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![RETIRED_INDEX.to_string()],
            "record() must leave only retired-rooms.json inside journal/",
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
