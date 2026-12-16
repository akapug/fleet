//! The learned hub-cost book (`gen3 fleetd/hooks/hubcost.py`, `rust/crates/fleetd-hooks/src/hubcost.rs`,
//! hotfixes `0729de1bf45f` and `43c1fa846d3f`).
//!
//! Loads the v2 snapshot (`<root>/.state/hub-cost.book.json`), tails both the legacy ledger
//! (`hub-cost.jsonl`) and the native ledger (`hub-cost-native.jsonl`), credits cells with gen3's
//! exact fade/blame-sparing/running-rate math, compacts past `hub_cost.ledger_max_bytes` into the
//! v2 snapshot in short lock holds of at most [`PUBLISH_BATCH`] (50) shapes (`0729de1bf45f`,
//! `43c1fa846d3f`), and publishes the v1 snapshot (`{"v":1,"published_at","ttl_s","rows","programs"}`)
//! by swapping dirty sets and unioning the roll outside the book lock before reading/formatting at
//! most [`PUBLISH_BATCH`] shapes per hold.
//!
//! Lock order (strict, never reversed): `publish_state` or `ledger_lock` BEFORE `book`.
//! Zero fsyncs: snapshots and published books write via `fleetd_infra::fs::replace_unsynced`, and
//! native ledger rows append without sync.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use fleetd_infra::fs::{open_no_follow, read_regular, ReplaceOptions, StagedReplace};
use fleetd_infra::heap::HeapSize;
use fleetd_infra::pyjson::float_repr;
use serde::ser::{SerializeMap, SerializeSeq, Serializer as _};
use serde::Serialize;
use serde_json::{json, Map, Number, Value};

/// Separator between member shapes of a pipeline's composite key.
pub const PIPE: &str = " | ";
/// Legacy Python-owned ledger (`hubcost.LEDGER`), native Rust ledger, and v2 book snapshot.
pub const LEDGER: &str = "hub-cost.jsonl";
pub const NATIVE_LEDGER: &str = "hub-cost-native.jsonl";
pub const SNAPSHOT: &str = "hub-cost.book.json";
/// The snapshot's key for per-family cells, which no shape text can be (`hubcost.PROGRAMS`).
pub const PROGRAMS: &str = "\0programs";
/// The prefix of a shape's node cells (`hubcost.NODE`).
pub const NODE: &str = "n:";

/// A cell's twelve numbers (`hubcost.N_H ... E_R`).
pub const N_H: usize = 0;
pub const H: usize = 1;
pub const N_L: usize = 2;
pub const L: usize = 3;
pub const T_H: usize = 4;
pub const T_L: usize = 5;
pub const V_H: usize = 6;
pub const V_L: usize = 7;
pub const E_H: usize = 8;
pub const SEEN: usize = 9;
pub const E_W: usize = 10;
pub const E_R: usize = 11;
pub const WIDTH: usize = 12;
pub type Cell = [f64; WIDTH];

/// Shapes copied, trimmed or formatted per hold of the book lock (`gen3 0729de1bf45f`: 50, not 200).
pub const PUBLISH_BATCH: usize = 50;

/// Compute a shape's family, matching `fleetd/hooks/hubcost.py::family`.
pub fn family(shape: &str) -> String {
    if shape.contains(PIPE) {
        return shape.to_string();
    }
    if shape.starts_with("python -m ") {
        return shape.splitn(4, ' ').take(3).collect::<Vec<_>>().join(" ");
    }
    if shape.starts_with("ls @directory")
        || shape.starts_with("ls @recursive")
        || shape.starts_with("ls @unknown")
    {
        return shape.splitn(3, ' ').take(2).collect::<Vec<_>>().join(" ");
    }
    shape.split(' ').next().unwrap_or("").to_string()
}

/// The fold's thresholds and compaction limits (`hubcost.Conf`).
#[derive(Clone, Debug)]
pub struct BookConf {
    pub heavy_cpu_s: f64,
    pub background_wall_s: f64,
    pub rate_cores: f64,
    pub light_runs: f64,
    pub share: f64,
    pub fade: f64,
    pub cost_fade: f64,
    pub ledger_max_bytes: u64,
    pub book_max_shapes: usize,
}

impl Default for BookConf {
    fn default() -> Self {
        Self::from_settings(&BTreeMap::new())
    }
}

impl BookConf {
    /// Read fold thresholds and compaction limits from effective settings + shipped catalog defaults.
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        let num = |key: &str, fallback: f64| {
            crate::hubcost::setting(settings, key)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .unwrap_or(fallback)
        };
        let int = |key: &str, fallback: i64| {
            crate::hubcost::setting(settings, key)
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)))
                .unwrap_or(fallback)
        };
        let runs = |key: &str, fallback: i64| 1.0 - 1.0 / int(key, fallback).max(1) as f64;
        Self {
            heavy_cpu_s: num("hub_cost.heavy_cpu_s", 60.0),
            background_wall_s: num("hub_cost.background_wall_s", 30.0),
            rate_cores: num("hub_cost.rate_cores", 1.0),
            light_runs: num("hub_cost.light_runs", 1.0),
            share: num("hub_cost.heavy_share", 0.5),
            fade: runs("hub_cost.memory_runs", 20),
            cost_fade: runs("hub_cost.cost_memory_runs", 4),
            ledger_max_bytes: int("hub_cost.ledger_max_bytes", 4 << 20).max(0) as u64,
            book_max_shapes: int("hub_cost.book_max_shapes", 50_000).max(0) as usize,
        }
    }
}

/// Whether a call's CPU measurement counts as heavy (`hubcost._cpu_heavy`).
pub fn cpu_heavy(cpu: f64, wall: Option<f64>, conf: &BookConf, rate: Option<f64>) -> bool {
    match wall {
        Some(w) if w >= conf.background_wall_s => rate.unwrap_or(cpu / w) >= conf.rate_cores,
        _ => cpu >= conf.heavy_cpu_s,
    }
}

/// Whether a cell has proven light (`hubcost._light`), sparing it from shared heavy blame.
pub fn light(cell: &Cell, n: usize, credit: usize, conf: &BookConf) -> bool {
    cell[n] >= conf.light_runs
        && cell[credit] < conf.share * cell[n]
        && (credit != H || !cpu_heavy(cell[E_H], Some(cell[E_W]), conf, Some(cell[E_R])))
}

/// Whether a cell carries heavy, long, or rate evidence worth publishing (`hubcost._cell_notable`).
pub fn cell_notable(cell: &Cell) -> bool {
    cell[H] > 0.0 || cell[L] > 0.0 || cell[E_H] >= 1.0 || cell[E_R] >= 0.01
}

/// Python's `round(x, digits)`: decimal rounding with ties to even.
pub fn py_round(x: f64, digits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.digits$}").parse().unwrap_or(x)
}

fn clean_finite(x: f64) -> f64 {
    if x.is_finite() {
        if x == 0.0 { 0.0 } else { x }
    } else {
        0.0
    }
}

