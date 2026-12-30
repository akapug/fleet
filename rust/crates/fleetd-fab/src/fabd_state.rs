//! `fleetd tick fabd_node state ...`: fabd's state root moves, exports and imports, each with its proof.
//!
//! A site whose root still sits elsewhere moves it once with `state move`; a hub move carries it with `state
//! export` on the old hub and `state import` on the new one.
//!
//! Every verb that touches the store refuses unless fabd is quiesced: no job DISPATCHED, RUNNING or CANCEL_REQUESTED and
//! every node held (`fab maint`), read from the store itself. It holds `<root>/.follow.lock`, so no fabd-node pass restarts
//! fabd mid-act, stops the writer (`fleet-fabd`), checkpoints each sqlite store's WAL (TRUNCATE), and proves every
//! table's row count, jobs by state and `PRAGMA integrity_check` equal before and after.
//!
//!   state plan   --fleet-home H                    the root, the unit's --state-root, the last move, quiesced or not
//!   state move   --fleet-home H [--to DIR] [--apply]  rename the configured root to DIR (default the shipped root) and
//!   leave a link at the old path; fabd starts again on the same unit
//!   state back   --fleet-home H [--apply]          the move's down path: remove the link, rename the tree back
//!   state export --fleet-home H --to DIR [--restart]  VACUUM INTO of every sqlite store, a tar of the rest and
//!   manifest.json (counts and sha256); fabd stays stopped unless --restart
//!   state import --fleet-home H --from DIR [--start]  verify the manifest, restore into the configured root (never over
//!   one), prove the counts and that every node is still held; --start
//!   starts fabd, fail-closed behind those holds
//!   state shrink --fleet-home H [--apply]           the one VACUUM that gives fabd's freed pages back to the disk, at a
//!   planned restart: quiesced, it stops fabd, checkpoints, VACUUMs,
//!   proves every table's rows and integrity equal, starts fabd again and
//!   leaves the sizes before and after on the ledger; under 64 MiB free
//!   there is nothing to reclaim
//!
//! Each act appends one row to `<global>/store-moves.jsonl`, the ledger scripts/store-home-move kept for this store.

use crate::fabd_node::{self as node, Conf};
use fleetd_infra::child::capped;
use fleetd_infra::crypto::Sha256Running;
use fleetd_infra::fs::{open_no_follow, LockGuard};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const MOVE_NAME: &str = "fabd-state";
const LEDGER: &str = "store-moves.jsonl";
const MANIFEST: &str = "manifest.json";
const REST_TAR: &str = "rest.tar";
const EXPORT_SCHEMA: &str = "fabd-state-export/1";
const IN_FLIGHT: &str = "'DISPATCHED','RUNNING','CANCEL_REQUESTED'";
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";
const STORE_SUFFIXES: &[&str] = &[".sqlite3", ".sqlite", ".db"];
const SIDE_SUFFIXES: &[&str] = &["-wal", "-shm", "-journal"];
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(25);
const TAR_TIMEOUT: Duration = Duration::from_secs(4 * 3600);
const UNIT_TIMEOUT_S: u64 = 300;
pub(crate) const USAGE: &str = "usage: fabd_node state {plan,move,back,export,import,shrink} --fleet-home H [--to DIR] [--from DIR] [--apply] [--restart] [--start]";

struct Site {
    conf: Conf,
    home: PathBuf,
    root: PathBuf,
    unit: String,
}

type Say<'a> = &'a mut dyn FnMut(&str);

fn site(home: &Path) -> Result<Site, String> {
    let conf = node::load_settings(home)?;
    if node::conf_str(&conf, "fabd_node.front_host").is_empty() {
        return Err("fabd-state: fabd_node.front_host is empty: these verbs run on the host whose disk holds fabd's state, beside the front".into());
    }
    let root = PathBuf::from(node::conf_str(&conf, "fabd_node.root"));
    if !root.is_absolute() {
        return Err(format!("fabd-state: fabd_node.root is {}, not an absolute path", root.display()));
    }
    let unit = node::FRONT_UNIT.to_string();
    Ok(Site { conf, home: home.to_path_buf(), root, unit })
}

fn db_of(root: &Path) -> PathBuf { root.join("state").join(crate::sqlite_store::FABD_DB_FILE_NAME) }
fn shown(p: &Path) -> String { p.display().to_string() }
fn exists_any(p: &Path) -> bool { fs::symlink_metadata(p).is_ok() }
fn sq(e: rusqlite::Error) -> String { e.to_string() }

// ---------------------------------------------------------------------------
// The store: read-only proof (quiesce, counts, integrity) and the WAL checkpoint
// ---------------------------------------------------------------------------

fn open_ro(db: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| format!("opening {} read-only: {e}", db.display()))
}

fn strings(conn: &Connection, sql: &str, arg: Option<i64>) -> Result<Vec<String>, String> {
    let mut st = conn.prepare(sql).map_err(sq)?;
    let rows = match arg {
        Some(a) => st.query_map([a], |r| r.get::<_, String>(0)).map_err(sq)?.collect::<Result<Vec<_>, _>>(),
        None => st.query_map([], |r| r.get::<_, String>(0)).map_err(sq)?.collect::<Result<Vec<_>, _>>(),
    };
    rows.map_err(sq)
}

