//! gen3 `fire/store.py` — the NON-HOME half: one box's trajectories, their records and their sealed logs.
//!
//! WHAT IS PORTED (`fire/store.py:64-344`): `Home`'s path layout (`tdir`/`record_path`/`log_path`/`files`), the record
//! lifecycle (`new_id`/`create`/`load`/`save`/`ids`/`all`/`ancestors`/`subtree`), and the log append with its seal.
//!
//! WHAT IS DELIBERATELY NOT, so a reader sees the boundary: **the HOME RESOLVER.** gen3 `store.home()` falls back to
//! `fleethome.resolve(environ)`, which gen5 does not have yet (a duty-0 extraction is in flight). This module takes the
//! root as a PARAMETER and never resolves one — the same shape gen3 already supports through its own `global_dir`
//! argument, which skips `fleethome.resolve` entirely. When the resolver lands, the caller composes it; no second
//! resolver is written here.
//!
//! THE PROPERTIES THAT MATTER, each from gen3's own code:
//! - `create` on an id that already exists returns the record AS IT STANDS and `false` — a child or start retried
//!   after a crash is not started twice (gen3 T1).
//! - An id that could escape the tree is REFUSED before it reaches a path: empty, containing `/`, or starting with `.`.
//! - `all()` keeps an unreadable record as `{"id", "state":"unreadable"}` rather than dropping it, so a corrupt
//!   trajectory is visible instead of missing.
//! - The four things a run must not read from the machine behind a test's back are HANDED IN (clock, token, pid,
//!   host), which is what makes the store testable without faking the world.

use fleetd_infra::{fs::chain, json, time::UtcTimestamp};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// These are Gen3 ledgerfile's append policy; tasks keeps its own configured bounds.
const MAX_LOG_ROW_BYTES: usize = 64 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(5);
const SEAL_CACHE_LIMIT: usize = 128;

/// gen3 `TERMINAL`: a trajectory is ready, running or waiting until it ends in one of these.
pub const TERMINAL: [&str; 3] = ["done", "failed", "declined"];

/// gen3 `TRAJ_ENV`: the environment name every process a step starts carries.
pub const TRAJ_ENV: &str = "FLEET_FIRE_TRAJECTORY";

/// gen3 `stamp(t)`: one UTC epoch as the Fleet timestamp spelling.
pub fn stamp(epoch: f64) -> String {
    UtcTimestamp::from_unix_parts(epoch.trunc() as i64, 0)
        .map_or_else(|| "1970-01-01T00:00:00Z".to_owned(), UtcTimestamp::format_utc_seconds)
}

/// The four machine facts a run must not read behind a test's back, handed in rather than read (gen3's design D1).
pub trait Machine {
    fn clock(&self) -> f64;
    fn token(&self, nbytes: usize) -> String;
    fn pid(&self) -> u32;
    fn host(&self) -> String;
}

/// One box's trajectories (gen3 `Home`).
pub struct Home<'m> {
    root: PathBuf,
    machine: &'m dyn Machine,
    seals: Mutex<VecDeque<(PathBuf, chain::Seal)>>,
}

fn str_field<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn make_private_err(dir: &Path) -> Result<(), String> {
    make_private(dir).map_err(|e| format!("{} did not create ({e})", dir.display()))
}

impl<'m> Home<'m> {
    /// The trajectories under `root` — gen3's own `global_dir`/`root` argument, which skips `fleethome.resolve`.
    pub fn at(root: impl Into<PathBuf>, machine: &'m dyn Machine) -> Self { Self { root: root.into(), machine, seals: Mutex::default() } }
    pub fn root(&self) -> &Path { &self.root }
    pub fn stamp(&self) -> String { stamp(self.machine.clock()) }
    /// A token of `nbytes` from this home's machine, for an id a caller composes (gen3 `h.token(n)`).
    pub fn machine_token(&self, nbytes: usize) -> String { self.machine.token(nbytes) }

    /// gen3 `tdir`: a trajectory's directory. An id that could escape the tree is refused BEFORE it becomes a path.
    pub fn tdir(&self, tid: &str) -> Result<PathBuf, String> {
        if tid.is_empty() || tid.contains('/') || tid.starts_with('.') { return Err(format!("not a trajectory id: {tid:?}")); }
        Ok(self.root.join("traj").join(tid))
    }

    pub fn record_path(&self, tid: &str) -> Result<PathBuf, String> { Ok(self.tdir(tid)?.join("record.json")) }
    pub fn log_path(&self, tid: &str) -> Result<PathBuf, String> { Ok(self.tdir(tid)?.join("log.jsonl")) }

    /// gen3 `files`: the trajectory's file folder, created private (0700) on demand.
    pub fn files(&self, tid: &str) -> Result<PathBuf, String> {
        let dir = self.tdir(tid)?.join("files");
        make_private_err(&dir)?;
        Ok(dir)
    }

    /// gen3 `create`: write a NEW record. An id that already exists is returned AS IT STANDS with `false` — a child or
    /// start retried after a crash is not started twice (T1).
    pub fn create(&self, rec: &mut Map<String, Value>) -> Result<(Map<String, Value>, bool), String> {
        let tid = str_field(rec, "id").unwrap_or("").to_owned();
        let dir = self.tdir(&tid)?;
        if let Some(parent) = dir.parent() { make_private_err(parent)?; }
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok((self.load(&tid)?, false)),
            Err(e) => return Err(format!("{} did not create ({e})", dir.display())),
        }
        rec.entry("created").or_insert_with(|| Value::String(self.stamp()));
        rec.entry("host").or_insert_with(|| Value::String(self.machine.host()));
        self.save(rec)?;
        let data: Map<String, Value> = ["competency", "parent", "cut", "evoked_by", "model", "budget", "scope", "host", "login"]
            .into_iter().filter_map(|k| rec.get(k).map(|v| (k.to_owned(), v.clone()))).collect();
        self.log(&tid, "created", &data)?;
        Ok((rec.clone(), true))
    }

