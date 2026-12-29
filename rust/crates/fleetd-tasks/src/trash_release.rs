//! Work gc collects a room into the trash only when it could not remove it (`workgc` `remove_landed` refused: a commit
//! only pushed, not on the trunk; an AUTO_MERGE tree; a store lock), and its `collect.json` is best-effort, so no room
//! there is released by its label. The unattended trash reap (fleetd-housekeeping `gc_trash::released`) takes such a room
//! only with a receipt written here, after work gc proves the room again as it lies in the trash:
//!
//! - the entry holds exactly `collect.json`, `worktree` and `admin`; the admin holds only what a finished linked
//!   worktree leaves (`retire`'s set) plus `AUTO_MERGE` and `retire::ADMIN_COMMITS`, no per-worktree ref and no other state
//!   but the rules of a sparse checkout, which must be in force, and the lock of a lease that is proven ended
//!   (`lease_ended`): work gc collects such a room with its lock, and no release takes it off a room that is gone;
//! - its repository's common store reads, with no git lock in it;
//! - every commit the room names (its HEAD, both sides of each private HEAD reflog line, ORIG_HEAD, `ADMIN_COMMITS`) is a commit there,
//!   and AUTO_MERGE a tree;
//! - each path the index marks as skipped is absent, and those rules leave it out (`retire::sparse_paths`, as for a live room);
//! - the checkout is clean against that HEAD (index and tree), with no untracked file, no submodule, and no ignored file but
//!   a regenerable cache (`work.regenerable_ignored`, `work.regenerable_suffixes`), exactly as `retire` asks of a live room;
//!   a keepsake gets no receipt;
//! - every commit and the AUTO_MERGE tree is pinned under `refs/rescue/trash/<entry>/<oid>` in one create-or-verify ref
//!   transaction, and the pins read back.
//!
//! The clock is read before the proof (`read_at_ns`), and the receipt binds the entry's real path, the room and
//! collection its `collect.json` names, the identity of `worktree` and `admin` and the digests of the admin's HEAD,
//! reflog, ORIG_HEAD, AUTO_MERGE, index and sparse checkout. It lives beside the trash-reap records (`<fleet global>/.state/trash-releases`),
//! never inside the entry, so writing it changes neither the entry's age nor anything under it; the reap
//! (`verify`) checks the same binding and that every pin still resolves, and keeps the entry if any node under it
//! changed after `read_at_ns`.
//!
//! Git ignores `.fab-artifacts`, so the proof takes it for a cache, and a measurement fetched there may be the only copy
//! (`outputs_held`). Fab drops its own copy a day after a client received one (`node.gc_out_fetched_h`), so that fabd's store
//! has none says nothing of its worth. An output the store holds is named in the receipt with that copy, and `verify` compares
//! the bytes again before the reap. One it does not hold leaves a proved room for a folder of its own in the same trash
//! (`shelve`), which the trash reap keeps for the job-outputs retention window, and the room is proved again without it.
//!
//! A pass runs for `work.trash_release_max_s`, then leaves the rest for the next. One room it refuses is remembered with its
//! reason (`REFUSED`) and stands back for `work.trash_release_retry_h`, or until its folders change; the rooms no pass tried
//! yet go first and those that hold a receipt last, so neither ever uses up the time of the rooms behind them.

use crate::git::{Git, How};
use crate::retire;
use crate::settings::Settings;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::filecache::FileStamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Where receipts live, under the fleet global directory (beside `.state/trash-reap`).
pub const RECEIPTS: &str = ".state/trash-releases";
/// The rooms the passes refused, `{entry: {why, at, mark}}`, under the fleet global directory.
pub const REFUSED: &str = ".state/trash-release-refused.json";
/// The folder a job's fetched outputs lie in, one folder a job.
const OUTPUTS: &str = ".fab-artifacts";
/// The trash folder of what waits longer than the trash's own days, one `<UTC stamp>-<n>` folder an entry (gc_disk.rs, gc_trash.rs).
pub const SHELF: &str = "fleet-disk";
/// What names the job outputs in such a folder, beside `files/<their path in the room>`; the trash reap keeps it by this name.
pub const OUTPUTS_RECORD: &str = "job-outputs.json";
/// The receipt schema (2: binds checked `.fab-artifacts` outputs to fabd's store; schema-1 receipts are re-proved).
pub const SCHEMA: u64 = 2;
/// The rescue namespace of a trashed room's pins.
pub const PIN_NAMESPACE: &str = "refs/rescue/trash";
/// The admin files whose bytes a receipt binds.
const DIGESTED: [&str; 10] = ["locked", "HEAD", "ORIG_HEAD", "AUTO_MERGE", "index", "logs/HEAD", "REBASE_HEAD", "CLAUDE_BASE", "config.worktree", "info/sparse-checkout"];
/// The most bytes one admin file or collect.json may hold for the proof.
const SMALL: u64 = 64 << 20;
/// Counts the proof's rules: a room refused under older ones is tried at the next pass, not `work.trash_release_retry_h` later.
const RULES: u32 = 6;
/// A tick between the clock read and the proof, so a later change carries a later ctime.
const READ_TICK: Duration = Duration::from_millis(20);

/// The receipt path of one trash entry, keyed by its real path.
pub fn receipt_path(global: &Path, entry_real: &str) -> PathBuf {
    global.join(RECEIPTS).join(format!("{}.json", &sha256_hex(entry_real.as_bytes())[..32]))
}

/// The wall clock in ns since the epoch.
pub fn wall_ns() -> i128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0)
}

/// What a proof of one trashed room read; a receipt is this, written.
#[derive(Clone, Debug, PartialEq)]
pub struct Proof {
    pub entry: String,
    pub name: String,
    pub room: String,
    pub repo: String,
    pub collected_at: i64,
    pub common: String,
    pub head: String,
    pub roots: BTreeSet<String>,
    pub trees: BTreeSet<String>,
    /// The sides of the conflicts settled in the room, which its index names (resolve-undo).
    pub blobs: BTreeSet<String>,
    pub ids: Vec<(u64, u64)>,
    pub digests: BTreeMap<String, String>,
    pub outputs: BTreeMap<String, String>,
    pub read_at_ns: i128,
    /// What [`shelve`] did with the outputs only this room held, for the pass's line; no part of the receipt.
    pub shelved: String,
}

impl Proof {
    fn prefix(&self) -> String {
        format!("{PIN_NAMESPACE}/{}/", self.name)
    }

    fn pins(&self) -> Vec<(String, String)> {
        self.roots.iter().chain(&self.trees).chain(&self.blobs).map(|o| (format!("{}{o}", self.prefix()), o.clone())).collect()
    }

    fn json(&self) -> Value {
        json!({"schema": SCHEMA, "entry": self.entry, "name": self.name, "room": self.room, "repo": self.repo,
               "collected_at": self.collected_at, "common": self.common, "head": self.head, "roots": self.roots,
               "trees": self.trees, "blobs": self.blobs, "ids": self.ids, "digests": self.digests, "outputs": self.outputs,
               "read_at_ns": self.read_at_ns as i64, "pins": self.prefix()})
    }

    fn from_json(v: &Value) -> Option<Proof> {
        if v["schema"].as_u64() != Some(SCHEMA) {
            return None;
        }
        let whole = |s: &str| retire::oid(s, 40) || retire::oid(s, 64);
        let set = |k: &str| v[k].as_array()?.iter().map(|x| x.as_str().filter(|s| whole(s)).map(str::to_owned)).collect::<Option<BTreeSet<_>>>();
        let ids = v["ids"].as_array()?.iter().map(|p| Some((p[0].as_u64()?, p[1].as_u64()?))).collect::<Option<Vec<_>>>()?;
        let digests = v["digests"].as_object()?.iter().map(|(k, d)| Some((k.clone(), d.as_str()?.to_owned()))).collect::<Option<BTreeMap<_, _>>>()?;
        let plain_rel = |s: &str| !s.is_empty() && Path::new(s).components().all(|c| matches!(c, std::path::Component::Normal(_)));
        let outputs = v["outputs"].as_object()?.iter().map(|(k, c)| {
            let copy = c.as_str().filter(|s| Path::new(s).is_absolute())?;
            plain_rel(k).then(|| (k.clone(), copy.to_owned()))
        }).collect::<Option<BTreeMap<_, _>>>()?;
        let (head, roots) = (v["head"].as_str().filter(|s| whole(s))?.to_owned(), set("roots")?);
        if !roots.contains(&head) {
            return None;
        }
        Some(Proof {
            entry: v["entry"].as_str()?.to_owned(), name: v["name"].as_str()?.to_owned(), room: v["room"].as_str()?.to_owned(),
            repo: v["repo"].as_str()?.to_owned(), collected_at: v["collected_at"].as_i64()?, common: v["common"].as_str()?.to_owned(),
            head, roots, trees: set("trees")?, blobs: if v["blobs"].is_null() { BTreeSet::new() } else { set("blobs")? }, ids, digests, outputs,
            read_at_ns: v["read_at_ns"].as_i64().filter(|n| *n > 0)? as i128, shelved: String::new(),
        })
    }
}