/// What keeps fabd from being quiesced, read from its store: jobs in flight, and nodes with no hold in force (`until`
/// past now, as sqlite_store.rs reads holds). Empty: quiesced.
pub(crate) fn quiesce_findings(db: &Path, now_s: i64) -> Result<Vec<String>, String> {
    let conn = open_ro(db)?;
    let mut out = Vec::new();
    let jobs = strings(&conn, &format!("SELECT project_id||'/'||job_id||' '||state FROM jobs WHERE state IN ({IN_FLIGHT}) ORDER BY 1"), None)
        .map_err(|e| format!("reading jobs in {}: {e}", db.display()))?;
    if !jobs.is_empty() {
        out.push(format!("{} jobs in flight ({}{})", jobs.len(), jobs.iter().take(5).cloned().collect::<Vec<_>>().join(", "), if jobs.len() > 5 { ", ..." } else { "" }));
    }
    let unheld = strings(
        &conn,
        "SELECT n.executor_id||'/'||n.node_id FROM nodes n WHERE NOT EXISTS (SELECT 1 FROM node_holds h \
         WHERE h.executor_id = n.executor_id AND h.node_id = n.node_id AND h.until > ?1) ORDER BY 1",
        Some(now_s),
    )
    .map_err(|e| format!("reading node holds in {}: {e}", db.display()))?;
    if !unheld.is_empty() {
        out.push(format!("nodes not held: {} (hold each with fab maint NODE HOURS REASON)", unheld.join(", ")));
    }
    Ok(out)
}

/// Every table's row count, jobs by state, and integrity_check: the numbers a move, an export and an import prove equal.
pub(crate) fn measure(db: &Path) -> Result<Value, String> {
    let conn = open_ro(db)?;
    let names = strings(&conn, "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name", None)
        .map_err(|e| format!("listing tables in {}: {e}", db.display()))?;
    let mut tables = Map::new();
    for name in &names {
        let n: i64 = conn.query_row(&format!("SELECT count(*) FROM \"{}\"", name.replace('"', "\"\"")), [], |r| r.get(0))
            .map_err(|e| format!("counting {name} in {}: {e}", db.display()))?;
        tables.insert(name.clone(), json!(n));
    }
    let mut by_state = Map::new();
    if tables.contains_key("jobs") {
        let mut st = conn.prepare("SELECT state, count(*) FROM jobs GROUP BY state ORDER BY state").map_err(sq)?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).map_err(sq)?;
        for row in rows { let (k, v) = row.map_err(sq)?; by_state.insert(k, json!(v)); }
    }
    let integrity = strings(&conn, "PRAGMA integrity_check", None).map_err(|e| format!("integrity_check of {}: {e}", db.display()))?.join("; ");
    Ok(json!({ "tables": tables, "jobs_by_state": by_state, "integrity": integrity }))
}

fn checkpoint(db: &Path) -> Result<(), String> {
    let conn = Connection::open(db).map_err(|e| format!("opening {}: {e}", db.display()))?;
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0)).map_err(|e| format!("checkpointing {}: {e}", db.display()))?;
    if busy != 0 { return Err(format!("checkpointing {}: busy, something still holds the store open", db.display())); }
    Ok(())
}

fn one_line(v: &Value) -> String {
    let tables = v["tables"].as_object().map_or(0, Map::len);
    let rows: i64 = v["tables"].as_object().map_or(0, |m| m.values().filter_map(Value::as_i64).sum());
    format!("{tables} tables, {rows} rows, jobs {}, integrity {}", v["jobs_by_state"], v["integrity"].as_str().unwrap_or("?"))
}

/// The sqlite stores under a root, as paths relative to it: regular files named *.sqlite3, *.sqlite or *.db that carry
/// sqlite's header. Links are not followed.
fn find_stores(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let rd = fs::read_dir(&dir).map_err(|e| format!("listing {}: {e}", dir.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("listing {}: {e}", dir.display()))?;
            let (path, ft) = (entry.path(), entry.file_type().map_err(|e| format!("reading {}: {e}", entry.path().display()))?);
            if ft.is_dir() { todo.push(path); continue; }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !ft.is_file() || !STORE_SUFFIXES.iter().any(|s| name.ends_with(s)) { continue; }
            let mut head = [0u8; 16];
            let mut f = open_no_follow(&path, OpenOptions::new().read(true), false).map_err(|e| format!("reading {}: {e}", path.display()))?;
            let is_db = f.read_exact(&mut head).is_ok() && head == SQLITE_MAGIC; // fail-open-allow: a file shorter than sqlite's 16-byte header is no store
            if is_db { out.push(path.strip_prefix(root).map_err(|e| e.to_string())?.to_path_buf()); }
        }
    }
    out.sort();
    Ok(out)
}