fn finite_json(x: f64) -> Value {
    Number::from_f64(clean_finite(x)).map_or_else(|| json!(0.0), Value::Number)
}

fn cell_json(cell: &[f64], digits: Option<usize>) -> Value {
    Value::Array(
        cell.iter()
            .map(|&x| finite_json(digits.map_or(x, |d| py_round(x, d))))
            .collect(),
    )
}

struct CountingWriter<W> {
    inner: W,
    written: usize,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn json_io(err: serde_json::Error) -> io::Error {
    io::Error::other(err.to_string())
}

struct CellJson<'a> {
    slice: &'a [f64],
    digits: Option<usize>,
}

impl Serialize for CellJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.slice.len()))?;
        for &x in self.slice {
            let v = clean_finite(self.digits.map_or(x, |d| py_round(x, d)));
            seq.serialize_element(&v)?;
        }
        seq.end()
    }
}

struct ShapeCellsJson<'a> {
    shape: &'a Shape,
    len: usize,
    digits: Option<usize>,
}

impl Serialize for ShapeCellsJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.shape.cells.len()))?;
        for (k, c) in &self.shape.cells {
            map.serialize_entry(k, &CellJson { slice: &c[..self.len], digits: self.digits })?;
        }
        map.end()
    }
}

struct ShapeRatesJson<'a>(&'a Shape);

impl Serialize for ShapeRatesJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (k, c) in &self.0.cells {
            if c[E_W] != 0.0 || c[E_R] != 0.0 {
                map.serialize_entry(k, &CellJson { slice: &c[E_W..], digits: None })?;
            }
        }
        map.end()
    }
}

struct ProgramsCellsJson<'a>(&'a HashMap<Arc<str>, Cell>);

impl Serialize for ProgramsCellsJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (fam, cell) in self.0 {
            map.serialize_entry(&**fam, &CellJson { slice: &cell[..10], digits: Some(4) })?;
        }
        map.end()
    }
}

struct ProgramsRatesJson<'a>(&'a HashMap<Arc<str>, Cell>);

impl Serialize for ProgramsRatesJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (fam, cell) in self.0 {
            if cell[E_W] != 0.0 || cell[E_R] != 0.0 {
                map.serialize_entry(&**fam, &CellJson { slice: &cell[E_W..], digits: None })?;
            }
        }
        map.end()
    }
}

struct SnapshotRowsJson<'a> {
    programs: &'a HashMap<Arc<str>, Cell>,
    ordered: &'a [(&'a Arc<str>, &'a Shape)],
}

impl Serialize for SnapshotRowsJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1 + self.ordered.len()))?;
        map.serialize_entry(PROGRAMS, &ProgramsCellsJson(self.programs))?;
        for &(name, shape) in self.ordered {
            map.serialize_entry(&**name, &ShapeCellsJson { shape, len: 10, digits: Some(4) })?;
        }
        map.end()
    }
}

struct SnapshotRatesJson<'a> {
    programs: &'a HashMap<Arc<str>, Cell>,
    ordered: &'a [(&'a Arc<str>, &'a Shape)],
}

impl Serialize for SnapshotRatesJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1 + self.ordered.len()))?;
        map.serialize_entry(PROGRAMS, &ProgramsRatesJson(self.programs))?;
        for &(name, shape) in self.ordered {
            map.serialize_entry(&**name, &ShapeRatesJson(shape))?;
        }
        map.end()
    }
}

struct SnapshotV2Json<'a> {
    t: f64,
    cursor: &'a Value,
    seeded: bool,
    ledger_ino: Option<u64>,
    native_offset: u64,
    native_ino: Option<u64>,
    programs: &'a HashMap<Arc<str>, Cell>,
    ordered: &'a [(&'a Arc<str>, &'a Shape)],
}

impl Serialize for SnapshotV2Json<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(9))?;
        map.serialize_entry("v", &2u8)?;
        map.serialize_entry("t", &clean_finite(self.t))?;
        map.serialize_entry("cursor", self.cursor)?;
        map.serialize_entry("seeded", &self.seeded)?;
        map.serialize_entry("ledger_ino", &self.ledger_ino)?;
        map.serialize_entry("native_offset", &self.native_offset)?;
        map.serialize_entry("native_ino", &self.native_ino)?;
        map.serialize_entry("rows", &SnapshotRowsJson { programs: self.programs, ordered: self.ordered })?;
        map.serialize_entry("rates", &SnapshotRatesJson { programs: self.programs, ordered: self.ordered })?;
        map.end()
    }
}

struct PublishStreamState<F> {
    lock_holds: usize,
    max_shapes_per_hold: usize,
    rows: usize,
    programs: usize,
    hook: F,
}

struct PublishedRowsStream<'a, F> {
    book: &'a RwLock<Book>,
    keys: &'a [Arc<str>],
    state: &'a RefCell<PublishStreamState<F>>,
}

impl<F: FnMut(PublishHook)> Serialize for PublishedRowsStream<'_, F> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (batch_idx, chunk) in self.keys.chunks(PUBLISH_BATCH).enumerate() {
            let batch: Vec<(Arc<str>, Option<Shape>)> = {
                let b = self.book.read().unwrap_or_else(|e| e.into_inner());
                let mut st = self.state.borrow_mut();
                st.lock_holds += 1;
                st.max_shapes_per_hold = st.max_shapes_per_hold.max(chunk.len());
                chunk.iter().map(|t| (Arc::clone(t), b.shapes.get(t).cloned())).collect()
            };
            for (name, shape_opt) in batch {
                if let Some(shape) = shape_opt.as_ref().filter(|s| s.published()) {
                    map.serialize_entry(&*name, &ShapeCellsJson { shape, len: WIDTH, digits: Some(4) })?;
                    self.state.borrow_mut().rows += 1;
                }
            }
            (self.state.borrow_mut().hook)(PublishHook::AfterShapeBatch(batch_idx));
        }
        map.end()
    }
}

struct PublishedProgramsStream<'a, F> {
    book: &'a RwLock<Book>,
    keys: &'a [Arc<str>],
    state: &'a RefCell<PublishStreamState<F>>,
}

impl<F: FnMut(PublishHook)> Serialize for PublishedProgramsStream<'_, F> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for (batch_idx, chunk) in self.keys.chunks(PUBLISH_BATCH).enumerate() {
            let batch: Vec<(Arc<str>, Option<Cell>)> = {
                let b = self.book.read().unwrap_or_else(|e| e.into_inner());
                let mut st = self.state.borrow_mut();
                st.lock_holds += 1;
                st.max_shapes_per_hold = st.max_shapes_per_hold.max(chunk.len());
                chunk.iter().map(|f| (Arc::clone(f), b.programs.get(f).copied())).collect()
            };
            for (fam, cell_opt) in batch {
                if let Some(cell) = cell_opt.filter(cell_notable) {
                    map.serialize_entry(&*fam, &CellJson { slice: &cell, digits: Some(4) })?;
                    self.state.borrow_mut().programs += 1;
                }
            }
            (self.state.borrow_mut().hook)(PublishHook::AfterFamBatch(batch_idx));
        }
        map.end()
    }
}