fn small(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match retire::read_small(path, SMALL, false) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} cannot be read ({})", path.display(), crate::text::strerror(&e))),
    }
}

fn names(dir: &Path) -> Result<BTreeSet<String>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{} cannot be listed ({})", dir.display(), crate::text::strerror(&e)))?;
    rd.map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()).map_err(|e| format!("{} cannot be listed ({e})", dir.display()))).collect()
}

/// A plain directory (never a link) and its (device, inode).
fn plain_dir(p: &Path) -> Result<(u64, u64), String> {
    let md = std::fs::symlink_metadata(p).map_err(|e| format!("{} cannot be read ({})", p.display(), crate::text::strerror(&e)))?;
    if !md.file_type().is_dir() {
        return Err(format!("{} is not a plain directory", p.display()));
    }
    Ok((md.dev(), md.ino()))
}

/// Git over one trashed room: its admin as GIT_DIR, its repository's common store, its checkout as the work tree, read
/// from the room and the repository only (no system or global config), never taking an optional lock.
struct RoomGit<'a> {
    git: Git,
    env: [(&'a str, &'a str); 6],
}

impl<'a> RoomGit<'a> {
    fn new(timeout: Duration, admin: &'a str, common: &'a str, worktree: &'a str) -> Self {
        RoomGit { git: Git { timeout }, env: [("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_ATTR_NOSYSTEM", "1"),
                                             ("GIT_DIR", admin), ("GIT_COMMON_DIR", common), ("GIT_WORK_TREE", worktree)] }
    }