fn sha256_file(path: &Path) -> Result<(String, u64), String> {
    let mut f = open_no_follow(path, OpenOptions::new().read(true), false).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let (mut h, mut buf, mut n) = (Sha256Running::new(), vec![0u8; 1 << 20], 0u64);
    loop {
        let got = f.read(&mut buf).map_err(|e| format!("reading {}: {e}", path.display()))?;
        if got == 0 { break; }
        h.update(&buf[..got]);
        n += got as u64;
    }
    Ok((h.hexdigest(), n))
}

// ---------------------------------------------------------------------------
// The writer: fabd's unit beside the front
// ---------------------------------------------------------------------------

fn systemctl(s: &Site, verb: &str) -> (i32, String) {
    node::remote(&s.conf, &format!("systemctl --user {verb} {}", node::sh_quote(&format!("{}.service", s.unit))), None, UNIT_TIMEOUT_S)
}
fn unit_active(s: &Site) -> bool { systemctl(s, "is-active -q").0 == 0 }

fn stop_writer(s: &Site, say: Say) -> Result<(), String> {
    let (rc, said) = systemctl(s, "stop");
    if rc != 0 || unit_active(s) { return Err(format!("fabd-state: {} did not stop (rc {rc}): {said}", s.unit)); }
    say(&format!("fabd-state: stopped {}", s.unit));
    Ok(())
}

fn start_writer(s: &Site, say: Say) -> Result<(), String> {
    let (rc, said) = systemctl(s, "start");
    if rc != 0 { return Err(format!("fabd-state: {} did not start (rc {rc}): {said}", s.unit)); }
    let sock = s.root.join("state/run/fabd.sock");
    let ready = node::READY_S;
    let until = Instant::now() + fleetd_infra::time::safe_duration_secs(ready as f64);
    loop {
        if unit_active(s) && fleetd_infra::accept::connect(&sock).is_ok() { break; }
        if Instant::now() >= until { return Err(format!("fabd-state: {} started and does not answer on {} after {ready}s", s.unit, sock.display())); }
        thread::sleep(Duration::from_millis(500));
    }
    say(&format!("fabd-state: started {}; it answers on {}", s.unit, sock.display()));
    Ok(())
}

/// Free pages of a store, and the bytes they hold: what a VACUUM would give back. `None` when either pragma does not
/// read, which no bound is then trusted to.
/// The bytes of a store's free pages: `None` only when a pragma does not read, so a store that reads none free is
/// `Some(0)` and says there is nothing to reclaim, not that the reading failed.
fn free_bytes(db: &Path) -> Option<u64> {
    let conn = open_ro(db).ok()?;
    let free: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).ok()?;
    let size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).ok()?;
    (size > 0).then(|| (free.max(0) as u64) * (size as u64))
}

/// Quiesce proof, lock, stop, checkpoint and measure every store under `root`: what each writing verb starts with. A
/// refusal before the stop changes nothing; a failure after it starts the writer again.
fn quiet(s: &Site, root: &Path, say: Say) -> Result<(LockGuard, Vec<(PathBuf, Value)>), String> {
    let db = db_of(root);
    if !db.is_file() { return Err(format!("fabd-state: {} is not here; nothing to act on", db.display())); }
    let lock = LockGuard::exclusive_until(&root.join(".follow.lock"), Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| format!("fabd-state: locking {}/.follow.lock (a fabd-node pass holds it): {e}", root.display()))?;
    let findings = quiesce_findings(&db, crate::now_ms() as i64 / 1000)?;
    if !findings.is_empty() {
        return Err(format!("fabd-state: REFUSED: fabd is not quiesced: {}; nothing was changed", findings.join("; ")));
    }
    stop_writer(s, say)?;
    let measured = (|| {
        let stores = find_stores(root)?;
        let mut out = Vec::new();
        for rel in stores {
            let path = root.join(&rel);
            checkpoint(&path)?;
            let m = measure(&path)?;
            if m["integrity"] != "ok" { return Err(format!("{}: integrity_check says {}", path.display(), m["integrity"])); }
            say(&format!("fabd-state: {}: {}", rel.display(), one_line(&m)));
            out.push((rel, m));
        }
        Ok(out)
    })();
    match measured {
        Ok(m) => Ok((lock, m)),
        Err(e) => {
            let again = start_writer(s, say).err().map(|x| format!("; and {x}")).unwrap_or_default();
            Err(format!("fabd-state: {e}; nothing was changed and {} was started again{again}", s.unit))
        }
    }
}

fn prove_equal(root: &Path, before: &[(PathBuf, Value)], say: Say) -> Result<(), String> {
    for (rel, want) in before {
        let got = measure(&root.join(rel))?;
        if &got != want { return Err(format!("{}: before {} / after {}", rel.display(), one_line(want), one_line(&got))); }
        say(&format!("fabd-state: {}: equal after ({})", rel.display(), one_line(&got)));
    }
    Ok(())
}