    /// gen3 `load`, including its migration: a record written before a node's children were one map folds its old
    /// `given` and `children` into `kids`, so an older record reads in the current shape rather than failing.
    pub fn load(&self, tid: &str) -> Result<Map<String, Value>, String> {
        let path = self.record_path(tid)?;
        let text = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false)
            .map(|(b, _)| String::from_utf8_lossy(&b).into_owned())
            .map_err(|e| format!("{} did not read ({e})", path.display()))?;
        let Value::Object(mut rec) = json::decode::<Value>(text.as_bytes()).map_err(|e| format!("{} is not JSON ({e})", path.display()))? else {
            return Err(format!("{} is not a trajectory record", path.display()));
        };
        if !rec.contains_key("kids") {
            let mut given = rec.remove("given").and_then(|v| v.as_object().cloned()).unwrap_or_default();
            let mut names: Vec<String> = given.keys().cloned().chain(
                rec.remove("children").and_then(|v| v.as_array().cloned()).into_iter().flatten().filter_map(|c| c.as_str().map(str::to_owned)),
            ).collect();
            names.sort();
            names.dedup();
            let kids = names.into_iter().map(|cid| {
                let g = given.remove(&cid).unwrap_or_else(|| Value::Object(map_of([("tokens", Value::from(0)), ("requests", Value::from(0))])));
                (cid, Value::Object(map_of([("role", Value::String("fork".into())), ("batch", Value::Null), ("given", g)])))
            }).collect();
            rec.insert("kids".into(), Value::Object(kids));
        }
        Ok(rec)
    }

    /// gen3 `save`: the record stamped and written private (0600), sorted keys and one-space indent.
    pub fn save(&self, rec: &mut Map<String, Value>) -> Result<(), String> {
        rec.insert("updated".into(), Value::String(self.stamp()));
        let path = self.record_path(str_field(rec, "id").unwrap_or(""))?;
        // gen3 `json.dumps(rec, indent=1, sort_keys=True)`: serde_json's pretty printer uses two spaces, and gen3 uses
        // ONE, so the first indent is re-spaced rather than left as a near-miss a reader would not notice.
        write_private_json(&path, rec, "record")
    }

    /// gen3 `ids`: every trajectory id under the root, sorted; a root with no `traj` folder has none.
    pub fn ids(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.root.join("traj")).into_iter().flatten().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        out.sort();
        out
    }

    /// gen3 `all`: every record, with an unreadable one KEPT as `{"id","state":"unreadable"}` rather than dropped, so a
    /// corrupt trajectory is visible instead of missing.
    pub fn all(&self) -> Vec<Map<String, Value>> {
        self.ids().into_iter().map(|tid| {
            self.load(&tid).unwrap_or_else(|_| map_of([("id", Value::String(tid)), ("state", Value::String("unreadable".into()))]))
        }).collect()
    }

    /// gen3 `ancestors`: `[parent, grandparent, ...]`, stopping at a cycle or an unreadable link.
    pub fn ancestors(&self, tid: &str) -> Vec<String> {
        let (mut out, mut seen) = (Vec::new(), std::collections::BTreeSet::new());
        let parent_of = |id: &str| self.load(id).ok().and_then(|r| str_field(&r, "parent").map(str::to_owned));
        let mut cur = parent_of(tid);
        while let Some(name) = cur {
            if !seen.insert(name.clone()) { break; }
            cur = parent_of(&name);
            out.push(name);
        }
        out
    }

    /// gen3 `subtree`: this trajectory and every descendant.
    pub fn subtree(&self, tid: &str) -> Vec<String> {
        let (every, mut out, mut todo) = (self.all(), Vec::new(), vec![tid.to_owned()]);
        while let Some(cur) = todo.pop() {
            for r in &every {
                if let Some(id) = str_field(r, "id").filter(|_| str_field(r, "parent") == Some(cur.as_str())) { todo.push(id.to_owned()); }
            }
            out.push(cur);
        }
        out
    }

    /// A sealed append of one already-shaped row to any path under this home — the stops ledger is a chained log too
    /// (gen3 `stops.ledger` goes through the same `ledgerfile.append`), and it is not a trajectory's own log.
    pub fn append_row(&self, path: &std::path::Path, row: &Map<String, Value>) -> Result<(), String> {
        self.encode_and_append(path, row, "row")
    }

    /// gen3 `log`: one row of what happened (C6), appended under the file's seal.
    pub fn log(&self, tid: &str, kind: &str, data: &Map<String, Value>) -> Result<(), String> {
        let path = self.log_path(tid)?;
        self.append(&path, kind, data)
    }

    fn encode_and_append(&self, path: &Path, row: &Map<String, Value>, label: &str) -> Result<(), String> {
        let mut line = json::encode(&Value::Object(row.clone())).map_err(|e| format!("{label} did not encode ({e})"))?;
        line.push(b'\n');
        self.sealed_append(path, &line)
    }

    /// The sealed chain append itself, shared by a trajectory log and the stops ledger: one flock, one seal, the same
    /// FLCHAIN2 form gen3's `ledgerfile.append` writes.
    fn sealed_append(&self, path: &Path, line: &[u8]) -> Result<(), String> {
        let failed = |why: &dyn std::fmt::Display| format!("the sealed log {} could not be appended ({why})", path.display());
        if line.len() > MAX_LOG_ROW_BYTES { return Err(failed(&format_args!("row exceeds {MAX_LOG_ROW_BYTES} bytes"))); }
        if let Some(parent) = path.parent() { make_private(parent).map_err(|e| failed(&e))?; }
        let _guard = chain::lock(path, Instant::now() + LOCK_WAIT, LOCK_POLL).map_err(|e| failed(&e))?;
        let mut seal = {
            let mut seals = self.seals.lock().unwrap_or_else(|e| e.into_inner());
            seals.iter().position(|(key, _)| key == path).and_then(|i| seals.remove(i)).map(|(_, seal)| seal)
        };
        chain::append_bytes(path, &mut seal, line).map_err(|e| failed(&e))?;
        if let Some(seal) = seal {
            let mut seals = self.seals.lock().unwrap_or_else(|e| e.into_inner());
            seals.push_back((path.to_path_buf(), seal));
            while seals.len() > SEAL_CACHE_LIMIT { seals.pop_front(); }
        }
        Ok(())
    }

    fn append(&self, path: &Path, kind: &str, data: &Map<String, Value>) -> Result<(), String> {
        if data.contains_key("at") || data.contains_key("kind") {
            return Err("a log row's own fields are kind and at; name the caller's field otherwise".to_owned());
        }
        let mut row = data.clone();
        row.extend([("kind".into(), Value::String(kind.to_owned())), ("at".into(), Value::String(self.stamp())), ("pid".into(), Value::from(self.machine.pid()))]);
        self.encode_and_append(path, &row, "log row")
    }
}

/// Build a `serde_json::Map` from key-value pairs.
pub(crate) fn map_of<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// Write a JSON object with gen3's one-space indent and trailing newline, atomically at mode 0600.
pub(crate) fn write_private_json(path: &Path, rec: &Map<String, Value>, encode_label: &str) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&Value::Object(rec.clone())).map_err(|e| format!("{encode_label} did not encode ({e})"))?;
    let mut bytes = one_space_indent(&text).into_bytes();
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{} did not write ({e})", path.display()))
}

/// gen3's one-space indent: serde_json pretty-prints with two spaces, so each line's leading indent is halved.
fn one_space_indent(pretty: &str) -> String {
    pretty.lines().map(|line| {
        let depth = line.len() - line.trim_start_matches(' ').len();
        &line[depth - depth / 2..]
    }).collect::<Vec<_>>().join("\n")
}

/// Create a directory private (0700), leaving an existing one's mode alone — gen3's `makedirs(mode=0o700)`.
pub(crate) fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.is_dir() { Ok(()) } else { std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) }
}