    /// (exit code, stdout); a word on stderr or a git that did not finish is Err.
    fn call(&self, cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<(i32, String), String> {
        let ran = self.git.call(cwd, args, How { stdin, raw: true, read: true, unset: &crate::vcs::SELECTION_ENV, env: &self.env });
        if ran.code < 0 || ran.code > 1 || !ran.err.is_empty() {
            return Err(format!("git {} did not answer ({})", args[0], if ran.err.is_empty() { format!("exit {}", ran.code) } else { ran.err }));
        }
        Ok((ran.code, ran.out))
    }

    /// Only diff commands have a meaningful exit 1. Never treat a failed inventory as empty.
    fn inventory(&self, cwd: &Path, args: &[&str]) -> Result<String, String> {
        let (code, records) = self.call(cwd, args, None)?;
        if code != 0 || (!records.is_empty() && !records.ends_with('\0')) {
            return Err(format!("git {} inventory failed or was truncated", args[0]));
        }
        Ok(records)
    }

    /// The files git ignores in the checkout, a folder of them as one; Err when a file lies there that neither the room's own
    /// ignore rules nor the trunk's of today name.
    fn ignored(&self, worktree: &Path) -> Result<String, String> {
        const OTHERS: [&str; 3] = ["ls-files", "--others", "--exclude-standard"];
        let mut trunk = Vec::new();
        if !self.inventory(worktree, &[&OTHERS[..], &["-z"]].concat())?.is_empty() {
            // The trunk is asked of the repository: a trashed admin's own way to its refs is broken.
            let common = self.env[4].1;
            let env = [self.env[0], self.env[1], ("GIT_DIR", common)];
            let ran = self.git.call(Path::new(common), &["cat-file", "--batch"],
                                    How { stdin: Some(retire::TRUNK_IGNORES_ASK.as_bytes()), raw: true, read: true, unset: &crate::vcs::SELECTION_ENV, env: &env });
            trunk = ran.ok().then(|| retire::trunk_ignores(&ran.out)).flatten().map(|(_, rules)| rules).unwrap_or_default();
            let named: Vec<&str> = OTHERS.into_iter().chain(["-z"]).chain(trunk.iter().map(String::as_str)).collect();
            if !self.inventory(worktree, &named)?.is_empty() {
                return Err("it holds untracked files".into());
            }
        }
        let args: Vec<&str> = OTHERS.into_iter().chain(["--ignored", "--directory", "-z"]).chain(trunk.iter().map(String::as_str)).collect();
        self.inventory(worktree, &args)
    }

    fn quiet(&self, cwd: &Path, args: &[&str], what: &str) -> Result<(), String> {
        match self.call(cwd, args, None)? {
            (0, _) => Ok(()),
            _ => Err(what.to_owned()),
        }
    }
}

/// Whether the lock in a trashed room's admin is no obstacle. A claim locks its room `lease:<8 hex>` (work.rs) and
/// only the release of that lease unlocks it, so a room whose lease ran out was collected with its lock. The lease
/// has ended when both of its records say so: the lane's own record in the repository
/// (`branch.lane/<room>.fabLeaseId`, which outlives the grant) names this very id with no end still to come, and
/// the lease book, which drops a grant only once it ended, reads and carries no grant of it that still runs. A book
/// that is absent, does not read or was never written, an id the lane's record does not name, and every other lock
/// text keep the room.
///
/// Git deletes the lane's record with its branch, and a landed lane's branch goes, so no record could ever answer
/// for such a room. With both gone the book alone answers, once the lock is older than the longest lease
/// (`work.claim_ttl_max_s`); a book with one row that does not read is none. Ok(true) says so, and `prove` then
/// wants the room's commit on a ref.
fn lease_ended(settings: &Settings, global: &Path, admin: &Path, room: &str, common: &str) -> Result<bool, String> {
    let lock = admin.join("locked");
    let raw = match small(&lock)? {
        None => return Ok(false),
        Some(raw) if std::fs::symlink_metadata(&lock).is_ok_and(|md| md.is_file() && md.nlink() == 1) => raw,
        Some(_) => return Err("its lock is not a plain file".into()),
    };
    let text = String::from_utf8_lossy(&raw);
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let id = text.strip_prefix("lease:").filter(|id| retire::oid(id, 8)).ok_or_else(|| format!("it is locked, not by a lease: {text}"))?;
    let live = |why: &str| Err(format!("its lease counts as live, {why}: {id}"));
    let book = crate::custody::Book::open(global, settings);
    if !std::fs::symlink_metadata(book.path()).is_ok_and(|md| md.is_file()) {
        return live("the lease book is not there");
    }
    let grants = match book.read() {
        Ok(g) if g.rows.contains_key(crate::custody::FENCE) => g,
        Ok(_) => return live("the lease book was never written"),
        Err(why) => return live(&why),
    };
    if grants.all_live().any(|(_, g)| g.get("lease").and_then(Value::as_str).is_some_and(|l| l.starts_with(id))) {
        return live("the lease book carries it");
    }
    let lane = Path::new(room).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let config = Path::new(common).join("config").to_string_lossy().into_owned();
    let git = |args: &[&str]| Git { timeout: settings.retire.git_timeout }.call(Path::new(common), args, How { read: true, unset: &crate::vcs::SELECTION_ENV, ..How::default() });
    let record = |key: &str| -> Result<Option<String>, String> {
        let ran = git(&["config", "--file", &config, "--get-all", &format!("branch.lane/{lane}.{key}")]);
        match ran.code {
            0 => Ok(ran.out.lines().last().map(|l| l.trim().to_owned())),
            1 => Ok(None),
            _ => Err(format!("its lane's lease record does not read ({})", ran.err)),
        }
    };
    let named = record("fabLeaseId")?;
    if named.as_deref() == Some(id) {
        return match record("fabLeaseEnds")?.map(|at| crate::clock::parse_stamp(&at)) {
            None => Ok(false),
            Some(Some(at)) if at <= grants.now => Ok(false),
            Some(_) => live("its recorded end has not passed"),
        };
    }
    let refs = git(&["for-each-ref", "--format=%(refname)", &format!("refs/heads/lane/{lane}")]);
    let keys = git(&["config", "--file", &config, "--name-only", "--list"]);
    if [&refs, &keys].iter().any(|ran| !ran.ok() || !ran.err.is_empty()) {
        return live("whether its lane is gone does not read");
    }
    if named.is_some() || !refs.out.is_empty() || keys.out.lines().any(|key| key.starts_with(&format!("branch.lane/{lane}."))) {
        return live("its lane's record does not name it");
    }
    let locked = std::fs::symlink_metadata(&lock).map_err(|e| format!("its lock cannot be read ({})", crate::text::strerror(&e)))?.mtime();
    if grants.now - locked as f64 <= settings.claim_ttl_max_s as f64 {
        return live("its lane is gone and its lock is no older than work.claim_ttl_max_s");
    }
    Ok(true)
}

/// Prove one trashed room releasable, reading only; `read_at_ns` is the clock read before it, and the second answer is
/// the ignored-file inventory the proof named, which [`outputs_held`] takes instead of listing the checkout a second
/// time for the same instant (one `rg.ignored` per proof, not two). Err is why it keeps.
fn prove(settings: &Settings, global: &Path, entry: &Path, read_at_ns: i128) -> Result<(Proof, String), String> {
    let caps = &settings.retire;
    let real = std::fs::canonicalize(entry).map_err(|e| format!("{} cannot be resolved ({})", entry.display(), crate::text::strerror(&e)))?;
    let name = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if names(&real)? != BTreeSet::from(["admin".to_owned(), "collect.json".to_owned(), "worktree".to_owned()]) {
        return Err("the entry holds more or less than collect.json, worktree and admin".into());
    }
    let (admin, worktree) = (real.join("admin"), real.join("worktree"));
    let ids = vec![plain_dir(&worktree)?, plain_dir(&admin)?];
    let doc: Value = serde_json::from_slice(&small(&real.join("collect.json"))?.ok_or("collect.json is gone")?)
        .map_err(|_| "collect.json is not JSON".to_owned())?;
    let (room, repo, collected_at) = match (doc["room"].as_str(), doc["repo"].as_str(), doc["collected_at"].as_i64()) {
        (Some(r), Some(p), Some(at)) if doc["record_only"] == json!(false) => (r.to_owned(), p.to_owned(), at),
        _ => return Err("collect.json names no room, repository and collection time of a whole room".into()),
    };
    // The admin holds only what a finished linked worktree leaves, and the files whose tree or commit is pinned below.
    let known: BTreeSet<&str> = retire::ADMIN_PLAIN.iter().chain(retire::ADMIN_FIXED.iter()).chain(["AUTO_MERGE"].iter()).chain(retire::ADMIN_COMMITS.iter()).copied().collect();
    let held = names(&admin)?;
    let lean = held.contains("info");
    if let Some(odd) = held.iter().find(|n| n.as_str() != "info" && n.as_str() != "locked" && !known.contains(n.as_str()) && !retire::is_admin_cache(n)) {
        return Err(format!("its admin holds per-worktree state no proof covers: {odd}"));
    }
    for name in held.iter().filter(|n| retire::is_admin_cache(n)) {
        let md = std::fs::symlink_metadata(admin.join(name))
            .map_err(|e| format!("its admin {name} cannot be read ({})", crate::text::strerror(&e)))?;
        if !md.is_file() || md.nlink() != 1 {
            return Err(format!("its admin {name} is not a plain file"));
        }
    }
    if admin.join("refs").exists() && !tree_files(&admin.join("refs"))?.is_empty() {
        return Err("its admin holds per-worktree refs".into());
    }
    if admin.join("logs").exists() && tree_files(&admin.join("logs"))? != vec![PathBuf::from("HEAD")] {
        return Err("its admin holds reflogs other than HEAD's".into());
    }
    let git = Git { timeout: caps.git_timeout };
    let asked = git.call(Path::new(&repo), &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                         How { read: true, unset: &crate::vcs::SELECTION_ENV, env: &[("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null")], ..How::default() });
    if !asked.ok() || asked.out.is_empty() {
        return Err(format!("its repository {repo} does not read ({})", asked.err));
    }
    let common = asked.out.trim().to_owned();
    if let Some(lock) = retire::STORE_LOCKS.iter().find(|l| Path::new(&common).join(l).exists()) {
        return Err(format!("the common store has an active git lock ({lock})"));
    }
    let by_book = lease_ended(settings, global, &admin, &room, &common)?;
    // The commits the room names.
    let head_raw = String::from_utf8_lossy(&small(&admin.join("HEAD"))?.ok_or("its HEAD is gone")?).trim().to_owned();
    let log = small(&admin.join("logs/HEAD"))?.unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    if !log.is_empty() && !log.ends_with('\n') {
        return Err("its HEAD reflog is truncated".into());
    }
    let len = if head_raw.len() == 64 || log.lines().next().is_some_and(|l| l.split(' ').next().is_some_and(|o| o.len() == 64)) { 64 } else { 40 };
    let mut roots = BTreeSet::new();
    let mut last = None;
    for line in log.lines() {
        let (old, new) = retire::reflog_line(line, len).ok_or("its HEAD reflog has a line that does not read")?;
        for o in [old, new.clone()] {
            if o.bytes().any(|b| b != b'0') {
                roots.insert(o);
            }
        }
        last = Some(new);
    }
    if roots.len() as u64 > caps.record_cap {
        return Err("its root inventory passes work.proposal_record_cap".into());
    }
    let head = if head_raw.starts_with("ref: ") {
        last.clone().ok_or("its HEAD names a branch and its reflog names no commit")?
    } else if retire::oid(&head_raw, len) {
        head_raw.clone()
    } else {
        return Err("its HEAD does not read".into());
    };
    if last.as_ref().is_some_and(|l| *l != head) {
        return Err("its HEAD is not the commit its reflog ends at".into());
    }
    roots.insert(head.clone());
    let one_oid = |f: &str| -> Result<Option<String>, String> {
        match small(&admin.join(f))? {
            None => Ok(None),
            Some(b) => {
                let t = String::from_utf8_lossy(&b).trim().to_owned();
                if retire::oid(&t, len) { Ok(Some(t)) } else { Err(format!("its {f} does not read")) }
            }
        }
    };
    for file in ["ORIG_HEAD"].into_iter().chain(retire::ADMIN_COMMITS) {
        roots.extend(one_oid(file)?);
    }
    let trees: BTreeSet<String> = one_oid("AUTO_MERGE")?.into_iter().collect();
    let (a, c, w) = (admin.to_string_lossy().into_owned(), common.clone(), worktree.to_string_lossy().into_owned());
    let rg = RoomGit::new(caps.git_timeout, &a, &c, &w);
    let undo = rg.inventory(&worktree, &["ls-files", "--resolve-undo", "-z"])?;
    let blobs = retire::undo_blobs(&undo, len, caps.index_entry_cap).map_err(|k| k.why().to_owned())?;
    if (roots.len() + trees.len() + blobs.len()) as u64 > caps.record_cap {
        return Err("its root inventory passes work.proposal_record_cap".into());
    }
    // Each is the object it must be in the common store.
    let want: String = roots.iter().map(|o| format!("{o} commit\n")).chain(trees.iter().map(|o| format!("{o} tree\n")))
        .chain(blobs.iter().map(|o| format!("{o} blob\n"))).collect();
    let ask: String = roots.iter().chain(&trees).chain(&blobs).map(|o| format!("{o}\n")).collect();
    let (_, typed) = rg.call(&worktree, &["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(ask.as_bytes()))?;
    let mut got: Vec<&str> = typed.lines().collect();
    let mut wanted: Vec<&str> = want.lines().collect();
    got.sort_unstable();
    wanted.sort_unstable();
    if got != wanted {
        return Err("a commit or tree it names is not whole in its repository".into());
    }
    if by_book {
        // Its branch is gone: landed, pushed or saved it is on a ref; deleted by hand it may be nobody's but this room's. The pins
        // of an earlier try are no such ref.
        let (own, how) = (format!("--exclude={PIN_NAMESPACE}/*"), How { read: true, unset: &crate::vcs::SELECTION_ENV, ..How::default() });
        let ran = git.call(Path::new(&common), &["rev-list", "-n1", &head, "--not", &own, "--glob=refs/*"], how);
        if !ran.ok() || !ran.err.is_empty() {
            return Err(format!("its lane is gone and whether a ref keeps its commit does not read ({})", ran.err));
        }
        if !ran.out.is_empty() {
            return Err(format!("its lane is gone and no ref keeps its commit: {head}"));
        }
    }
    // A room that leaves folders out: its rules read and are in force, by the reading a live room's release makes.
    let read = |args: &[&str], stdin: Option<&[u8]>, missing: bool| -> Result<Option<String>, retire::Keep> {
        match rg.call(&worktree, args, stdin)? {
            (0, said) => Ok(Some(said)),
            _ if missing => Ok(None),
            _ => Err(format!("git {} did not answer", args[0]).into()),
        }
    };
    let sparse = lean && {
        retire::sparse_rules(&admin.join("info"), caps.output_bytes).map_err(|k| k.why().to_owned())?;
        retire::private_config(caps.output_bytes, &admin, true, &read).map_err(|k| k.why().to_owned())?.1
    };
    // The checkout is clean against its HEAD, as retire asks of a live room.
    rg.quiet(&worktree, &["diff-index", "--cached", "--quiet", "--no-ext-diff", "--ignore-submodules=none", &head, "--"], "its index differs from its HEAD")?;
    rg.quiet(&worktree, &["diff-files", "--quiet", "--no-ext-diff", "--ignore-submodules=none"], "its checkout differs from its index")?;
    // As in retire::snapshot, diff-files alone cannot see edits hidden by index flags.
    // Only a path the room's own rules leave out may be skipped.
    let mut skipped = Vec::new();
    let staged = rg.inventory(&worktree, &["ls-files", "-v", "--stage", "-z"])?;
    for record in staged.split_terminator('\0') {
        let meta = match record.split_at_checked(2) {
            Some(("H ", meta)) => meta,
            Some(("S ", meta)) if sparse => {
                skipped.push(meta.split_once('\t').ok_or("an index record does not read")?.1.to_owned());
                meta
            }
            _ => return Err("unsupported index flag: assume-unchanged, skip-worktree or unmerged".into()),
        };
        if meta.starts_with("160000 ") {
            return Err("it holds a submodule".into());
        }
    }
    if !skipped.is_empty() {
        retire::sparse_paths(&worktree, &skipped, &read).map_err(|k| k.why().to_owned())?;
    }
    let ignored = rg.ignored(&worktree)?;
    for rec in ignored.split('\0').filter(|r| !r.is_empty()) {
        let parts: Vec<&str> = rec.trim_end_matches('/').split('/').collect();
        let cache = parts.iter().any(|p| caps.regenerable.iter().any(|c| c == p));
        let suffix = !rec.ends_with('/') && caps.regenerable_suffixes.iter().any(|s| !s.is_empty() && rec.ends_with(s.as_str()));
        if !cache && !suffix {
            return Err(format!("ignored files are not in git; keepsake retained: {rec}"));
        }
    }
    let mut digests = BTreeMap::new();
    for f in DIGESTED {
        digests.insert(f.to_owned(), small(&admin.join(f))?.map(|b| sha256_hex(&b)).unwrap_or_default());
    }
    Ok((Proof { entry: real.to_string_lossy().into_owned(), name, room, repo, collected_at, common, head, roots, trees, blobs, ids, digests, outputs: BTreeMap::new(), read_at_ns, shelved: String::new() }, ignored))
}

/// Every file under `dir`, relative to it, links never followed.
fn tree_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for name in names(&p)? {
            let child = p.join(&name);
            let md = std::fs::symlink_metadata(&child).map_err(|e| format!("{} cannot be read ({e})", child.display()))?;
            if md.file_type().is_dir() { stack.push(child) } else { out.push(child.strip_prefix(dir).unwrap_or(&child).to_path_buf()) }
        }
    }
    out.sort();
    Ok(out)
}

/// Where fabd keeps its jobs' records (`fabd_node.root`, its `state/`).
fn fabd_state(settings: &Settings, global: &Path) -> PathBuf {
    let raw = settings.fabd_root.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &global.parent().unwrap_or(global).to_string_lossy());
    PathBuf::from(crate::workgc::shellexpand_home(&raw)).join("state")
}