fn ledger(s: &Site, row: Value) -> Result<(), String> {
    let path = s.home.join("_global").join(LEDGER);
    let mut row = row;
    row["at"] = json!(node::now_utc_iso());
    row["name"] = json!(MOVE_NAME);
    node::append_line(&path, &row.to_string()).map_err(|e| format!("fabd-state: appending {}: {e}", path.display()))
}

fn last_move(s: &Site) -> Option<Value> {
    let text = node::read_text(&s.home.join("_global").join(LEDGER)).ok()?;
    text.lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["name"] == MOVE_NAME && matches!(v["verb"].as_str(), Some("up" | "down")))
}

fn same_fs(a: &Path, b_parent: &Path) -> bool {
    matches!((fs::metadata(a), fs::metadata(b_parent)), (Ok(x), Ok(y)) if x.dev() == y.dev())
}

fn shipped_root(home: &Path) -> PathBuf { PathBuf::from(node::expand_home_path(node::ROOT_DEFAULT, home)) }

// ---------------------------------------------------------------------------
// Verbs
// ---------------------------------------------------------------------------

fn plan(s: &Site, say: Say) -> Result<i32, String> {
    let link = fs::read_link(&s.root).ok();
    say(&format!("fabd-state: fabd_node.root is {}{}", shown(&s.root), link.map(|t| format!(" (a link to {})", t.display())).unwrap_or_default()));
    say(&format!("fabd-state: the shipped root is {}", shown(&shipped_root(&s.home))));
    if let Ok(text) = node::front_unit_path(&s.conf).and_then(|p| node::read_text(&p).map_err(|e| format!("{}: {e}", p.display()))) {
        let words: Vec<&str> = text.lines().find(|l| l.starts_with("ExecStart=")).unwrap_or("").split(' ').collect();
        let at = words.iter().position(|w| *w == "--state-root").and_then(|i| words.get(i + 1)).copied().unwrap_or("(none)");
        say(&format!("fabd-state: {}.service runs --state-root {at}", s.unit));
    }
    if let Some(m) = last_move(s) { say(&format!("fabd-state: last move: {m}")); }
    let db = db_of(&s.root);
    if db.is_file() {
        let f = quiesce_findings(&db, crate::now_ms() as i64 / 1000)?;
        say(&if f.is_empty() { "fabd-state: quiesced: no job in flight, every node held".to_string() } else { format!("fabd-state: not quiesced: {}", f.join("; ")) });
    } else {
        say(&format!("fabd-state: {} is not here", db.display()));
    }
    Ok(0)
}

fn move_up(s: &Site, to_arg: Option<&Path>, apply: bool, say: Say) -> Result<i32, String> {
    let (from, to) = (s.root.clone(), to_arg.map_or_else(|| shipped_root(&s.home), Path::to_path_buf));
    if !to.is_absolute() { return Err(format!("fabd-state: --to {} is not absolute", to.display())); }
    let meta = fs::symlink_metadata(&from).map_err(|e| format!("fabd-state: {}: {e}", from.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("fabd-state: {} is not a directory (already moved? see state plan); nothing moved", from.display()));
    }
    if from == to { return Err(format!("fabd-state: fabd_node.root is already {}; nothing to move", from.display())); }
    if exists_any(&to) { return Err(format!("fabd-state: {} exists; nothing moved", to.display())); }
    let parent = to.parent().ok_or_else(|| format!("fabd-state: {} has no parent", to.display()))?;
    if !apply {
        say(&format!("fabd-state: plan: would stop {}, checkpoint and count its stores, rename {} to {}, leave a link at {}, prove the counts equal and start it again", s.unit, from.display(), to.display(), from.display()));
        say(&format!("fabd-state: plan: then fleet settings set fabd_node.root {} so the unit names the new root; down: state back", to.display()));
        say("fabd-state: plan: nothing was changed (--apply acts)");
        return Ok(0);
    }
    fs::create_dir_all(parent).map_err(|e| format!("fabd-state: making {}: {e}", parent.display()))?;
    if !same_fs(&from, parent) { return Err(format!("fabd-state: {} and {} are on different filesystems; use state export and state import", from.display(), parent.display())); }
    let (lock, before) = quiet(s, &from, say)?;
    fs::rename(&from, &to).map_err(|e| format!("fabd-state: renaming {} to {}: {e}; nothing moved, {} is stopped", from.display(), to.display(), s.unit))?;
    if let Err(e) = symlink(&to, &from) {
        let back = fs::rename(&to, &from).err().map(|x| format!(" and moving it back failed: {x}")).unwrap_or_default();
        return Err(format!("fabd-state: linking {}: {e}{back}; {} is stopped", from.display(), s.unit));
    }
    if let Err(e) = prove_equal(&to, &before, say) {
        let undo = fs::remove_file(&from).and_then(|()| fs::rename(&to, &from));
        return Err(format!("fabd-state: the moved stores do not prove equal ({e}); {}; {} is stopped", match undo { Ok(()) => "moved back".to_string(), Err(x) => format!("moving back failed: {x}") }, s.unit));
    }
    ledger(s, json!({ "verb": "up", "from": shown(&from), "to": shown(&to), "by": "fleetd tick fabd_node state move", "stores": before.iter().map(|(r, m)| json!({ "rel": r, "counts": m })).collect::<Vec<_>>() }))?;
    say(&format!("fabd-state: moved {} -> {} (link left at {})", from.display(), to.display(), from.display()));
    drop(lock);
    start_writer(s, say)?;
    say(&format!("fabd-state: next: fleet settings set fabd_node.root {} --because 'fabd state under the fleet home'; the next fabd-node pass renders the unit there and restarts it; down: state back", to.display()));
    Ok(0)
}