/// One key of a ledger row (`hubcost._key`): shape text, bucket key (`str(b)`), optional repository.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub text: String,
    pub bucket: String,
    pub repo: Option<String>,
}

impl Key {
    /// Parse `[shape, bucket]` or `[shape, bucket, repo]`, matching gen3 `_key`.
    pub fn parse(raw: &Value) -> Option<Self> {
        let arr = raw.as_array()?;
        if arr.len() < 2 {
            return None;
        }
        let text = arr[0].as_str()?.to_string();
        let bucket = match &arr[1] {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    i.to_string()
                } else if let Some(u) = n.as_u64() {
                    u.to_string()
                } else {
                    let f = n.as_f64()?;
                    if !f.is_finite() {
                        return None;
                    }
                    float_repr(f)
                }
            }
            Value::String(s) => s.clone(),
            _ => return None,
        };
        let repo = match arr.get(2) {
            Some(Value::String(s)) if arr.len() == 3 => Some(s.clone()),
            Some(Value::Null) | None => None,
            Some(_) if arr.len() != 3 => None,
            Some(_) => return None,
        };
        Some(Self { text, bucket, repo })
    }

    fn repo(&self) -> Option<&str> {
        self.repo.as_deref().filter(|r| !r.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Id {
    Own(Arc<str>, String),
    Fam(Arc<str>),
    Temp(usize),
}

/// One shape in the book: insertion sequence (tie-breaker for trim) and bucket cells.
#[derive(Clone, Debug)]
pub struct Shape {
    pub seq: u64,
    pub cells: Vec<(String, Cell)>,
}

impl HeapSize for Shape {
    fn heap_bytes(&self) -> usize {
        self.cells.heap_bytes()
    }
}

impl Shape {
    /// Most recent `SEEN` timestamp across cells, or `0.0` if none.
    pub fn seen(&self) -> f64 {
        if self.cells.is_empty() {
            return 0.0;
        }
        self.cells.iter().map(|(_, c)| c[SEEN]).fold(f64::NEG_INFINITY, f64::max)
    }

    /// Whether the shape is published: has any node cell or notable cell.
    pub fn published(&self) -> bool {
        self.cells.iter().any(|(k, c)| k.starts_with(NODE) || cell_notable(c))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Tail {
    ino: Option<u64>,
    offset: u64,
}

fn read_from(path: &Path, offset: u64) -> io::Result<(u64, Vec<u8>)> {
    let mut f = open_no_follow(path, OpenOptions::new().read(true), true)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let ino = meta.ino();
    f.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    f.read_to_end(&mut data)?;
    Ok((ino, data))
}

fn whole_lines(data: &[u8]) -> (impl Iterator<Item = &[u8]>, u64) {
    let end = data.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    (data[..end].split(|&b| b == b'\n').filter(|l| !l.is_empty()), end as u64)
}

use fleetd_infra::json::truthy;

fn number(v: Option<&Value>) -> Result<Option<f64>, ()> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).map(Some).ok_or(()),
        Some(_) => Err(()),
    }
}

/// Whether `<root>/.state` holds a book snapshot or either cost ledger.
pub fn has_backing_files(root: &Path) -> bool {
    let dir = root.join(".state");
    dir.join(SNAPSHOT).is_file() || dir.join(LEDGER).is_file() || dir.join(NATIVE_LEDGER).is_file()
}

/// Build the published JSON object for one shape (`{ bucket: [12 rounded floats] }`), or `None` if quiet.
pub fn publish_entry_json(shape: &Shape) -> Option<Value> {
    if !shape.published() {
        return None;
    }
    let mut map = Map::with_capacity(shape.cells.len());
    for (k, c) in &shape.cells {
        map.insert(k.clone(), cell_json(c, Some(4)));
    }
    Some(Value::Object(map))
}

type KeySet = HashSet<Arc<str>>;

/// In-memory learned hub-cost book (`gen3 Book`).
pub struct Book {
    root: PathBuf,
    pub shapes: HashMap<Arc<str>, Shape>,
    pub programs: HashMap<Arc<str>, Cell>,
    next_seq: u64,
    cursor: Value,
    seeded: bool,
    ledger: Tail,
    native: Tail,
    pending: u64,
    pub changed: bool,
    pub notable: bool,
    dirty_shapes: KeySet,
    dirty_fams: KeySet,
    folding: Option<(KeySet, KeySet)>,
    has_data: bool,
}

impl HeapSize for Book {
    fn heap_bytes(&self) -> usize {
        self.root
            .heap_bytes()
            .saturating_add(self.shapes.heap_bytes())
            .saturating_add(self.programs.heap_bytes())
            .saturating_add(self.cursor.heap_bytes())
            .saturating_add(self.dirty_shapes.heap_bytes())
            .saturating_add(self.dirty_fams.heap_bytes())
            .saturating_add(self.folding.heap_bytes())
    }
}

impl Book {
    /// Create an empty book rooted at `root`.
    pub fn empty(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            shapes: HashMap::new(),
            programs: HashMap::new(),
            next_seq: 0,
            cursor: Value::Null,
            seeded: false,
            ledger: Tail::default(),
            native: Tail::default(),
            pending: 0,
            changed: true,
            notable: false,
            dirty_shapes: HashSet::new(),
            dirty_fams: HashSet::new(),
            folding: None,
            has_data: false,
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join(".state")
    }

    pub fn shape_count(&self) -> usize {
        self.shapes.len()
    }

    pub fn program_count(&self) -> usize {
        self.programs.len()
    }

    pub fn has_backing_data(&self) -> bool {
        self.has_data || self.shape_count() > 0 || self.program_count() > 0 || has_backing_files(&self.root)
    }

    /// O(|shapes| + |families|) lookup of published v1 entries directly from the live book
    /// (`py_round(x, 4)` cells, `shape.published()`, `cell_notable(cell)`).
    pub(crate) fn read_published_entries(
        &self,
        shapes: &[&str],
        families: &[&str],
    ) -> (Map<String, Value>, Map<String, Value>) {
        let mut rows = Map::new();
        for &name in shapes {
            if rows.contains_key(name) {
                continue;
            }
            if let Some(entry) = self.shapes.get(name).and_then(publish_entry_json) {
                rows.insert(name.to_owned(), entry);
            }
        }
        let mut programs = Map::new();
        for &fam in families {
            if programs.contains_key(fam) {
                continue;
            }
            if let Some(cell) = self.programs.get(fam).copied().filter(cell_notable) {
                programs.insert(fam.to_owned(), cell_json(&cell, Some(4)));
            }
        }
        (rows, programs)
    }

    /// Load snapshot (`hub-cost.book.json`), legacy ledger (`hub-cost.jsonl`), and native ledger
    /// (`hub-cost-native.jsonl`) past its snapshot offset.
    pub fn load(root: &Path, conf: &BookConf) -> Self {
        let mut book = Self::empty(root);
        let dir = book.state_dir();
        let snap = book.load_snapshot(&dir.join(SNAPSHOT));
        let covered_ino = snap
            .as_ref()
            .and_then(|s| s.get("ledger_ino"))
            .and_then(Value::as_u64);
        if let Some(doc) = &snap {
            book.has_data = true;
            book.cursor = doc.get("cursor").cloned().unwrap_or(Value::Null);
            book.seeded = doc.get("seeded").is_some_and(truthy);
            book.native = Tail {
                ino: doc.get("native_ino").and_then(Value::as_u64),
                offset: doc.get("native_offset").and_then(Value::as_u64).unwrap_or(0),
            };
        }
        let native_base = book.native.offset;
        if let Ok((ino, data)) = read_from(&dir.join(LEDGER), 0) {
            book.has_data = true;
            let (lines, end) = whole_lines(&data);
            if covered_ino != Some(ino) {
                let lines: Vec<&[u8]> = lines.collect();
                for line in lines {
                    book.fold_line(line, true, conf);
                }
            }
            book.ledger = Tail { ino: Some(ino), offset: end };
            book.pending = data.len() as u64;
        }
        book.tail_native(conf);
        book.pending = book.pending.saturating_add(book.native.offset.saturating_sub(native_base));
        book.changed = true;
        book.notable = false;
        book
    }

    fn load_snapshot(&mut self, path: &Path) -> Option<Value> {
        let bytes = read_regular(path).ok()?;
        let doc: Value = serde_json::from_slice(&bytes).ok()?;
        let obj = doc.as_object()?;
        let rows = obj.get("rows").and_then(Value::as_object);
        let rates = obj.get("rates").and_then(Value::as_object);
        if let Some(rows) = rows {
            for (shape_text, cells_val) in rows {
                let Some(cells) = cells_val.as_object() else { continue };
                let witnesses = rates.and_then(|r| r.get(shape_text)).and_then(Value::as_object);
                let is_programs = shape_text == PROGRAMS;
                if !is_programs {
                    let shape_k = self.shape_key(shape_text);
                    self.dirty_shapes.insert(shape_k);
                }
                for (k, cell_val) in cells {
                    let Some(values) = cell_val.as_array().filter(|a| a.len() == 10) else { continue };
                    let Some(mut out) = values.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>() else { continue };
                    if out.iter().any(|x| !x.is_finite()) {
                        continue;
                    }
                    let extra = witnesses
                        .and_then(|w| w.get(k))
                        .and_then(Value::as_array)
                        .filter(|a| a.len() == 2)
                        .and_then(|a| a.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>())
                        .filter(|a| a.iter().all(|x| x.is_finite() && *x >= 0.0))
                        .unwrap_or_else(|| vec![0.0, 0.0]);
                    out.extend(extra);
                    let cell: Cell = out.try_into().unwrap_or([0.0; WIDTH]);
                    if is_programs {
                        let fam_k: Arc<str> = Arc::from(k.as_str());
                        self.programs.insert(Arc::clone(&fam_k), cell);
                        self.dirty_fams.insert(fam_k);
                    } else {
                        let digits = k.trim_start_matches('-');
                        let key = if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                            k.parse::<i64>().map(|n| n.to_string()).unwrap_or_else(|_| k.clone())
                        } else {
                            k.clone()
                        };
                        let shape = self.shape_mut(shape_text);
                        match shape.cells.iter_mut().find(|(have, _)| *have == key) {
                            Some((_, have)) => *have = cell,
                            None => shape.cells.push((key, cell)),
                        }
                    }
                }
            }
        }
        Some(doc)
    }

    fn shape_key(&mut self, text: &str) -> Arc<str> {
        if let Some((k, _)) = self.shapes.get_key_value(text) {
            return Arc::clone(k);
        }
        self.next_seq += 1;
        let k: Arc<str> = Arc::from(text);
        self.shapes.insert(Arc::clone(&k), Shape { seq: self.next_seq, cells: Vec::new() });
        k
    }

    fn fam_key(&mut self, fam: &str) -> Arc<str> {
        if let Some((k, _)) = self.programs.get_key_value(fam) {
            return Arc::clone(k);
        }
        let k: Arc<str> = Arc::from(fam);
        self.programs.insert(Arc::clone(&k), [0.0; WIDTH]);
        k
    }

    fn shape_mut(&mut self, text: &str) -> &mut Shape {
        if !self.shapes.contains_key(text) {
            self.next_seq += 1;
            self.shapes.insert(Arc::from(text), Shape { seq: self.next_seq, cells: Vec::new() });
        }
        self.shapes.get_mut(text).expect("just inserted")
    }

    fn own(&mut self, text: &Arc<str>, key: String) -> Id {
        let shape = self.shapes.get_mut(text).expect("made by shape_key");
        if !shape.cells.iter().any(|(k, _)| *k == key) {
            shape.cells.push((key.clone(), [0.0; WIDTH]));
        }
        Id::Own(Arc::clone(text), key)
    }

    fn cell<'a>(&'a self, id: &Id, temps: &'a [Cell]) -> &'a Cell {
        match id {
            Id::Own(text, key) => {
                &self.shapes.get(text).expect("made by own").cells.iter().find(|(k, _)| k == key).expect("made by own").1
            }
            Id::Fam(fam) => self.programs.get(fam).expect("made by credit"),
            Id::Temp(i) => &temps[*i],
        }
    }

    fn cell_mut<'a>(&'a mut self, id: &Id, temps: &'a mut [Cell]) -> &'a mut Cell {
        match id {
            Id::Own(text, key) => {
                &mut self.shapes.get_mut(text).expect("made by own").cells.iter_mut().find(|(k, _)| k == key).expect("made by own").1
            }
            Id::Fam(fam) => self.programs.get_mut(fam).expect("made by credit"),
            Id::Temp(i) => &mut temps[*i],
        }
    }

    /// Credit one class (CPU or wall) across `keys`, matching gen3 `hubcost._credit`.
    #[allow(clippy::too_many_arguments)]
    pub fn credit(
        &mut self,
        keys: &[Key],
        value: f64,
        hit: bool,
        (n, credit, stamp, last): (usize, usize, usize, usize),
        now: f64,
        conf: &BookConf,
        node: bool,
        wall: Option<f64>,
        rate: Option<f64>,
    ) {
        let mut temps: Vec<Cell> = Vec::new();
        let mut units: Vec<(Vec<Id>, Id)> = Vec::with_capacity(keys.len());
        for key in keys {
            let shape_k = self.shape_key(&key.text);
            self.dirty_shapes.insert(Arc::clone(&shape_k));
            if let Some((ref mut f_shapes, _)) = self.folding {
                f_shapes.insert(Arc::clone(&shape_k));
            }
            if node {
                let mut own = vec![self.own(&shape_k, format!("{NODE}{}", key.bucket))];
                if let Some(repo) = key.repo() {
                    own.push(self.own(&shape_k, format!("{NODE}r:{repo}")));
                }
                temps.push([0.0; WIDTH]);
                units.push((own, Id::Temp(temps.len() - 1)));
                continue;
            }
            let mut own = vec![self.own(&shape_k, key.bucket.clone())];
            if let Some(repo) = key.repo() {
                own.push(self.own(&shape_k, format!("r:{repo}")));
            }
            let fam = family(&key.text);
            let fam_k = self.fam_key(&fam);
            self.dirty_fams.insert(Arc::clone(&fam_k));
            if let Some((_, ref mut f_fams)) = self.folding {
                f_fams.insert(Arc::clone(&fam_k));
            }
            units.push((own, Id::Fam(fam_k)));
        }
        let mut blamed: Vec<usize> = Vec::new();
        let mut share = 0.0;
        if hit {
            let unproven: Vec<usize> = (0..units.len())
                .filter(|&i| {
                    let (own, parent) = &units[i];
                    !own.iter().any(|c| light(self.cell(c, &temps), n, credit, conf))
                        && !light(self.cell(parent, &temps), n, credit, conf)
                })
                .collect();
            share = if unproven.is_empty() { 1.0 / units.len() as f64 } else { 1.0 };
            blamed = if unproven.is_empty() { (0..units.len()).collect() } else { unproven };
        }
        let mut spent: HashMap<Id, f64> = HashMap::new();
        for (i, (own, parent)) in units.iter().enumerate() {
            let part = if !hit || (blamed.len() == 1 && blamed[0] == i) { value } else { continue };
            for x in own.iter().chain(std::iter::once(parent)) {
                let have = spent.get(x).copied().unwrap_or(0.0);
                spent.insert(x.clone(), if have >= part { have } else { part });
            }
        }
        let mut seen: HashSet<Id> = HashSet::new();
        for (own, parent) in &units {
            for x in own.iter().chain(std::iter::once(parent)) {
                if !seen.insert(x.clone()) {
                    continue;
                }
                let part = spent.get(x).copied();
                let c = self.cell_mut(x, &mut temps);
                let first = c[n] <= 0.0;
                c[n] = c[n] * conf.fade + 1.0;
                c[credit] *= conf.fade;
                if now > c[SEEN] {
                    c[SEEN] = now;
                }
                if credit == H {
                    if let Some(part) = part {
                        let previous_rate_cost = c[E_R] * c[E_W];
                        c[E_H] = if first {
                            part
                        } else {
                            c[E_H] * conf.cost_fade + part * (1.0 - conf.cost_fade)
                        };
                        c[E_W] = match wall {
                            None => 0.0,
                            Some(w) if first => w,
                            Some(w) => c[E_W] * conf.cost_fade + w * (1.0 - conf.cost_fade),
                        };
                        let measured_rate = match (rate, wall) {
                            (Some(r), _) => r,
                            (None, Some(w)) if w != 0.0 => value / w,
                            _ => 0.0,
                        };
                        let rate_cost = measured_rate * wall.unwrap_or(0.0);
                        c[E_R] = if c[E_W] != 0.0 {
                            (if first {
                                rate_cost
                            } else {
                                previous_rate_cost * conf.cost_fade + rate_cost * (1.0 - conf.cost_fade)
                            }) / c[E_W]
                        } else {
                            0.0
                        };
                    }
                }
            }
        }
        if !hit {
            return;
        }
        for i in blamed {
            let (own, parent) = units[i].clone();
            for x in own.iter().chain(std::iter::once(&parent)) {
                let c = self.cell_mut(x, &mut temps);
                c[credit] += share;
                c[stamp] = now;
                c[last] = value;
            }
        }
    }

    /// Fold one call's CPU and wall measurements (`hubcost._fold`).
    #[allow(clippy::too_many_arguments)]
    pub fn fold(
        &mut self,
        keys: Vec<Key>,
        cpu: Option<f64>,
        wall: Option<f64>,
        now: f64,
        conf: &BookConf,
        node: bool,
        rate: Option<f64>,
    ) {
        let mut seen = HashSet::new();
        let keys: Vec<Key> = keys.into_iter().filter(|k| seen.insert(k.clone())).collect();
        if keys.is_empty() {
            return;
        }
        self.has_data = true;
        if let Some(cpu) = cpu {
            let rate = rate.filter(|r| r.is_finite() && *r >= 0.0);
            self.credit(&keys, cpu, cpu_heavy(cpu, wall, conf, rate), (N_H, H, T_H, V_H), now, conf, node, wall, rate);
        }
        if let Some(wall) = wall {
            self.credit(&keys, wall, wall >= conf.background_wall_s, (N_L, L, T_L, V_L), now, conf, node, None, None);
        }
        self.changed = true;
        if cpu.is_some_and(|c| cpu_heavy(c, wall, conf, rate))
            || wall.is_some_and(|w| w >= conf.background_wall_s)
            || node
        {
            self.notable = true;
        }
    }

    /// Fold one JSONL ledger line (`control`: true for `hub-cost.jsonl`, false for `hub-cost-native.jsonl`).
    pub fn fold_line(&mut self, line: &[u8], control: bool, conf: &BookConf) {
        let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(line) else { return };
        if control {
            if let Some(cursor) = row.get("o") {
                self.cursor = cursor.clone();
                return;
            }
            if row.contains_key("seeded") {
                self.seeded = true;
                return;
            }
        }
        let Some(raw) = row.get("k").and_then(Value::as_array) else { return };
        let Some(keys) = raw.iter().map(Key::parse).collect::<Option<Vec<Key>>>() else { return };
        let (Ok(cpu), Ok(wall)) = (number(row.get("c")), number(row.get("w"))) else { return };
        let Ok(t) = number(row.get("t")) else { return };
        let rate = number(row.get("r")).ok().flatten();
        let node = row.get("n").is_some_and(truthy);
        self.fold(keys, cpu, wall, t.unwrap_or(0.0), conf, node, rate);
    }

    /// Tail `hub-cost-native.jsonl` past its last read offset.
    pub fn tail_native(&mut self, conf: &BookConf) {
        let path = self.state_dir().join(NATIVE_LEDGER);
        let Ok(meta) = fs::symlink_metadata(&path) else { return };
        if !meta.file_type().is_file() {
            return;
        }
        self.has_data = true;
        let mut offset = self.native.offset;
        if self.native.ino != Some(meta.ino()) || meta.len() < offset {
            offset = 0;
        }
        if meta.len() == offset {
            self.native = Tail { ino: Some(meta.ino()), offset };
            return;
        }
        let Ok((ino, data)) = read_from(&path, offset) else { return };
        let (lines, end) = whole_lines(&data);
        let lines: Vec<&[u8]> = lines.collect();
        for line in lines {
            self.fold_line(line, false, conf);
        }
        self.native = Tail { ino: Some(ino), offset: offset + end };
    }

    /// Tail `hub-cost.jsonl` (and `.1` across rotation) past its last read offset.
    pub fn tail_ledger(&mut self, conf: &BookConf) {
        let path = self.state_dir().join(LEDGER);
        let Ok(meta) = fs::symlink_metadata(&path) else { return };
        if !meta.file_type().is_file() {
            return;
        }
        self.has_data = true;
        let mut tail = self.ledger;
        if tail.ino.is_some() && tail.ino != Some(meta.ino()) {
            let old = self.state_dir().join(format!("{LEDGER}.1"));
            if fs::symlink_metadata(&old).is_ok_and(|m| m.file_type().is_file() && Some(m.ino()) == tail.ino) {
                if let Ok((_, data)) = read_from(&old, tail.offset) {
                    let (lines, end) = whole_lines(&data);
                    let lines: Vec<&[u8]> = lines.collect();
                    for line in lines {
                        self.fold_line(line, true, conf);
                    }
                    self.pending = self.pending.saturating_add(end);
                }
            }
            tail = Tail { ino: Some(meta.ino()), offset: 0 };
        }
        if meta.len() < tail.offset {
            tail.offset = 0;
        }
        if meta.len() == tail.offset {
            self.ledger = Tail { ino: Some(meta.ino()), offset: tail.offset };
            return;
        }
        let Ok((ino, data)) = read_from(&path, tail.offset) else { return };
        let (lines, end) = whole_lines(&data);
        let lines: Vec<&[u8]> = lines.collect();
        for line in lines {
            self.fold_line(line, true, conf);
        }
        self.pending = self.pending.saturating_add(end);
        self.ledger = Tail { ino: Some(ino), offset: tail.offset + end };
    }

    /// Tail both ledgers past their last read offsets.
    pub fn tail(&mut self, conf: &BookConf) {
        let before = self.native.offset;
        let native_ino = self.native.ino;
        self.tail_ledger(conf);
        self.tail_native(conf);
        if self.native.ino == native_ino {
            self.pending = self.pending.saturating_add(self.native.offset.saturating_sub(before));
        } else {
            self.pending = self.pending.saturating_add(self.native.offset);
        }
    }

    /// Whether compaction into `hub-cost.book.json` is due (`pending > ledger_max_bytes`).
    pub fn fold_due(&self, conf: &BookConf) -> bool {
        conf.ledger_max_bytes > 0 && self.pending > conf.ledger_max_bytes
    }
}