const SAME_BYTES_CACHE_CAP: usize = 512;

type StampTuple = (u64, u64, u64, i64, i64, i64, i64);

fn stamp_tuple(s: FileStamp) -> StampTuple {
    (s.dev, s.ino, s.len, s.mtime, s.mtime_nsec, s.ctime, s.ctime_nsec)
}

fn canonical_pair(a: FileStamp, b: FileStamp) -> (FileStamp, FileStamp) {
    if stamp_tuple(a) <= stamp_tuple(b) {
        (a, b)
    } else {
        (b, a)
    }
}

type SameBytesEntry = ((FileStamp, FileStamp), bool);

static SAME_BYTES_CACHE: OnceLock<Mutex<Vec<SameBytesEntry>>> = OnceLock::new();

fn same_bytes_cache() -> &'static Mutex<Vec<SameBytesEntry>> {
    SAME_BYTES_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

/// Whether two plain files hold the same bytes.
fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (ma, mb) = (std::fs::symlink_metadata(a)?, std::fs::symlink_metadata(b)?);
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return Ok(false);
    }
    let (sa, sb) = (FileStamp::from_meta(&ma), FileStamp::from_meta(&mb));
    let cache = same_bytes_cache();
    if (sa.dev, sa.ino) == (sb.dev, sb.ino) {
        return Ok(true);
    }
    let settled = sa.settled() && sb.settled();
    let pair = canonical_pair(sa, sb);
    if settled {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(k, _)| *k == pair) {
            let matched = held[pos].1;
            fleetd_infra::filecache::touch(&mut held, pos);
            return Ok(matched);
        }
    }
    // fail-open-allow: FAIL-CLOSED: the error is carried out by `?`, and any but "not there" keeps the room.
    let mut fa = fleetd_infra::fs::open_no_follow(a, OpenOptions::new().read(true), true)?;
    let mut fb = fleetd_infra::fs::open_no_follow(b, OpenOptions::new().read(true), true)?;
    let (oa, ob) = (fa.metadata()?, fb.metadata()?);
    if !oa.is_file() || !ob.is_file() || oa.len() != ob.len() {
        return Ok(false);
    }
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    let mut left = oa.len();
    let mut matched = true;
    while left > 0 {
        let n = left.min(1 << 16) as usize;
        fa.read_exact(&mut ba[..n])?;
        fb.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            matched = false;
            break;
        }
        left -= n as u64;
    }
    if matched && (fa.read(&mut ba[..1])? != 0 || fb.read(&mut bb[..1])? != 0) {
        matched = false;
    }
    if settled {
        let post_ok = fa.metadata().ok().map(|m| FileStamp::from_meta(&m)) == Some(sa)
            && fb.metadata().ok().map(|m| FileStamp::from_meta(&m)) == Some(sb)
            && sa.settled()
            && sb.settled();
        if post_ok {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            fleetd_infra::filecache::hold_newest(&mut held, SAME_BYTES_CACHE_CAP, (pair, matched), |x, y| x.0 == y.0);
        }
    }
    Ok(matched)
}

/// The job outputs of a checkout: those fabd's store holds too, `{worktree-relative path: canonical store file path}`, and the
/// paths of those it does not.
type Outputs = (BTreeMap<String, String>, Vec<PathBuf>);

/// The files a proved room keeps in a `.fab-artifacts` folder, by whether fabd's store holds each under the job it was fetched
/// from and with the same bytes. A file written or changed there after the job is none of the store's. The folders the proof
/// takes for caches by another name (`target`) are not opened. `ignored` is the proof's own ignored-file inventory ([`prove`]):
/// the same answer for the same instant, so the checkout is not listed a second time.
fn outputs_held(settings: &Settings, global: &Path, p: &Proof, ignored: &str) -> Result<Outputs, String> {
    let entry = Path::new(&p.entry);
    outputs_split(settings, global, entry, &entry.join("worktree"), ignored)
}

/// [`outputs_held`] of a room that is removed without the trash (`retire::snapshot`): Err names the first the store does not hold.
pub(crate) fn outputs_in(settings: &Settings, global: &Path, within: &Path, worktree: &Path, ignored: &str) -> Result<BTreeMap<String, String>, String> {
    let (held, loose) = outputs_split(settings, global, within, worktree, ignored)?;
    loose.first().map_or(Ok(held), |shown| Err(not_held(worktree, shown)))
}

/// The job a file under `.fab-artifacts` was fetched from; None when it lies in no job's folder or its name does not read.
fn job_of(shown: &Path) -> Option<&str> {
    let mut below = shown.iter().skip_while(|part| **part != *OUTPUTS).skip(1);
    let job = below.next()?;
    below.next()?;
    job.to_str()
}

fn not_held(worktree: &Path, shown: &Path) -> String {
    let at = worktree.join(shown);
    format!("it holds a job output fabd's store does not hold: {} ({} bytes, fetched from {}). If it can be built again (a program this lane built), `rm {}` and release again",
            shown.display(), std::fs::symlink_metadata(&at).map_or(0, |m| m.len()), job_of(shown).unwrap_or("no job"), at.display())
}