fn move_back(s: &Site, apply: bool, say: Say) -> Result<i32, String> {
    let row = last_move(s).filter(|v| v["verb"] == "up").ok_or("fabd-state: the ledger's last fabd-state row is no move up; nothing to take back")?;
    let (from, to) = (PathBuf::from(row["from"].as_str().unwrap_or("")), PathBuf::from(row["to"].as_str().unwrap_or("")));
    if fs::read_link(&from).ok().as_deref() != Some(to.as_path()) {
        return Err(format!("fabd-state: {} is not the link the move left (to {}); nothing moved back", from.display(), to.display()));
    }
    if s.root != from {
        return Err(format!("fabd-state: fabd_node.root is {}; set it back to {} first (and let a fabd-node pass render the unit there), so the unit never names a path this removes", s.root.display(), from.display()));
    }
    if !apply {
        say(&format!("fabd-state: plan: would stop {}, remove the link {}, rename {} back to it, prove the counts equal and start it again", s.unit, from.display(), to.display()));
        say("fabd-state: plan: nothing was changed (--apply acts)");
        return Ok(0);
    }
    let (lock, before) = quiet(s, &to, say)?;
    fs::remove_file(&from).map_err(|e| format!("fabd-state: removing the link {}: {e}; {} is stopped", from.display(), s.unit))?;
    if let Err(e) = fs::rename(&to, &from) {
        let relink = symlink(&to, &from).err().map(|x| format!(" and relinking failed: {x}")).unwrap_or_default();
        return Err(format!("fabd-state: renaming {} back: {e}{relink}; {} is stopped", to.display(), s.unit));
    }
    if let Err(e) = prove_equal(&from, &before, say) {
        return Err(format!("fabd-state: the stores moved back do not prove equal ({e}); {} is stopped and left at {}", s.unit, from.display()));
    }
    ledger(s, json!({ "verb": "down", "from": shown(&to), "to": shown(&from), "by": "fleetd tick fabd_node state back" }))?;
    say(&format!("fabd-state: moved back {} -> {}", to.display(), from.display()));
    drop(lock);
    start_writer(s, say)?;
    Ok(0)
}

/// The bytes of the regular files under `root`; what does not read counts nothing.
pub(crate) fn tree_bytes(root: &Path) -> u64 {
    let mut todo = vec![root.to_path_buf()];
    let mut n = 0u64;
    while let Some(dir) = todo.pop() {
        for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push(e.path()),
                Ok(t) if t.is_file() => n += e.metadata().map_or(0, |m| m.len()),
                _ => {}
            }
        }
    }
    n
}

fn avail_bytes(dir: &Path) -> Option<u64> {
    let mut cmd = Command::new("df");
    cmd.args(["-B1", "--output=avail"]).arg(dir);
    node::apply_tick_env(&mut cmd);
    let done = capped(&mut cmd, None, Duration::from_secs(30), 4096).ok()?;
    String::from_utf8_lossy(&done.out).lines().nth(1)?.trim().parse().ok()
}

fn tar(args: &[String], what: &str) -> Result<(), String> {
    let mut cmd = Command::new("tar");
    cmd.args(args);
    node::apply_tick_env(&mut cmd);
    let done = capped(&mut cmd, None, TAR_TIMEOUT, 1 << 20).map_err(|e| format!("{what}: tar: {e}"))?;
    if !done.finished() { return Err(format!("{what}: tar timed out")); }
    if !done.ok() { return Err(format!("{what}: tar exited {:?}: {}", done.code(), node::tail_chars(done.err_text().trim(), 400))); }
    Ok(())
}