#[allow(clippy::too_many_arguments)]
fn write_snapshot_v2(
    path: &Path,
    now: f64,
    ledger_ino: Option<u64>,
    cursor: &Value,
    seeded: bool,
    native: Tail,
    shapes: &HashMap<Arc<str>, Shape>,
    programs: &HashMap<Arc<str>, Cell>,
) -> io::Result<()> {
    let mut staged = StagedReplace::create(path, ReplaceOptions { mode: 0o644 })?;
    let mut ordered: Vec<(&Arc<str>, &Shape)> = shapes.iter().collect();
    ordered.sort_by_key(|(_, s)| s.seq);

    {
        let mut w = BufWriter::with_capacity(64 * 1024, staged.file_mut());
        let snap = SnapshotV2Json {
            t: py_round(now, 1),
            cursor,
            seeded,
            ledger_ino,
            native_offset: native.offset,
            native_ino: native.ino,
            programs,
            ordered: &ordered,
        };
        serde_json::to_writer(&mut w, &snap).map_err(json_io)?;
        w.flush()?;
    }
    staged.commit_unsynced()
}

/// Metrics returned by [`SharedBook::compact_batched`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FoldStats {
    pub copied_shapes: usize,
    pub dropped_shapes: usize,
    pub dropped_fams: usize,
    pub lock_holds: usize,
    pub max_shapes_per_hold: usize,
}