/// [`outputs_held`] of the checkout at `worktree`, whose ignored files git named NUL by NUL; a copy that lies under `within`,
/// which goes with it, proves nothing.
fn outputs_split(settings: &Settings, global: &Path, within: &Path, worktree: &Path, ignored: &str) -> Result<Outputs, String> {
    // One reading per folder: git names it whole, or, when it is not ignored as a folder, each thing in it.
    let folders: BTreeSet<PathBuf> = ignored.split_terminator('\0').filter_map(|rec| {
        let parts: Vec<&str> = rec.trim_end_matches('/').split('/').collect();
        parts.iter().position(|part| *part == OUTPUTS).map(|i| parts[..=i].iter().collect())
    }).collect();
    let store = fabd_state(settings, global).join("artifacts");
    let (mut outputs, mut loose) = (BTreeMap::new(), Vec::new());
    for folder in folders {
        let dir = worktree.join(&folder);
        plain_dir(&dir)?;
        for rel in tree_files(&dir)? {
            let shown = folder.join(&rel);
            let mut parts = rel.components();
            let job = parts.next().map(|c| c.as_os_str().to_owned()).unwrap_or_default();
            let rest = parts.as_path();
            let kept = store.join(&job);
            let mut matched = None;
            if !rest.as_os_str().is_empty() {
                for copy in [kept.join("tree").join(rest), kept.join(rest)] {
                    match same_bytes(&dir.join(&rel), &copy) {
                        Ok(true) => {
                            let real_copy = std::fs::canonicalize(&copy)
                                .map_err(|e| format!("a fetched job output cannot be compared with fabd's store: {} ({e})", rel.display()))?;
                            if !real_copy.starts_with(within) {
                                let k = shown.to_str().ok_or_else(|| format!("a fetched job output path is not UTF-8: {}", shown.display()))?;
                                let v = real_copy.to_str().ok_or_else(|| format!("a fabd store path is not UTF-8: {}", real_copy.display()))?;
                                matched = Some((k.to_owned(), v.to_owned()));
                                break;
                            }
                        }
                        Ok(false) => {}
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                        Err(e) => return Err(format!("a fetched job output cannot be compared with fabd's store: {} ({e})", rel.display())),
                    }
                }
            }
            match matched {
                Some((k, v)) => {
                    outputs.insert(k, v);
                }
                None => loose.push(shown),
            }
        }
    }
    Ok((outputs, loose))
}

/// The sha256 of a plain file, no link followed.
fn digest(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let (mut file, _) = fleetd_infra::fs::open_regular(path)?.ok_or(std::io::ErrorKind::NotFound)?;
    let (mut sum, mut buf) = (fleetd_infra::crypto::Sha256Running::new(), vec![0u8; 1 << 20]);
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(sum.hexdigest()),
            n => sum.update(&buf[..n]),
        }
    }
}

/// Neither shelving nor returning an output may replace another file at its destination.
fn move_output(from: &Path, to: &Path) -> std::io::Result<()> {
    use fleetd_infra::fs::HeldDirectory;
    let (Some(src), Some(dst), Some(name), Some(target)) = (from.parent(), to.parent(), from.file_name(), to.file_name()) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    HeldDirectory::open(src)?.rename_child_noreplace(name, &HeldDirectory::open(dst)?, target)
}

/// Move the job outputs only this proved room holds to `<its trash>/fleet-disk/<UTC stamp>-<n>/files/<path in the room>`, a
/// rename on the same filesystem, with [`OUTPUTS_RECORD`] beside them, written first: each one's path, job, size and sha256.
/// One that does not read back with that sha256 goes back and the room keeps. A room with one that lies in no job's folder, is
/// no plain file or has a name that does not read keeps them all. -> what was done, or (`live` false) what would be.
fn shelve(p: &Proof, loose: &[PathBuf], live: bool) -> Result<String, String> {
    let entry = Path::new(&p.entry);
    let shelf = entry.parent().ok_or("the entry lies in no trash")?.join(SHELF);
    let at = Shelving { entry: &p.entry, worktree: entry.join("worktree"), room: &p.room, repo: &p.repo, head: &p.head, shelf, at_s: (p.read_at_ns / 1_000_000_000) as i64, ino: p.ids[0].1 };
    shelve_at(&at, loose, live)
}

/// [`shelve`] of a room that is removed without the trash (`retire::shelve_outputs`), onto the shelf of the trash it would
/// have gone to. -> None where the store holds every output it has.
pub(crate) fn shelve_room(settings: &Settings, global: &Path, root: &Path, path: &Path, head: &str, ignored: &str) -> Result<Option<String>, String> {
    let (_, loose) = outputs_split(settings, global, path, path, ignored)?;
    if loose.is_empty() {
        return Ok(None);
    }
    let (room, repo) = (path.display().to_string(), root.display().to_string());
    let at = Shelving { entry: &room, worktree: path.to_path_buf(), room: &room, repo: &repo, head, shelf: crate::workgc::shelf_of(path, settings)?,
        at_s: crate::clock::now() as i64, ino: std::fs::metadata(path).map_err(|e| format!("the room does not read ({e})"))?.ino() };
    shelve_at(&at, &loose, true).map(Some)
}

/// The checkout whose outputs are shelved, and where to.
struct Shelving<'a> {
    entry: &'a str,
    worktree: PathBuf,
    room: &'a str,
    repo: &'a str,
    head: &'a str,
    shelf: PathBuf,
    at_s: i64,
    ino: u64,
}

// writes: fleet's own
fn shelve_at(p: &Shelving, loose: &[PathBuf], live: bool) -> Result<String, String> {
    let (worktree, shelf) = (&p.worktree, &p.shelf);
    let (mut files, mut total) = (Vec::new(), 0u64);
    for shown in loose {
        let from = worktree.join(shown);
        let md = std::fs::symlink_metadata(&from).ok().filter(|md| md.is_file());
        let (Some(md), Some(job), Some(path)) = (md, job_of(shown), shown.to_str()) else {
            return Err(not_held(worktree, shown));
        };
        let sha256 = if live { digest(&from).map_err(|e| format!("a job output only it holds does not read: {path} ({e})"))? } else { String::new() };
        total += md.len();
        files.push(json!({"path": path, "job": job, "bytes": md.len(), "sha256": sha256}));
    }
    let said = format!("; {} job output(s) only it held ({total} bytes) {}", files.len(), if live { "kept in " } else { "would be kept in " });
    if !live {
        return Ok(said + &shelf.to_string_lossy());
    }
    let now = fleetd_infra::time::UtcTimestamp::from_unix_parts(p.at_s, 0).ok_or("the clock does not read")?;
    // The checkout's inode tells apart two rooms of one second; a folder that is there already is an error, never written into.
    let unit = shelf.join(format!("{}-{}", now.format_utc_seconds().replace(['-', ':'], ""), p.ino));
    let failed = |what: &str, e: String| format!("the job outputs only it holds stay in it: {what} ({e})");
    std::fs::create_dir_all(shelf).map_err(|e| failed("no folder for them", e.to_string()))?;
    plain_dir(shelf)?;
    std::fs::create_dir(&unit).map_err(|e| failed("no folder for them", e.to_string()))?;
    let record = |rows: &[Value]| {
        let data = json!({"entry": p.entry, "room": p.room, "repo": p.repo, "head": p.head, "files": rows}).to_string();
        fleetd_infra::fs::replace_atomic(&unit.join(OUTPUTS_RECORD), data.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
    };
    record(&files).map_err(|e| failed("their record cannot be written", format!("{e:?}")))?;
    let paths = |shown: &Path| (worktree.join(shown), unit.join("files").join(shown));
    // Only the successful prefix moved. Return it even if one name has since been reclaimed; never overwrite that name.
    let unwind = |count: usize, mut why: String| {
        let mut remaining = Vec::new();
        for (shown, row) in loose[..count].iter().zip(&files).rev() {
            let (from, to) = paths(shown);
            if let Err(e) = move_output(&to, &from) {
                why.push_str(&format!("; could not return {} to {} ({e})", to.display(), from.display()));
                remaining.push(row.clone());
            }
        }
        why.push_str(&format!("; returned {} of {count} moved outputs to {}", count - remaining.len(), worktree.display()));
        if let Err(e) = record(&remaining) {
            why.push_str(&format!("; {} may still list the original plan ({e:?})", unit.join(OUTPUTS_RECORD).display()));
        }
        why
    };
    for (i, (shown, row)) in loose.iter().zip(&files).enumerate() {
        let (from, to) = paths(shown);
        to.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| move_output(&from, &to))
            .map_err(|e| unwind(i, format!("could not move {} to {} ({e})", from.display(), to.display())))?;
        if digest(&to).ok().as_deref() != row["sha256"].as_str() {
            return Err(unwind(i + 1, format!("{} did not read back the same", to.display())));
        }
    }
    Ok(said + &unit.to_string_lossy())
}