fn export(s: &Site, dest: &Path, restart: bool, say: Say) -> Result<i32, String> {
    if !dest.is_absolute() { return Err(format!("fabd-state: --to {} is not absolute", dest.display())); }
    if fs::read_dir(dest).is_ok_and(|mut d| d.next().is_some()) { return Err(format!("fabd-state: {} is not empty; nothing exported", dest.display())); }
    let need = tree_bytes(&s.root);
    let probe = dest.ancestors().find(|a| a.is_dir()).unwrap_or(Path::new("/"));
    match avail_bytes(probe) {
        Some(free) if free < need.saturating_add(need / 10) => return Err(format!("fabd-state: {} has {free} bytes free and the export needs about {need}; nothing exported", dest.display())),
        None => say(&format!("fabd-state: WARNING: free space at {} did not read; the export needs about {need} bytes", dest.display())),
        _ => {}
    }
    let (lock, before) = quiet(s, &s.root, say)?;
    let made = (|| {
        fs::create_dir_all(dest.join("stores")).map_err(|e| format!("making {}: {e}", dest.display()))?;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {e}", dest.display()))?;
        let mut stores = Vec::new();
        let mut excl = vec!["--exclude=./state/run".to_string(), "--exclude=./.follow.lock".to_string()];
        for (rel, counts) in &before {
            let file = Path::new("stores").join(rel);
            let out = dest.join(&file);
            fs::create_dir_all(out.parent().unwrap_or(dest)).map_err(|e| format!("making {}: {e}", out.display()))?;
            open_ro(&s.root.join(rel))?.execute("VACUUM INTO ?1", [out.to_string_lossy()]).map_err(|e| format!("VACUUM INTO {}: {e}", out.display()))?;
            let got = measure(&out)?;
            if &got != counts { return Err(format!("{}: the copy reads {} and the store {}", rel.display(), one_line(&got), one_line(counts))); }
            let (sha, bytes) = sha256_file(&out)?;
            say(&format!("fabd-state: exported {} ({bytes} bytes, sha256 {})", rel.display(), node::head_chars(&sha, 16)));
            stores.push(json!({ "rel": rel, "file": file, "bytes": bytes, "sha256": sha, "counts": counts }));
            for side in std::iter::once("").chain(SIDE_SUFFIXES.iter().copied()) { excl.push(format!("--exclude=./{}{side}", rel.display())); }
        }
        let mut args = vec!["-C".to_string(), shown(&s.root), "-cf".into(), shown(&dest.join(REST_TAR))];
        args.extend(excl);
        args.push(".".into());
        tar(&args, "packing the rest")?;
        let (sha, bytes) = sha256_file(&dest.join(REST_TAR))?;
        let manifest = json!({
            "schema": EXPORT_SCHEMA, "at": node::now_utc_iso(), "source_root": shown(&s.root), "unit": s.unit,
            "stores": stores, "rest": { "file": REST_TAR, "bytes": bytes, "sha256": sha },
        });
        let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())? + "\n";
        node::write_private_local(&dest.join(MANIFEST), &text, 0o600)?;
        Ok(manifest)
    })();
    let manifest = match made {
        Ok(m) => m,
        Err(e) => return Err(format!("fabd-state: export to {} failed: {e}; {} is stopped (start it with systemctl --user start {}.service)", dest.display(), s.unit, s.unit)),
    };
    ledger(s, json!({ "verb": "export", "from": shown(&s.root), "to": shown(dest), "by": "fleetd tick fabd_node state export", "rest_sha256": manifest["rest"]["sha256"] }))?;
    say(&format!("fabd-state: exported {} to {} ({} stores; rest.tar {} bytes)", s.root.display(), dest.display(), before.len(), manifest["rest"]["bytes"]));
    drop(lock);
    if restart { start_writer(s, say)?; } else {
        say(&format!("fabd-state: {} stays stopped and every node stays held; on this host start it again with systemctl --user start {}.service, or fence it (disable) before another host imports", s.unit, s.unit));
    }
    Ok(0)
}