/// Metrics returned by [`SharedBook::publish_batched`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublishStats {
    pub rows: usize,
    pub programs: usize,
    pub lock_holds: usize,
    pub max_shapes_per_hold: usize,
    pub bytes: usize,
}

/// Deterministic test hook points during [`SharedBook::compact_batched_with_hook`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactHook {
    AfterCopyBatch(usize),
    BeforeSort,
    AfterTrimBatch(usize),
    BeforeFinalHold,
}

/// Deterministic test hook points during [`SharedBook::publish_batched_with_hook`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishHook {
    AfterSwap,
    AfterShapeBatch(usize),
    AfterFamBatch(usize),
}

#[derive(Default)]
struct PublishState {
    initialized: bool,
    last_disk_path: Option<PathBuf>,
    last_disk_at: Option<f64>,
    last_disk_sig: Option<fleetd_infra::tail::StatKey>,
    last_rows: usize,
    last_programs: usize,
}

struct FoldingGuard<'a> {
    book: &'a RwLock<Book>,
    armed: bool,
}

impl Drop for FoldingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            b.folding = None;
        }
    }
}

/// Concurrent learned hub-cost book enforcing `43c1fa846d3f` + `0729de1bf45f` short lock holds.
///
/// Strict lock order: `publish_state` or `ledger_lock` BEFORE `book`, never reversed; `book` is
/// never held while acquiring `crate::published::write_guard()`.
pub struct SharedBook {
    book: Arc<RwLock<Book>>,
    publish_state: Mutex<PublishState>,
    ledger_lock: Mutex<()>,
}

