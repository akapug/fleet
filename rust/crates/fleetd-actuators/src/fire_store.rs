
use fleetd_infra::{fs::chain, json, time::UtcTimestamp};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_LOG_ROW_BYTES: usize = 64 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(5);
const SEAL_CACHE_LIMIT: usize = 128;

pub const TERMINAL: [&str; 3] = ["done", "failed", "declined"];

pub const TRAJ_ENV: &str = "FLEET_FIRE_TRAJECTORY";

pub fn stamp(epoch: f64) -> String {
    UtcTimestamp::from_unix_parts(epoch.trunc() as i64, 0)
        .map_or_else(|| "1970-01-01T00:00:00Z".to_owned(), UtcTimestamp::format_utc_seconds)
}

pub trait Machine {
    fn clock(&self) -> f64;
    fn token(&self, nbytes: usize) -> String;
    fn pid(&self) -> u32;
    fn host(&self) -> String;
}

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
    pub fn at(root: impl Into<PathBuf>, machine: &'m dyn Machine) -> Self { Self { root: root.into(), machine, seals: Mutex::default() } }
    pub fn root(&self) -> &Path { &self.root }
    pub fn now(&self) -> f64 { self.machine.clock() }
    pub fn stamp(&self) -> String { stamp(self.now()) }
    pub fn machine_token(&self, nbytes: usize) -> String { self.machine.token(nbytes) }

    pub fn tdir(&self, tid: &str) -> Result<PathBuf, String> {
        if tid.is_empty() || tid.contains('/') || tid.starts_with('.') { return Err(format!("not a trajectory id: {tid:?}")); }
        Ok(self.root.join("traj").join(tid))
    }

    pub fn record_path(&self, tid: &str) -> Result<PathBuf, String> { Ok(self.tdir(tid)?.join("record.json")) }
    pub fn log_path(&self, tid: &str) -> Result<PathBuf, String> { Ok(self.tdir(tid)?.join("log.jsonl")) }

    pub fn files(&self, tid: &str) -> Result<PathBuf, String> {
        let dir = self.tdir(tid)?.join("files");
        make_private_err(&dir)?;
        Ok(dir)
    }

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

    pub fn save(&self, rec: &mut Map<String, Value>) -> Result<(), String> {
        rec.insert("updated".into(), Value::String(self.stamp()));
        let path = self.record_path(str_field(rec, "id").unwrap_or(""))?;
        write_private_json(&path, rec, "record")
    }

    pub fn ids(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.root.join("traj")).into_iter().flatten().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        out.sort();
        out
    }

    pub fn all(&self) -> Vec<Map<String, Value>> {
        self.ids().into_iter().map(|tid| {
            self.load(&tid).unwrap_or_else(|_| map_of([("id", Value::String(tid)), ("state", Value::String("unreadable".into()))]))
        }).collect()
    }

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

    pub fn subtree(&self, tid: &str) -> Vec<String> {
        let (every, mut out, mut todo) = (self.all(), Vec::new(), vec![tid.to_owned()]);
        let mut seen = std::collections::BTreeSet::new();
        while let Some(cur) = todo.pop() {
            // A parent cycle is walked once, as `ancestors` walks it.
            if !seen.insert(cur.clone()) { continue; }
            for r in &every {
                if let Some(id) = str_field(r, "id").filter(|_| str_field(r, "parent") == Some(cur.as_str())) { todo.push(id.to_owned()); }
            }
            out.push(cur);
        }
        out
    }

    pub fn append_row(&self, path: &std::path::Path, row: &Map<String, Value>) -> Result<(), String> {
        self.encode_and_append(path, row, "row")
    }

    pub fn log(&self, tid: &str, kind: &str, data: &Map<String, Value>) -> Result<(), String> {
        let path = self.log_path(tid)?;
        self.append(&path, kind, data)
    }

    fn encode_and_append(&self, path: &Path, row: &Map<String, Value>, label: &str) -> Result<(), String> {
        let mut line = json::encode(&Value::Object(row.clone())).map_err(|e| format!("{label} did not encode ({e})"))?;
        line.push(b'\n');
        self.sealed_append(path, &line)
    }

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

pub(crate) fn write_private_json(path: &Path, rec: &Map<String, Value>, encode_label: &str) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&Value::Object(rec.clone())).map_err(|e| format!("{encode_label} did not encode ({e})"))?;
    let mut bytes = one_space_indent(&text).into_bytes();
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{} did not write ({e})", path.display()))
}

fn one_space_indent(pretty: &str) -> String {
    pretty.lines().map(|line| {
        let depth = line.len() - line.trim_start_matches(' ').len();
        &line[depth - depth / 2..]
    }).collect::<Vec<_>>().join("\n")
}

pub(crate) fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if dir.is_dir() { Ok(()) } else { std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) }
}