fn import(s: &Site, src: &Path, start: bool, say: Say) -> Result<i32, String> {
    let text = node::read_text(&src.join(MANIFEST)).map_err(|e| format!("fabd-state: reading {}: {e}", src.join(MANIFEST).display()))?;
    let manifest: Value = serde_json::from_str(&text).map_err(|e| format!("fabd-state: {}: {e}", src.join(MANIFEST).display()))?;
    if manifest["schema"] != EXPORT_SCHEMA { return Err(format!("fabd-state: {} is no {EXPORT_SCHEMA} manifest", src.join(MANIFEST).display())); }
    let stores = manifest["stores"].as_array().cloned().unwrap_or_default();
    let safe = |f: &str| !f.is_empty() && !f.starts_with('/') && f.split('/').all(|p| !p.is_empty() && p != "..");
    for entry in stores.iter().chain(std::iter::once(&manifest["rest"])) {
        let file = entry["file"].as_str().filter(|f| safe(f)).ok_or_else(|| format!("fabd-state: the manifest names an unsafe file {}", entry["file"]))?;
        let (sha, bytes) = sha256_file(&src.join(file))?;
        if entry["sha256"].as_str() != Some(sha.as_str()) || entry["bytes"].as_u64() != Some(bytes) {
            return Err(format!("fabd-state: REFUSED: {file} is not what the export wrote (sha256 {} bytes {bytes}, manifest {} {}); nothing was imported", node::head_chars(&sha, 16), entry["sha256"], entry["bytes"]));
        }
    }
    say(&format!("fabd-state: {} files match {}", stores.len() + 1, src.join(MANIFEST).display()));
    if exists_any(&s.root) { return Err(format!("fabd-state: REFUSED: {} exists; an import never writes over a state root", s.root.display())); }
    if unit_active(s) { return Err(format!("fabd-state: REFUSED: {} is active here; two writers never share a store", s.unit)); }
    let parent = s.root.parent().ok_or("fabd-state: fabd_node.root has no parent")?;
    fs::create_dir_all(parent).map_err(|e| format!("fabd-state: making {}: {e}", parent.display()))?;
    let staging = parent.join(format!(".fabd-import-{}", std::process::id()));
    fs::create_dir(&staging).map_err(|e| format!("fabd-state: making {}: {e}", staging.display()))?;
    let lock = LockGuard::exclusive_until(&staging.join(".follow.lock"), Instant::now() + LOCK_WAIT, LOCK_POLL)
        .map_err(|e| format!("fabd-state: locking {}: {e}", staging.display()))?;
    let placed = (|| {
        tar(&["-C".to_string(), shown(&staging), "-xpf".into(), shown(&src.join(REST_TAR))], "unpacking the rest")?;
        for entry in &stores {
            let (rel, file) = (entry["rel"].as_str().filter(|r| safe(r)).ok_or("the manifest names an unsafe store")?, entry["file"].as_str().unwrap_or(""));
            let to = staging.join(rel);
            fs::create_dir_all(to.parent().unwrap_or(&staging)).map_err(|e| format!("making {}: {e}", to.display()))?;
            fs::copy(src.join(file), &to).map_err(|e| format!("copying {file}: {e}"))?;
            let got = measure(&to)?;
            if got != entry["counts"] { return Err(format!("{rel}: restored {} and the export counted {}", one_line(&got), one_line(&entry["counts"]))); }
            say(&format!("fabd-state: {rel}: equal to the export ({})", one_line(&got)));
        }
        let findings = quiesce_findings(&db_of(&staging), crate::now_ms() as i64 / 1000)?;
        if !findings.is_empty() { return Err(format!("the imported store is not fail-closed: {}", findings.join("; "))); }
        Ok(())
    })();
    if let Err(e) = placed { return Err(format!("fabd-state: REFUSED: {e}; nothing is at {} (the partial import is left in {})", s.root.display(), staging.display())); }
    fs::rename(&staging, &s.root).map_err(|e| format!("fabd-state: renaming {} to {}: {e}", staging.display(), s.root.display()))?;
    say(&format!("fabd-state: imported {} into {}; every node is still held", src.display(), s.root.display()));
    if let Some(old) = manifest["source_root"].as_str().map(PathBuf::from).filter(|o| *o != s.root && o.is_absolute()) {
        if !exists_any(&old) && old.parent().is_some_and(Path::is_dir) {
            symlink(&s.root, &old).map_err(|e| format!("fabd-state: linking {}: {e}", old.display()))?;
            say(&format!("fabd-state: left a link at the old root {} for readers that still name it", old.display()));
        }
    }
    ledger(s, json!({ "verb": "import", "from": shown(src), "to": shown(&s.root), "by": "fleetd tick fabd_node state import", "rest_sha256": manifest["rest"]["sha256"] }))?;
    drop(lock);
    if start { start_writer(s, say)?; } else {
        say(&format!("fabd-state: {} is not started (--start starts it; dispatch stays fenced by the holds until fab node return)", s.unit));
    }
    Ok(0)
}

/// The smallest free room a shrink acts on: a file whose freed pages are less than a thousandth of itself, or under
/// 64 MiB, is left alone — the file gains nothing from the stop and the VACUUM for so little.
const SHRINK_MIN_BYTES: u64 = 64 << 20;
const SHRINK_MIN_FRACTION: u64 = 1000;

fn gib(bytes: u64) -> String { format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64) }