/// [`outputs_in`]'s files counted by job, for a removal's receipt: `[{job, files, bytes, copy}]`. `copy` is the folder of
/// fabd's store that holds them; `bytes` is null when a copy no longer reads.
pub(crate) fn outputs_by_job(outputs: &BTreeMap<String, String>) -> Value {
    let mut jobs: BTreeMap<(&str, &str), (u64, Option<u64>)> = BTreeMap::new();
    for (shown, copy) in outputs {
        let inside = shown.split_once(OUTPUTS).map_or(shown.as_str(), |(_, rest)| rest.trim_start_matches('/'));
        let (job, rest) = inside.split_once('/').unwrap_or((inside, ""));
        let kept = copy.strip_suffix(rest).map_or(copy.as_str(), |dir| dir.trim_end_matches('/'));
        let (files, bytes) = jobs.entry((job, kept)).or_insert((0, Some(0)));
        *files += 1;
        *bytes = bytes.zip(std::fs::metadata(copy).ok()).map(|(sum, m)| sum + m.len());
    }
    jobs.into_iter().map(|((job, copy), (files, bytes))| json!({"job": job, "files": files, "bytes": bytes, "copy": copy})).collect()
}

/// The pins under the entry's prefix now, `{ref: oid}`.
fn pins_now(timeout: Duration, p: &Proof) -> Result<BTreeMap<String, String>, String> {
    let env = [("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_DIR", p.common.as_str())];
    let ran = Git { timeout }.call(Path::new(&p.common), &["for-each-ref", "--format=%(refname) %(objectname) %(symref)", &p.prefix()],
                                    How { raw: true, read: true, unset: &crate::vcs::SELECTION_ENV, env: &env, ..How::default() });
    if !ran.ok() || !ran.err.is_empty() {
        return Err(format!("its pins do not read ({})", ran.err));
    }
    let mut out = BTreeMap::new();
    for line in ran.out.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        if f.len() != 3 || !f[2].is_empty() {
            return Err(format!("a pin under {} is symbolic or does not read", p.prefix()));
        }
        out.insert(f[0].to_owned(), f[1].to_owned());
    }
    Ok(out)
}

/// One create-or-verify transaction for every pin; a collision never overwrites.
fn pin(timeout: Duration, p: &Proof) -> Result<(), String> {
    let existing = pins_now(timeout, p)?;
    let mut lines = vec!["start".to_owned()];
    for (name, oid) in p.pins() {
        let verb = match existing.get(&name) {
            Some(at) if *at != oid => return Err(format!("a pin collides: {name}")),
            Some(_) => "verify",
            None => "create",
        };
        lines.extend(["option no-deref".to_owned(), format!("{verb} {name} {oid}")]);
    }
    lines.extend(["prepare".to_owned(), "commit".to_owned()]);
    let payload = lines.join("\n") + "\n";
    let env = [("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_DIR", p.common.as_str())];
    let ran = Git { timeout }.call(Path::new(&p.common), &["update-ref", "--stdin"],
                                    How { stdin: Some(payload.as_bytes()), unset: &crate::vcs::SELECTION_ENV, env: &env, ..How::default() });
    if !ran.ok() {
        return Err(format!("the pin transaction did not commit ({})", ran.err));
    }
    Ok(())
}

/// Whether every pin a proof names resolves to its object, and nothing else sits under its prefix.
fn pinned(timeout: Duration, p: &Proof) -> Result<(), String> {
    let want: BTreeMap<String, String> = p.pins().into_iter().collect();
    if pins_now(timeout, p)? != want {
        return Err(format!("its pins under {} are not the commits it names", p.prefix()));
    }
    // A ref can still print the right oid after a blob has gone missing. Check the named
    // snapshots (not their entire ancestry) locally, both at release and before reaping.
    let input = want.values().map(|oid| format!("{oid}\n")).collect::<String>();
    let env = [("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_DIR", p.common.as_str()),
               ("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_NO_LAZY_FETCH", "1")];
    let checked = Git { timeout }.call(Path::new(&p.common),
        &["rev-list", "--objects", "--no-walk=unsorted", "--missing=error", "--count", "--stdin"],
        How { stdin: Some(input.as_bytes()), read: true, unset: &crate::vcs::SELECTION_ENV, env: &env, ..How::default() });
    if !checked.ok() || !checked.err.is_empty() || !matches!(checked.out.parse::<u64>(), Ok(1..)) {
        return Err(format!("the snapshots pinned under {} are not all readable", p.prefix()));
    }
    Ok(())
}

/// Release one trashed room: prove it, pin what it names, prove it again unchanged, and write its receipt last. Err is why
/// it keeps; nothing is written then but pins, which only keep objects.
// writes: fleet's own
pub fn release(settings: &Settings, global: &Path, entry: &Path) -> Result<Proof, String> {
    let read_at_ns = wall_ns();
    std::thread::sleep(READ_TICK);
    let (mut p, ignored) = prove(settings, global, entry, read_at_ns)?;
    let (outputs, loose) = outputs_held(settings, global, &p, &ignored)?;
    if !loose.is_empty() {
        let shelved = shelve(&p, &loose, true)?;
        // The move changed the room, so it is proved from a new reading of the clock.
        return release(settings, global, entry).map(|p| Proof { shelved, ..p });
    }
    let timeout = settings.retire.git_timeout;
    pin(timeout, &p)?;
    pinned(timeout, &p)?;
    let (again, ignored_again) = prove(settings, global, entry, read_at_ns)?;
    let held = (outputs, loose);
    if again != p || outputs_held(settings, global, &again, &ignored_again)? != held {
        return Err("it changed while its commits were pinned".into());
    }
    p.outputs = held.0;
    let path = receipt_path(global, &p.entry);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("the receipt directory cannot be made ({e})"))?;
    }
    let mut bytes = fleetd_infra::json::encode(&p.json()).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the receipt cannot be written ({e:?})"))?;
    Ok(p)
}

/// The reap's check (fleetd-housekeeping `gc_trash::released`): the entry's receipt reads, is bound to this entry as it
/// lies now (real path, room and collection, `worktree` and `admin` identity, the admin digests), and every pin it names
/// still resolves. -> the receipt's `read_at_ns`, past which no node under the entry may have changed. Err is why it keeps.
pub fn verify(global: &Path, entry: &Path, timeout: Duration) -> Result<i128, String> {
    let real = std::fs::canonicalize(entry).map_err(|e| format!("{} cannot be resolved ({e})", entry.display()))?;
    let real_s = real.to_string_lossy().into_owned();
    let raw = small(&receipt_path(global, &real_s))?.ok_or("no release receipt")?;
    let p = serde_json::from_slice::<Value>(&raw).ok().as_ref().and_then(Proof::from_json).ok_or("its release receipt does not read")?;
    if p.entry != real_s || Some(p.name.as_str()) != real.file_name().and_then(|n| n.to_str()) {
        return Err("its release receipt names another entry".into());
    }
    let doc: Value = serde_json::from_slice(&small(&real.join("collect.json"))?.ok_or("collect.json is gone")?).map_err(|_| "collect.json is not JSON".to_owned())?;
    if doc["room"].as_str() != Some(p.room.as_str()) || doc["repo"].as_str() != Some(p.repo.as_str()) || doc["collected_at"].as_i64() != Some(p.collected_at) {
        return Err("its release receipt names another room or collection".into());
    }
    if vec![plain_dir(&real.join("worktree"))?, plain_dir(&real.join("admin"))?] != p.ids {
        return Err("its worktree or admin is not the one its receipt names".into());
    }
    for f in DIGESTED {
        let now = small(&real.join("admin").join(f))?.map(|b| sha256_hex(&b)).unwrap_or_default();
        if p.digests.get(f).map_or("", String::as_str) != now {
            return Err(format!("its admin {f} changed since its release receipt"));
        }
    }
    pinned(timeout, &p)?;
    let worktree = real.join("worktree");
    for (rel, copy) in &p.outputs {
        let copy_path = Path::new(copy);
        let held = match same_bytes(&worktree.join(rel), copy_path) {
            Ok(true) => std::fs::canonicalize(copy_path).map(|c| !c.starts_with(&real)).unwrap_or(false),
            Ok(false) => false,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => false,
            Err(e) => return Err(format!("its job output {rel} cannot be compared with fabd's store ({e})")),
        };
        if !held {
            return Err(format!("its job output {rel} is no longer held by fabd's store"));
        }
    }
    Ok(p.read_at_ns)
}