impl SharedBook {
    pub fn new(book: Book) -> Self {
        Self {
            book: Arc::new(RwLock::new(book)),
            publish_state: Mutex::new(PublishState::default()),
            ledger_lock: Mutex::new(()),
        }
    }

    pub fn load(root: &Path, conf: &BookConf) -> Self {
        Self::new(Book::load(root, conf))
    }

    pub(crate) fn book_arc(&self) -> Arc<RwLock<Book>> {
        Arc::clone(&self.book)
    }

    pub fn has_backing_data(&self) -> bool {
        self.book.read().unwrap_or_else(|e| e.into_inner()).has_backing_data()
    }

    pub fn fold_due(&self, conf: &BookConf) -> bool {
        self.book.read().unwrap_or_else(|e| e.into_inner()).fold_due(conf)
    }

    pub fn tail(&self, conf: &BookConf) {
        self.book.write().unwrap_or_else(|e| e.into_inner()).tail(conf);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fold(
        &self,
        keys: Vec<Key>,
        cpu: Option<f64>,
        wall: Option<f64>,
        now: f64,
        conf: &BookConf,
        node: bool,
        rate: Option<f64>,
    ) {
        self.book
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .fold(keys, cpu, wall, now, conf, node, rate);
    }

    /// Compact the book into `hub-cost.book.json` in short lock holds of at most [`PUBLISH_BATCH`]
    /// shapes (`gen3 43c1fa846d3f` + `0729de1bf45f`).
    pub fn compact_batched(&self, conf: &BookConf, now: f64) -> io::Result<FoldStats> {
        self.compact_batched_with_hook(conf, now, |_| {})
    }

    /// [`Self::compact_batched`] with deterministic out-of-lock hook points for concurrency tests.
    pub fn compact_batched_with_hook<F>(&self, conf: &BookConf, now: f64, mut hook: F) -> io::Result<FoldStats>
    where
        F: FnMut(CompactHook),
    {
        let _ledger_guard = self.ledger_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut lock_holds = 0usize;
        let mut max_shapes_per_hold = 0usize;

        // Hold 1: copy key lists and arm mid-fold credit tracking.
        let (names, fams) = {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            let names: Vec<Arc<str>> = b.shapes.keys().cloned().collect();
            let fams: Vec<Arc<str>> = b.programs.keys().cloned().collect();
            b.folding = Some((HashSet::new(), HashSet::new()));
            lock_holds += 1;
            (names, fams)
        };
        let mut guard = FoldingGuard { book: &self.book, armed: true };

        // Copy loop in chunks of PUBLISH_BATCH (50).
        let mut cells: HashMap<Arc<str>, Shape> = HashMap::with_capacity(names.len());
        for (batch_idx, chunk) in names.chunks(PUBLISH_BATCH).enumerate() {
            {
                let b = self.book.read().unwrap_or_else(|e| e.into_inner());
                for text in chunk {
                    if let Some(shape) = b.shapes.get(text) {
                        cells.insert(Arc::clone(text), shape.clone());
                    }
                }
                lock_holds += 1;
                max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
            }
            hook(CompactHook::AfterCopyBatch(batch_idx));
        }
        let mut fcells: HashMap<Arc<str>, Cell> = HashMap::with_capacity(fams.len());
        for chunk in fams.chunks(PUBLISH_BATCH) {
            let b = self.book.read().unwrap_or_else(|e| e.into_inner());
            for fam in chunk {
                if let Some(cell) = b.programs.get(fam) {
                    fcells.insert(Arc::clone(fam), *cell);
                }
            }
            lock_holds += 1;
            max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
        }

        // Out-of-lock: sort by (seen(), seq) and find excess shapes and unnamed families.
        hook(CompactHook::BeforeSort);
        let keep = conf.book_max_shapes;
        let drop_shapes: Vec<Arc<str>> = if keep > 0 && cells.len() > keep {
            let mut order: Vec<(f64, u64, Arc<str>)> =
                cells.iter().map(|(t, s)| (s.seen(), s.seq, Arc::clone(t))).collect();
            order.sort_by(|a, b| {
                a.0.partial_cmp(&b.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.1.cmp(&b.1))
            });
            order.into_iter().take(cells.len() - keep).map(|(_, _, t)| t).collect()
        } else {
            Vec::new()
        };
        let gone: HashSet<&str> = drop_shapes.iter().map(AsRef::<str>::as_ref).collect();
        let named: HashSet<String> = cells
            .keys()
            .filter(|k| !gone.contains::<str>(*k))
            .map(|k| family(k))
            .collect();
        let unnamed: Vec<Arc<str>> = fcells
            .keys()
            .filter(|f| !named.contains::<str>(*f))
            .cloned()
            .collect();

        // Trim loop in chunks of PUBLISH_BATCH (50), preserving anything credited mid-fold.
        let mut dropped_shapes = 0usize;
        for (batch_idx, chunk) in drop_shapes.chunks(PUBLISH_BATCH).enumerate() {
            {
                let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
                for text in chunk {
                    if b.folding.as_ref().is_some_and(|(s, _)| s.contains(text)) {
                        continue;
                    }
                    if b.shapes.remove(text).is_some() {
                        dropped_shapes += 1;
                        b.changed = true;
                    }
                    cells.remove(text);
                    b.dirty_shapes.insert(Arc::clone(text));
                }
                lock_holds += 1;
                max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
            }
            hook(CompactHook::AfterTrimBatch(batch_idx));
        }
        let mut dropped_fams = 0usize;
        for chunk in unnamed.chunks(PUBLISH_BATCH) {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            let named_since: HashSet<String> = b
                .folding
                .as_ref()
                .map(|(s, _)| s.iter().map(|k| family(k)).collect())
                .unwrap_or_default();
            for fam in chunk {
                let touched = b.folding.as_ref().is_some_and(|(_, f)| f.contains(fam))
                    || named_since.contains::<str>(fam);
                if touched {
                    continue;
                }
                if b.programs.remove(fam).is_some() {
                    dropped_fams += 1;
                    b.changed = true;
                }
                fcells.remove(fam);
                b.dirty_fams.insert(Arc::clone(fam));
            }
            lock_holds += 1;
            max_shapes_per_hold = max_shapes_per_hold.max(chunk.len());
        }

        // Final hold: tail legacy ledger before rotation, disarm folding, re-copy mid-fold credits, capture meta.
        hook(CompactHook::BeforeFinalHold);
        let (root, cursor, seeded, native, taken_pending) = {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            b.tail_ledger(conf);
            let (again_shapes, again_fams) = b.folding.take().unwrap_or_default();
            guard.armed = false;
            for text in &again_shapes {
                if let Some(shape) = b.shapes.get(text) {
                    cells.insert(Arc::clone(text), shape.clone());
                }
            }
            for fam in &again_fams {
                if let Some(cell) = b.programs.get(fam) {
                    fcells.insert(Arc::clone(fam), *cell);
                }
            }
            lock_holds += 1;
            max_shapes_per_hold = max_shapes_per_hold
                .max(again_shapes.len())
                .max(again_fams.len());
            (b.root.clone(), b.cursor.clone(), b.seeded, b.native, b.pending)
        };

        // Out-of-lock: stream v2 snapshot directly into a staged file without fsync, rotate legacy ledger to .1.
        let dir = root.join(".state");
        let ledger = dir.join(LEDGER);
        let ledger_ino = fs::symlink_metadata(&ledger)
            .ok()
            .filter(|m| m.file_type().is_file())
            .map(|m| m.ino());
        fs::create_dir_all(&dir)?;
        write_snapshot_v2(
            &dir.join(SNAPSHOT),
            now,
            ledger_ino,
            &cursor,
            seeded,
            native,
            &cells,
            &fcells,
        )?;
        if ledger_ino.is_some() {
            match fs::rename(&ledger, dir.join(format!("{LEDGER}.1"))) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            b.pending = b.pending.saturating_sub(taken_pending);
            b.has_data = true;
            lock_holds += 1;
        }
        Ok(FoldStats {
            copied_shapes: cells.len(),
            dropped_shapes,
            dropped_fams,
            lock_holds,
            max_shapes_per_hold,
        })
    }

    /// Publish the v1 book snapshot to `path` in short lock holds of at most [`PUBLISH_BATCH`]
    /// shapes (`gen3 43c1fa846d3f` + `0729de1bf45f`), streaming directly to a staged file with zero
    /// full-book `serde_json::Value` copy and zero disk write on quiet ticks within half-TTL.
    pub fn publish_batched(&self, path: &Path, ttl_s: f64, now: f64, full: bool) -> io::Result<PublishStats> {
        self.publish_batched_with_hook(path, ttl_s, now, full, |_| {})
    }

    /// [`Self::publish_batched`] with deterministic out-of-lock hook points for concurrency tests.
    pub fn publish_batched_with_hook<F>(
        &self,
        path: &Path,
        ttl_s: f64,
        now: f64,
        full: bool,
        mut hook: F,
    ) -> io::Result<PublishStats>
    where
        F: FnMut(PublishHook),
    {
        let mut state = self.publish_state.lock().unwrap_or_else(|e| e.into_inner());
        let pub_at = clean_finite(py_round(now, 3));
        let on_disk_sig = if !full
            && state.initialized
            && state.last_disk_path.as_deref() == Some(path)
            && state.last_disk_at.is_some_and(|t| now >= t && now - t < (ttl_s * 0.5).max(1.0))
        {
            fleetd_infra::tail::stat_key(path)
                .ok()
                .flatten()
                .filter(|s| state.last_disk_sig == Some(*s))
        } else {
            None
        };

        let mut lock_holds = 0usize;

        // Hold 1: clear notable/changed, swap dirty sets, and capture key lists BEFORE releasing
        // Hold 1 when streaming so mid-publish credits in `AfterSwap` land in the new dirty set.
        let (disk_fresh_sig, mut shape_keys, mut fam_keys) = {
            let mut b = self.book.write().unwrap_or_else(|e| e.into_inner());
            b.notable = false;
            b.changed = false;
            let dirty_shapes = std::mem::take(&mut b.dirty_shapes);
            let dirty_fams = std::mem::take(&mut b.dirty_fams);
            lock_holds += 1;
            let fresh_sig = on_disk_sig.filter(|_| dirty_shapes.is_empty() && dirty_fams.is_empty());
            if fresh_sig.is_some() {
                (fresh_sig, Vec::new(), Vec::new())
            } else {
                let s: Vec<Arc<str>> = b.shapes.keys().cloned().collect();
                let f: Vec<Arc<str>> = b.programs.keys().cloned().collect();
                (None, s, f)
            }
        };
        hook(PublishHook::AfterSwap);

        // Quiet tick fast path: book has no dirty entries and the file on disk still matches our
        // fresh write within half-TTL — refresh in-process `published_at` without rewriting disk.
        if let Some(sig) = disk_fresh_sig {
            {
                let _write = crate::published::write_guard();
                if fleetd_infra::tail::stat_key(path).ok().flatten() == Some(sig) {
                    crate::published::refresh_book_at(path, sig, pub_at, Arc::clone(&self.book));
                    return Ok(PublishStats {
                        rows: state.last_rows,
                        programs: state.last_programs,
                        lock_holds,
                        max_shapes_per_hold: 0,
                        bytes: 0,
                    });
                }
            }
            let b = self.book.read().unwrap_or_else(|e| e.into_inner());
            shape_keys = b.shapes.keys().cloned().collect();
            fam_keys = b.programs.keys().cloned().collect();
            lock_holds += 1;
        }

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let mut staged = StagedReplace::create(path, ReplaceOptions { mode: 0o644 })?;
        let stream_state = RefCell::new(PublishStreamState {
            lock_holds,
            max_shapes_per_hold: 0,
            rows: 0,
            programs: 0,
            hook,
        });
        let bytes = {
            let mut writer = BufWriter::with_capacity(
                64 * 1024,
                CountingWriter { inner: staged.file_mut(), written: 0 },
            );
            let mut ser = serde_json::Serializer::new(&mut writer);
            let mut doc = ser.serialize_map(Some(5)).map_err(json_io)?;
            doc.serialize_entry("v", &crate::hubcost::BOOK_VERSION).map_err(json_io)?;
            doc.serialize_entry("published_at", &pub_at).map_err(json_io)?;
            doc.serialize_entry("ttl_s", &clean_finite(ttl_s)).map_err(json_io)?;
            doc.serialize_entry(
                "rows",
                &PublishedRowsStream { book: &self.book, keys: &shape_keys, state: &stream_state },
            )
            .map_err(json_io)?;
            doc.serialize_entry(
                "programs",
                &PublishedProgramsStream { book: &self.book, keys: &fam_keys, state: &stream_state },
            )
            .map_err(json_io)?;
            SerializeMap::end(doc).map_err(json_io)?;
            writer.flush()?;
            writer.into_inner().map_err(io::IntoInnerError::into_error)?.written
        };
        let PublishStreamState {
            lock_holds,
            max_shapes_per_hold,
            rows: row_count,
            programs: prog_count,
            ..
        } = stream_state.into_inner();

        // Commit and stamp under the one publish lock (`crate::published::write_guard`): `book` is
        // not held here, keeping the strict lock order intact (row 615689b3c6f9).
        let sig = {
            let _write = crate::published::write_guard();
            staged.commit_unsynced()?;
            crate::published::note_book(path, pub_at, Arc::clone(&self.book))
        };
        state.initialized = true;
        state.last_disk_path = Some(path.to_path_buf());
        state.last_disk_at = Some(now);
        state.last_disk_sig = sig;
        state.last_rows = row_count;
        state.last_programs = prog_count;
        Ok(PublishStats {
            rows: row_count,
            programs: prog_count,
            lock_holds,
            max_shapes_per_hold,
            bytes,
        })
    }
}

/// Append one compact JSONL measurement row to `<state_root>/.state/hub-cost-native.jsonl` without fsync.
/// Returns `Ok(false)` when `keys` normalizes to empty or neither CPU nor wall is finite.
pub(crate) fn append_native_row(
    state_root: &Path,
    keys: &[Value],
    cpu: Option<f64>,
    wall: Option<f64>,
    rate: Option<f64>,
    now: f64,
) -> io::Result<bool> {
    let cpu = cpu.filter(|v| v.is_finite());
    let wall = wall.filter(|v| v.is_finite());
    if cpu.is_none() && wall.is_none() {
        return Ok(false);
    }
    let normalized: Vec<Value> = keys
        .iter()
        .filter_map(|k| {
            let arr = k.as_array()?;
            if arr.len() < 2 {
                return None;
            }
            Key::parse(k)?;
            if arr.len() >= 3 && !arr[2].is_null() {
                Some(Value::Array(vec![arr[0].clone(), arr[1].clone(), arr[2].clone()]))
            } else {
                Some(Value::Array(vec![arr[0].clone(), arr[1].clone()]))
            }
        })
        .collect();
    if normalized.is_empty() {
        return Ok(false);
    }
    let mut row = Map::new();
    row.insert("k".into(), Value::Array(normalized));
    row.insert("c".into(), cpu.map_or(Value::Null, |v| finite_json(py_round(v, 3))));
    row.insert("w".into(), wall.map_or(Value::Null, |v| finite_json(py_round(v, 3))));
    row.insert("t".into(), finite_json(py_round(now, 1)));
    if let Some(r) = rate.filter(|v| v.is_finite() && *v >= 0.0) {
        row.insert("r".into(), finite_json(py_round(r, 4)));
    }
    let mut bytes = serde_json::to_vec(&Value::Object(row)).map_err(|e| io::Error::other(e.to_string()))?;
    bytes.push(b'\n');
    let dir = state_root.join(".state");
    fs::create_dir_all(&dir)?;
    let path = dir.join(NATIVE_LEDGER);
    let mut file = open_no_follow(
        &path,
        OpenOptions::new().create(true).append(true).mode(0o644),
        false,
    )?;
    file.write_all(&bytes)?;
    Ok(true)
}