/// `fleetd tick fabd_node state shrink`: the one VACUUM that gives fabd's freed pages back to the disk, as a step of a
/// planned restart instead of a hand act.
///
/// The VACUUM that gives them back was always a hand act at a restart nobody scheduled, and no restart ever came to
/// it. This verb is that act: quiesced, it stops fabd, checkpoints the WAL, VACUUMs the store, proves every table's
/// rows and integrity_check equal, starts fabd on the same file and leaves the sizes before and after on the
/// ledger. A file with less than SHRINK_MIN_BYTES free is left alone, and a second shrink at the same restart finds
/// nothing to reclaim.
fn shrink(s: &Site, apply: bool, say: Say) -> Result<i32, String> {
    let root = s.root.clone();
    let db = db_of(&root);
    if !db.is_file() { return Err(format!("fabd-state: {} is not here; nothing to shrink", db.display())); }
    let before = fs::metadata(&db).map(|m| m.len()).map_err(|e| format!("fabd-state: {}: {e}", db.display()))?;
    let least = SHRINK_MIN_BYTES.max(before / SHRINK_MIN_FRACTION);
    let free = free_bytes(&db);
    match free {
        Some(f) if f < least => {
            say(&format!("fabd-state: {} has {} of freed pages, under {}: nothing to reclaim (the file is {before} bytes)", db.display(), gib(f), gib(least)));
            return Ok(0);
        }
        Some(f) => say(&format!("fabd-state: {} holds {} of freed pages of {} bytes", db.display(), gib(f), before)),
        // The bound is what says a shrink is worth the stop; a reading that does not come cannot say it, so the act
        // refuses rather than stopping fabd to VACUUM a file whose room it cannot read.
        None => return Err(format!("fabd-state: REFUSED: {}'s free pages did not read, so the bound cannot say a shrink is owed; nothing was changed", db.display())),
    }
    if !apply {
        say(&format!("fabd-state: plan: would stop {}, checkpoint and VACUUM {}, prove every table's rows and integrity_check equal and start it again, leaving the sizes on {}", s.unit, db.display(), LEDGER));
        say("fabd-state: plan: nothing was changed (--apply acts)");
        return Ok(0);
    }
    let need = before.saturating_add(before / 4);
    match avail_bytes(db.parent().unwrap_or(&root)) {
        Some(avail) if avail < need => return Err(format!("fabd-state: {} has {avail} bytes free and the VACUUM needs about {need}; nothing was changed", db.parent().map(|p| p.display()).unwrap_or_else(|| root.display()))),
        Some(_) => {},
        None => say(&format!("fabd-state: WARNING: free space at {} did not read; the VACUUM needs about {need} bytes", root.display())),
    }
    let (lock, measured) = quiet(&s, &root, say)?;
    let shrunk = (|| -> Result<u64, String> {
        let conn = Connection::open(&db).map_err(|e| format!("opening {} to write: {e}", db.display()))?;
        conn.execute("VACUUM", []).map_err(|e| format!("VACUUM {}: {e}", db.display()))?;
        // The WAL holds the pages VACUUM took out; checkpoint it in, or the size read here is not the file's.
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0)).map_err(|e| format!("checkpointing {} after the VACUUM: {e}", db.display()))?;
        if busy != 0 { return Err(format!("checkpointing {} after the VACUUM: busy, something still holds the store open", db.display())); }
        fs::metadata(&db).map(|m| m.len()).map_err(|e| format!("stat {}: {e}", db.display()))
    })();
    // A VACUUM that fails leaves the file as it was: fabd is started again and told so.
    let bytes = match shrunk {
        Ok(b) => b,
        Err(e) => {
            let again = start_writer(s, say).err().map(|x| format!("; and {x}")).unwrap_or_default();
            return Err(format!("fabd-state: {e}; {} was not shrunk and {} was started again{again}; {} is still here at {before} bytes", db.display(), s.unit, db.display()));
        }
    };
    // Same rows, same jobs by state, same integrity: a VACUUM moves pages, never data. A store that fails this proof
    // is not started: it is stopped and left here, as a move that does not prove equal leaves it (fabd_state.rs quiet).
    let proved = (|| -> Result<(), String> {
        for (rel, want) in &measured {
            let got = measure(&root.join(rel))?;
            if &got != want { return Err(format!("{}: {} / {}", rel.display(), one_line(want), one_line(&got))); }
        }
        Ok(())
    })();
    if let Err(e) = proved {
        return Err(format!("fabd-state: {} is not what it was before the VACUUM ({e}); {} is stopped, {} is stopped and left at {bytes} bytes; the store is here and no copy was made", db.display(), s.unit, db.display()));
    }
    say(&format!("fabd-state: {} shrank {before} -> {bytes} bytes ({} given back), integrity ok, every table's rows equal", db.display(), gib(before.saturating_sub(bytes))));
    let row = json!({ "verb": "shrink", "db": shown(&db), "bytes_before": before, "bytes_after": bytes, "free_bytes_before": free.unwrap_or(0), "by": "fleetd tick fabd_node state shrink --apply" });
    drop(lock);
    // fabd comes back first: a ledger that cannot be appended must not leave it down.
    start_writer(s, say)?;
    ledger(s, row)?;
    Ok(0)
}

/// `fleetd tick fabd_node state VERB ...`, wired from fabd_node.rs tick_main.
pub(crate) fn tick(verb: &str, vals: &std::collections::BTreeMap<String, Vec<String>>, sw: &std::collections::BTreeSet<String>, say: Say) -> Result<i32, String> {
    let flag = |k: &str| vals.get(k).and_then(|v| v.first()).map(PathBuf::from);
    let home = flag("--fleet-home").ok_or("fabd-state: --fleet-home is required")?;
    let s = site(&home)?;
    match verb {
        "plan" => plan(&s, say),
        "move" => move_up(&s, flag("--to").as_deref(), sw.contains("--apply"), say),
        "back" => move_back(&s, sw.contains("--apply"), say),
        "export" => export(&s, &flag("--to").ok_or("fabd-state: export needs --to DIR")?, sw.contains("--restart"), say),
        "import" => import(&s, &flag("--from").ok_or("fabd-state: import needs --from DIR")?, sw.contains("--start"), say),
        "shrink" => shrink(&s, sw.contains("--apply"), say),
        _ => Err(format!("fabd-state: no verb {verb}\n{USAGE}")),
    }
}