/// What one release pass did.
#[derive(Debug, Default)]
pub struct Released {
    pub lines: Vec<String>,
    /// Entries released this pass (live), or that would be (dry).
    pub released: Vec<String>,
    pub kept: usize,
    pub errors: usize,
}

/// One room a pass refused.
#[derive(serde::Serialize, serde::Deserialize)]
struct Refusal {
    why: String,
    /// When it was last tried (epoch seconds).
    at: i64,
    mark: String,
}

/// What a refused entry looked like, and to which rules: the (device, inode, change time) of it, its checkout and its admin.
fn mark(entry: &Path) -> String {
    std::iter::once(RULES.to_string()).chain([entry.to_path_buf(), entry.join("worktree"), entry.join("admin")].iter().map(|p| match std::fs::symlink_metadata(p) {
        Ok(md) => format!("{}:{}:{}.{}", md.dev(), md.ino(), md.ctime(), md.ctime_nsec()),
        Err(e) => crate::text::strerror(&e),
    })).collect::<Vec<_>>().join(" ")
}

/// The reasons and how many rooms carry each, most first. What follows a colon or a bracket is one room's own.
fn reasons<'a>(whys: impl Iterator<Item = &'a str>) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for why in whys {
        *counts.entry(why.split([':', '(']).next().unwrap_or(why).trim()).or_default() += 1;
    }
    let mut counts: Vec<(&str, usize)> = counts.into_iter().collect();
    counts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    if counts.is_empty() { String::new() } else { format!(" ({})", counts.iter().map(|(why, n)| format!("{n}: {why}")).collect::<Vec<_>>().join("; ")) }
}

/// Release trashed rooms in work gc's trash (the configured one and every per-mount trash it registered) that hold no valid
/// receipt yet, for `work.trash_release_max_s`: those no pass tried first, oldest first, then those refused longest ago, and
/// last a look at those with a receipt, which waits for the reap. The clock is asked before each room, never inside one, and
/// at least one is looked at. A room refused less than `work.trash_release_retry_h` ago that has not changed since is passed
/// over. A dry pass (`live` false) proves and names, writing no pin, no receipt and no refusal. The last line says what the
/// pass did.
pub fn pass(settings: &Settings, global: &Path, live: bool, now_s: i64) -> Released {
    let (started, max_s) = (std::time::Instant::now(), settings.trash_release_max_s);
    let mut out = Released::default();
    let trash = match crate::workgc::trash_root(&settings.gc_trash_dir) {
        Ok(t) => t,
        Err(e) => {
            out.errors += 1;
            out.lines.push(format!("trash-release: {e}"));
            return out;
        }
    };
    let book = global.join(REFUSED);
    // An unreadable book costs tries, never a room: every refused one is tried again.
    let mut refused: BTreeMap<String, Refusal> = match small(&book) {
        Ok(None) => BTreeMap::new(),
        Ok(Some(raw)) => serde_json::from_slice(&raw).unwrap_or_else(|e| {
            out.lines.push(format!("trash-release: the refusals did not read, so each is tried again: {e}"));
            BTreeMap::new()
        }),
        Err(e) => {
            out.lines.push(format!("trash-release: the refusals did not read, so each is tried again: {e}"));
            BTreeMap::new()
        }
    };
    let entries: Vec<PathBuf> = crate::workgc::trash_entries(&trash.dir).into_iter().flat_map(|(_, entries)| entries.into_iter().map(|(_, entry)| entry)).collect();
    let key = |entry: &Path| std::fs::canonicalize(entry).unwrap_or_else(|_| entry.to_path_buf()).to_string_lossy().into_owned();
    let here: BTreeSet<String> = entries.iter().map(|e| key(e)).collect();
    refused.retain(|entry, _| here.contains(entry));
    let retry_s = (settings.trash_release_retry_h * 3600.0) as i64;
    let mut waiting = Vec::new();
    let mut due: Vec<(bool, i64, String, PathBuf)> = Vec::new();
    for entry in entries {
        let k = key(&entry);
        match refused.get(&k) {
            Some(r) if (0..retry_s).contains(&now_s.saturating_sub(r.at)) && r.mark == mark(&entry) => waiting.push(r.why.clone()),
            r => due.push((receipt_path(global, &k).exists(), r.map_or(0, |r| r.at), k, entry)),
        }
    }
    due.sort_by_key(|(receipt, at, _, _)| (*receipt, *at));
    let timeout = settings.retire.git_timeout;
    let (mut tried, mut left) = (0usize, 0usize);
    let mut whys = Vec::new();
    for (n, (receipt, _, k, entry)) in due.into_iter().enumerate() {
        if n > 0 && started.elapsed().as_secs_f64() >= max_s {
            left += usize::from(!receipt);
            continue;
        }
        if verify(global, &entry, timeout).is_ok() {
            refused.remove(&k);
            continue;
        }
        tried += 1;
        let got = if live {
            release(settings, global, &entry)
        } else {
            prove(settings, global, &entry, wall_ns()).and_then(|(mut p, ignored)| {
                let (outputs, loose) = outputs_held(settings, global, &p, &ignored)?;
                if !loose.is_empty() {
                    p.shelved = shelve(&p, &loose, false)?;
                }
                p.outputs = outputs;
                Ok(p)
            })
        };
        match got {
            Ok(p) => {
                out.lines.push(format!("trash-release: {} {} ({} pinned under {}){}", if live { "RELEASED" } else { "[DRY] would release" },
                                       entry.display(), p.roots.len() + p.trees.len() + p.blobs.len(), p.prefix(), p.shelved));
                out.released.push(entry.to_string_lossy().into_owned());
                refused.remove(&k);
            }
            Err(why) => {
                out.kept += 1;
                out.lines.push(format!("trash-release: KEPT {}: {why}", entry.display()));
                refused.insert(k, Refusal { why: why.clone(), at: now_s, mark: mark(&entry) });
                whys.push(why);
                // Each one is on disk before the next is tried: a cut pass does not start over on the same rooms.
                if live {
                    remember(&book, &refused, &mut out);
                }
            }
        }
    }
    if live && (tried > 0 || book.exists()) {
        remember(&book, &refused, &mut out);
    }
    out.lines.push(format!("trash-release: tried {tried}, {} {}, refused {}{}; {} refused earlier wait for their next try{}; {left} not looked at yet; took {:.0} s of {max_s}",
                           if live { "released" } else { "would release" }, out.released.len(), out.kept, reasons(whys.iter().map(String::as_str)),
                           waiting.len(), reasons(waiting.iter().map(String::as_str)), started.elapsed().as_secs_f64()));
    out
}

// writes: fleet's own
fn remember(book: &Path, refused: &BTreeMap<String, Refusal>, out: &mut Released) {
    let wrote = serde_json::to_vec(refused).map_err(|e| e.to_string()).and_then(|bytes| {
        if let Some(dir) = book.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        fleetd_infra::fs::replace_atomic(book, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{e:?}"))
    });
    if let Err(e) = wrote {
        out.errors += 1;
        out.lines.push(format!("trash-release: the refusals cannot be written, so the next pass tries the same rooms: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt() -> Value {
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        json!({"schema": SCHEMA, "entry": "/t/room-1", "name": "room-1", "room": "/w/room", "repo": "/w/repo", "collected_at": 1,
               "common": "/w/repo/.git", "head": a, "roots": [a, b], "trees": [], "ids": [[1, 2], [1, 3]],
               "digests": {"HEAD": ""}, "outputs": {}, "read_at_ns": 5, "pins": "refs/rescue/trash/room-1/"})
    }

    /// danger: lost-data: a later move fails after the only copy of an earlier output left the room.
    #[test]
    fn partial_shelf_returns_prior_outputs() {
        let root = std::env::temp_dir().join(format!("partial-shelf-{}-{}", std::process::id(), wall_ns()));
        std::fs::create_dir(&root).unwrap();
        let mut p = Proof::from_json(&receipt()).unwrap();
        p.entry = root.join("room-1").to_str().unwrap().into();
        p.read_at_ns = wall_ns();
        let rel = PathBuf::from(".fab-artifacts/job_a/result");
        let source = Path::new(&p.entry).join("worktree").join(&rel);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, b"only copy").unwrap();
        // Both pass preflight; the second source is absent when its turn comes.
        let why = shelve(&p, &[rel.clone(), rel], true).unwrap_err();
        let restored = std::fs::read(&source);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(restored.as_deref().ok(), Some(&b"only copy"[..]), "{why}");
    }

    #[test]
    fn a_whole_receipt_reads() {
        assert!(Proof::from_json(&receipt()).is_some());
    }

    #[test]
    fn a_pre_change_schema1_or_malformed_outputs_receipt_is_no_receipt() {
        let mut old = receipt();
        old["schema"] = json!(1);
        old.as_object_mut().unwrap().remove("outputs");
        assert!(Proof::from_json(&old).is_none(), "schema-1 receipt written before outputs_held must not read");
        for bad in [json!([]), json!(null), json!({"../escape": "/store/a"}), json!({"": "/store/a"}), json!({".fab-artifacts/job_a/x": "relative/store/x"})] {
            let mut v = receipt();
            v["outputs"] = bad.clone();
            assert!(Proof::from_json(&v).is_none(), "outputs = {bad} must not read as a receipt");
        }
    }

    #[test]
    fn a_malformed_or_incomplete_pin_set_is_no_receipt() {
        for (key, bad) in [("roots", json!(["a".repeat(40), "zz"])), ("roots", json!(["a".repeat(40), 7])), ("roots", json!(["a".repeat(40), "B".repeat(40)])),
                           ("blobs", json!(["c".repeat(39)])), ("blobs", json!("c".repeat(40))), ("trees", json!(["c".repeat(39)])), ("trees", json!("c".repeat(40))), ("roots", json!([]))] {
            let mut v = receipt();
            v[key] = bad.clone();
            assert!(Proof::from_json(&v).is_none(), "{key} = {bad} must not read as a receipt");
        }
    }

    #[test]
    fn a_head_the_pins_do_not_name_is_no_receipt() {
        let mut v = receipt();
        v["head"] = json!("c".repeat(40));
        assert!(Proof::from_json(&v).is_none(), "a HEAD outside the pinned roots must not read as a receipt");
        v["head"] = json!("not an id");
        assert!(Proof::from_json(&v).is_none());
    }

    /// danger: refusal: without this guard, an overly broad admin-cache predicate could skip unknown per-worktree state during retirement or trash release
    #[test]
    fn admin_cache_matches_twice_index_and_staged_tmp_only() {
        assert!(retire::is_admin_cache("twice-index-v1.bin"));
        assert!(retire::is_admin_cache("twice-index-v2.bin"));
        assert!(retire::is_admin_cache("twice-index-v2.bin.12345.0123456789abcdef0123456789abcdef.tmp"));
        for bad in [
            "twice-index-v.bin",
            "twice-index-v2.bin.keep",
            "twice-index-v2.bin.tmp",
            "twice-index-v2.bin.12345.zzzz.tmp",
            "twice-index-v2.bin.abc.0123.tmp",
            "twice-index-v2.bin.lock",
            "other.bin",
        ] {
            assert!(!retire::is_admin_cache(bad), "{bad} must not match admin cache");
        }
    }

    /// danger: stuck: work.release (retire::retire) calls keepsakes -> outputs_in -> same_bytes 3x per call and trash_release::release/verify calls it 3x more, re-reading 6x of every .fab-artifacts binary (1,063 MiB in 9 live work.release calls)
    #[test]
    fn same_bytes_caches_settled_pairs_and_fast_paths_hardlinks_while_failing_closed() {
        let dir = std::env::temp_dir().join(format!(
            "g5-same-bytes-cache-{}-{}",
            std::process::id(),
            wall_ns()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let payload = vec![0x5Au8; 4 << 20];
        let a = dir.join("wt_bin");
        let b = dir.join("store_bin");
        let linked = dir.join("hardlink_bin");
        std::fs::write(&a, &payload).unwrap();
        std::fs::write(&b, &payload).unwrap();
        std::fs::hard_link(&b, &linked).unwrap();

        // Advance test clock past the 2 s racy-clean settle window so settled FileStamp caching engages.
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        // 1. Hardlink fast-path: same (dev, ino) proves identical bytes in 0 B read.
        let m_hl = fleetd_infra::proc::thread_read_mark();
        assert!(same_bytes(&linked, &b).unwrap(), "hardlink pair must match");
        let hl_delta = fleetd_infra::proc::thread_read_delta(m_hl).unwrap_or(0);
        assert!(hl_delta < 64 * 1024, "hardlink same_bytes must not stream files (read {hl_delta} B)");

        // 2. Cold copy pair reads once; 2nd and 3rd calls on settled pair must hit cache (< 64 KiB).
        assert!(same_bytes(&a, &b).unwrap(), "equal copies must match");
        let m_warm = fleetd_infra::proc::thread_read_mark();
        assert!(same_bytes(&a, &b).unwrap(), "2nd settled call must match");
        assert!(same_bytes(&b, &a).unwrap(), "3rd reversed settled call must match");
        let warm_delta = fleetd_infra::proc::thread_read_delta(m_warm).unwrap_or(0);
        assert!(
            warm_delta < 64 * 1024,
            "warm settled same_bytes over 4 MiB pair read {warm_delta} B (expected < 64 KiB)"
        );

        // 4. Fail-closed on 1-byte mutation (same length) and symlink swap.
        let mut mutated = payload.clone();
        mutated[2 << 20] ^= 0xFF;
        std::fs::write(&a, &mutated).unwrap();
        assert!(!same_bytes(&a, &b).unwrap(), "mutated file must not match");

        let sym = dir.join("sym_bin");
        std::os::unix::fs::symlink(&b, &sym).unwrap();
        assert!(!same_bytes(&sym, &b).unwrap(), "symlink must fail closed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: release: without this guard, outputs_held re-lists the checkout's ignored files the proof already named —
    /// a second `ls-files --others` pair per proof, twice per release.
    #[test]
    fn outputs_held_takes_the_proofs_ignored_inventory_without_a_second_listing() {
        fn git_fixture(cwd: &Path, args: &[&str]) {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_ATTR_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        let pid = std::process::id();
        let base = std::env::temp_dir().join(format!("g5-trash-release-shared-ignored-{pid}-{}", wall_ns()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let room = base.join("room");
        let global = base.join("global");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        git_fixture(&repo, &["init", "-q", "-b", "main"]);
        git_fixture(&repo, &["config", "user.name", "t"]);
        git_fixture(&repo, &["config", "user.email", "t@t"]);
        git_fixture(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README.md"), b"hello\n").unwrap();
        git_fixture(&repo, &["add", "."]);
        git_fixture(&repo, &["commit", "-q", "-m", "init"]);
        git_fixture(&repo, &["worktree", "add", "-q", "-b", "lane/x", room.to_str().unwrap(), "HEAD"]);
        std::fs::write(room.join("work.txt"), b"w\n").unwrap();
        git_fixture(&room, &["add", "."]);
        git_fixture(&room, &["commit", "-q", "-m", "room"]);
        // The trashed shape gc leaves: the room and its admin moved under the entry, collect.json naming where it was.
        let entry = base.join("trash-entry");
        std::fs::create_dir_all(&entry).unwrap();
        let admin = String::from_utf8(
            std::process::Command::new("git").current_dir(&room).args(["rev-parse", "--absolute-git-dir"])
                .env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output().unwrap().stdout).unwrap().trim().to_owned();
        std::fs::rename(&room, entry.join("worktree")).unwrap();
        std::fs::rename(&admin, entry.join("admin")).unwrap();
        std::fs::write(entry.join("collect.json"),
            serde_json::json!({"room": room, "repo": repo, "collected_at": 1, "record_only": false}).to_string()).unwrap();

        let settings = Settings::from_values(&serde_json::Map::new()).unwrap();
        let (p, ignored) = prove(&settings, &global, &entry, wall_ns())
            .unwrap_or_else(|why| panic!("a clean trashed room proves: {why}"));
        let before = crate::git::thread_git_execs();
        let held = outputs_held(&settings, &global, &p, &ignored).unwrap();
        let execs = crate::git::thread_git_execs() - before;
        assert!(held.0.is_empty() && held.1.is_empty(), "no .fab-artifacts folder, nothing to hold: {held:?}");
        assert_eq!(execs, 0, "outputs_held must not spawn git: it reads the proof's ignored inventory, got {execs} execs");

        let _ = std::fs::remove_dir_all(&base);
    }
}
