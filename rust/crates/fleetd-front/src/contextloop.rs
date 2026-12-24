//! The model is Python's, ported line for line: the streamed fold of the transcript (`_consume`, resumed from the last
//! complete line and kept per transcript, `loop.cache_max` at once), what the fold says (`series`, `floor`, `floors`,
//! `summary_size`, `window_estimate`), the replay (`knobs`, `prep`, `simulate`, `actual`, `best`) and which
//! transcript is a seat's (the chat roster's session and cwd, the config homes `seatconfig.claude_homes` names and every
//! minted seat's projects root). The JSON answer is built in Python's own key order and written by `json.dumps`'s rules
//! ([`pyjson::dumps_default`]), so the bytes are the ones the Python front prints.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::CliAnswer as Answer;
use fleetd_infra::heap::locked as relock;
use fleetd_infra::transcript;
use serde_json::Value as JsonValue;

type Defer = &'static str;

/// contextloop.py's constants.
const CHARS_PER_TOKEN: f64 = 2.7;
const FIRE_PCT: i64 = 74;
const FIRE_PCT_RANGE: (i64, i64) = (72, 76);
const PRICE_CACHE_READ: f64 = 0.1;
const PRICE_CACHE_WRITE: f64 = 1.25;
const PRICE_OUTPUT: i64 = 5;
const REGROUND_READS: i64 = 5;
const SLIP_CALLS: i64 = 50;
const SUMMARY_TOKENS: i64 = 6700;
const TEXT_KEEP: usize = 64;
const IDS_KEEP: usize = 256;
const ATTACH_LOOK: usize = 600;
const RESTORED: &[&str] = &[
    "file",
    "task_status",
    "environment",
    "model",
    "session_context",
    "date",
    "compact_file_reference",
    "remote_session_change",
];
const EXACT_KEYS: &[(&str, &str)] = &[
    ("compaction summary", "compact_summary"),
    ("deferred tool names", "deferred_tool_names"),
    ("agent listing", "agent_listing"),
    ("MCP server instructions", "mcp_instructions"),
    ("SessionStart hook text", "sessionstart_additionalContext"),
    ("skill listing", "skill_listing(if resent)"),
    ("restored files, tasks and environment", "misc_restored(file/task/env/model)"),
];
/// `KNOBS`: (name, lo, hi, step), in the order Python walks them.
const KNOBS: &[(&str, i64, i64, i64)] =
    &[("W", 120000, 1000000, 10000), ("F", 40000, 160000, 1000), ("G", 0, 60, 1), ("M", 2, 30, 1), ("D", 0, 100, 1)];
/// `DEFAULTS`, in `KNOBS` order.
const DEFAULTS: [i64; 5] = [400000, 106000, 5, 10, 24];

const USAGE: &str = "usage: fleet loop [SEAT] [--session ID] [--W N] [--F N] [--G N] [--M N] [--D N] [--json]\n\
One seat's context loop, read from its own transcript: each request's size, its compactions, what every request\n\
re-sends (the floor, MEASURED, and its parts, ESTIMATE), the injector's budgets, and a replay of the history at\n\
another window W, floor F, re-grounding G, with the best window under M compactions a day, and the same history\n\
reset by a `cv distill` pack of D% of each window's growth instead of a compaction. No SEAT lists the\n\
seats. The console's Loop page shows the same model and links each part to the door that edits it.";
const VALUED: &[&str] = &["--session", "--W", "--F", "--G", "--M", "--D"];

/// The injector's per-turn limits `budgets()` reports: (setting, default, what, unit, catalog floor, catalog ceiling).
const BUDGETS: &[(&str, i64, &str, &str, i64, i64)] = &[
    ("inject.pinned_budget", 1860, "always-on rules, per turn", "B", 0, 65536),
    ("inject.jit_budget", 3200, "entries matched to the prompt, per turn", "B", 0, 32768),
    ("inject.gate_budget", 800, "a matched rule's preconditions, per turn", "B", 0, 32768),
    ("inject.jit_cap", 8, "matched entries per turn", "entries", 1, 32),
    ("inject.turn_entry_budget", 8, "entries per turn over every firing lane", "entries", 1, 64),
];
const CAPS: &[(i64, &str)] = &[(400, "one entry's line"), (280, "one reflex steer"), (350, "the operator digest")];


/// The estate `fleet loop` reads: the fleet's `_global` dir (its settings, the seats' records beside it), the chat store
/// whose roster names the seats, and the folds the front holds across calls.
pub struct LoopEstate {
    pub fleet_global: PathBuf,
    pub state_root: PathBuf,
    pub chat_dir: Option<PathBuf>,
    pub folds: Arc<LoopMount>,
}

impl LoopEstate {
    fn arm_mount(&self, _new: impl FnOnce(&Self) -> LoopMount) -> Arc<LoopMount> {
        Arc::clone(&self.folds)
    }
}

/// The folds `fleet loop` holds and the reads running behind an answer, one per front.
pub struct LoopMount {
    /// Held folds, least recently read first.
    slots: Mutex<Vec<(PathBuf, Arc<Slot>)>>,
    /// The thread folding each transcript for [`LoopMount::read_within`], while it runs.
    runners: Mutex<HashMap<PathBuf, Arc<Runner>>>,
}

#[derive(Default)]
struct Slot {
    fold: Mutex<Option<Fold>>,
    /// (bytes read, bytes to read) while a read runs.
    reading: Mutex<Option<(u64, u64)>>,
}

#[derive(Clone)]
enum FoldErr {
    /// The transcript did not read (Python's `OSError`).
    Os,
    Defer(Defer),
}

#[derive(Default)]
struct Runner {
    done: Mutex<Option<Result<Arc<Slot>, FoldErr>>>,
    cv: Condvar,
}

/// Ensures a spawned `loop-fold` worker always retires its `LoopMount::runners` entry and wakes any waiting
/// `read_within` callers—both on normal completion (even when every caller already timed out) and on unwind.
struct RunnerGuard {
    mount: Arc<LoopMount>,
    path: PathBuf,
    runner: Option<Arc<Runner>>,
}

impl RunnerGuard {
    fn complete(&mut self, got: Result<Arc<Slot>, FoldErr>) {
        let Some(runner) = self.runner.take() else {
            return;
        };
        {
            let mut runners = relock(&self.mount.runners);
            if runners.get(&self.path).is_some_and(|r| Arc::ptr_eq(r, &runner)) {
                runners.remove(&self.path);
            }
        }
        if Arc::strong_count(&runner) > 1 {
            *relock(&runner.done) = Some(got);
            runner.cv.notify_all();
        }
    }
}

impl Drop for RunnerGuard {
    fn drop(&mut self) {
        self.complete(Err(FoldErr::Defer("cli.run.loop.panic")));
    }
}

impl Default for LoopMount {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopMount {
    /// The heap census's reading of what the folds hold now: (runners, ids, id_at, ups) summed over the held folds. A
    /// slot whose fold is busy (a read holds it) is skipped rather than waited on.
    pub fn census_counts(&self) -> (usize, usize, usize, usize) {
        let runners = relock(&self.runners).len();
        let slots: Vec<Arc<Slot>> = relock(&self.slots).iter().map(|(_, s)| Arc::clone(s)).collect();
        let (mut ids, mut id_at, mut ups) = (0, 0, 0);
        for slot in slots {
            if let Ok(held) = slot.fold.try_lock() {
                if let Some(f) = held.as_ref() {
                    ids += f.ids.len();
                    id_at += f.id_at.len();
                    ups += f.ups.len();
                }
            }
        }
        (runners, ids, id_at, ups)
    }

    pub fn new() -> Self {
        Self { slots: Mutex::new(Vec::new()), runners: Mutex::new(HashMap::new()) }
    }

    /// `Folds._slot`: the held slot for `path`, made most recently read; idle slots past `cap` dropped, oldest first.
    fn slot(&self, path: &Path, cap: usize) -> Arc<Slot> {
        let mut held = relock(&self.slots);
        let slot = match held.iter().position(|(p, _)| p == path) {
            Some(at) => held.remove(at).1,
            None => Arc::new(Slot::default()),
        };
        held.push((path.to_path_buf(), Arc::clone(&slot)));
        let cap = cap.max(1);
        let mut at = 0;
        while held.len() > cap && at < held.len() {
            if Arc::strong_count(&held[at].1) == 1 {
                held.remove(at);
            } else {
                at += 1;
            }
        }
        slot
    }

    fn peek(&self, path: &Path) -> Option<Arc<Slot>> {
        relock(&self.slots).iter().find(|(p, _)| p == path).map(|(_, s)| Arc::clone(s))
    }

    /// `Folds.read_within`: the fold of `path` when it is ready inside `wall_s`, else how far the read got; the read goes
    /// on behind the caller and a later call joins it or takes what it held.
    fn read_within(self: &Arc<Self>, path: &Path, wall_s: f64, cap: usize, home: Vec<u16>) -> Within {
        let runner = {
            let mut runners = relock(&self.runners);
            match runners.get(path) {
                Some(r) if relock(&r.done).is_none() => Arc::clone(r),
                _ => {
                    let r = Arc::new(Runner::default());
                    runners.insert(path.to_path_buf(), Arc::clone(&r));
                    let (me, p, theirs) = (Arc::clone(self), path.to_path_buf(), Arc::clone(&r));
                    let spawned = std::thread::Builder::new().name("loop-fold".into()).spawn(move || {
                        fleetd_infra::dutyio::fold("loop-fold", || {
                            let mut guard = RunnerGuard { mount: Arc::clone(&me), path: p.clone(), runner: Some(theirs) };
                            let slot = me.slot(&p, cap);
                            let got = fold_read(&slot, &p, &home).map(|()| slot);
                            guard.complete(got);
                        });
                    });
                    if spawned.is_err() {
                        runners.remove(path);
                        return Within::Failed(FoldErr::Defer("cli.run.loop.spawn"));
                    }
                    r
                }
            }
        };
        let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(wall_s.max(0.0));
        let mut done = relock(&runner.done);
        while done.is_none() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            done = runner.cv.wait_timeout(done, deadline - now).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
        let Some(got) = done.clone() else {
            drop(done);
            let (read, end) = self.peek(path).and_then(|s| *relock(&s.reading)).unwrap_or((0, 0));
            return Within::Folding(read, end);
        };
        drop(done);
        match got {
            Ok(slot) => Within::Ready(slot),
            Err(e) => Within::Failed(e),
        }
    }
}

enum Within {
    Ready(Arc<Slot>),
    Folding(u64, u64),
    Failed(FoldErr),
}

// ---------------------------------------------------------------------------------------------------- Python values

fn units(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

fn ps(s: &str) -> Py {
    Py::Str(units(s))
}

fn pi(n: i64) -> Py {
    Py::Int(n.to_string())
}

fn pf(x: f64) -> Py {
    Py::Float(x)
}

fn popt_f(x: Option<f64>) -> Py {
    x.map_or(Py::Null, Py::Float)
}

fn popt_i(x: Option<i64>) -> Py {
    x.map_or(Py::Null, pi)
}

fn dict(items: Vec<(&str, Py)>) -> Py {
    Py::Dict(items.into_iter().map(|(k, v)| (units(k), v)).collect())
}

/// A dict built up as Python's `out.update` does: a key already there keeps its place.
struct Out(Vec<(Vec<u16>, Py)>);

impl Out {
    fn set(&mut self, key: &str, value: Py) {
        let k = units(key);
        match self.0.iter_mut().find(|(have, _)| *have == k) {
            Some(slot) => slot.1 = value,
            None => self.0.push((k, value)),
        }
    }

    fn py(self) -> Py {
        Py::Dict(self.0)
    }
}

/// Python's `bool(value)`, `None` (a missing key) false.
fn truthy(v: Option<&Py>) -> bool {
    match v {
        None | Some(Py::Null) => false,
        Some(Py::Bool(b)) => *b,
        Some(Py::Int(d)) => !d.trim_start_matches('-').trim_start_matches('0').is_empty(),
        Some(Py::Float(f)) => *f != 0.0,
        Some(Py::Str(s)) => !s.is_empty(),
        Some(Py::List(l)) => !l.is_empty(),
        Some(Py::Dict(d)) => !d.is_empty(),
    }
}

fn is_str(v: Option<&Py>, want: &str) -> bool {
    matches!(v, Some(Py::Str(s)) if *s == units(want))
}

/// `x or {}` read as a dict: a falsy value is the empty dict, a truthy non-dict is the AttributeError Python raises.
fn dict_or_empty(v: Option<&Py>) -> Result<Option<&Py>, Defer> {
    match v {
        v if !truthy(v) => Ok(None),
        Some(d @ Py::Dict(_)) => Ok(Some(d)),
        _ => Err("cli.run.loop.not_a_dict"),
    }
}

/// `str(x)` for a value this port spells as Python does: a string.
fn str_of(v: &Py) -> Result<Vec<u16>, Defer> {
    match v {
        Py::Str(s) => Ok(s.clone()),
        _ => Err("cli.run.loop.str"),
    }
}

/// `str(x or default)`.
fn str_or(v: Option<&Py>, default: &str) -> Result<Vec<u16>, Defer> {
    match v {
        v if !truthy(v) => Ok(units(default)),
        Some(p) => str_of(p),
        None => Ok(units(default)),
    }
}

/// `for x in (v or ())`: a list's items, a dict's keys, a string's code points; a number is Python's TypeError.
fn py_iter(v: Option<&Py>) -> Result<Vec<Py>, Defer> {
    Ok(match v {
        v if !truthy(v) => Vec::new(),
        Some(Py::List(items)) => items.clone(),
        Some(Py::Dict(items)) => items.iter().map(|(k, _)| Py::Str(k.clone())).collect(),
        Some(Py::Str(s)) => char::decode_utf16(s.iter().copied())
            .map(|r| match r {
                Ok(c) => Py::Str(c.to_string().encode_utf16().collect()),
                Err(e) => Py::Str(vec![e.unpaired_surrogate()]),
            })
            .collect(),
        _ => return Err("cli.run.loop.iterate"),
    })
}

fn join(sep: &str, parts: Vec<Vec<u16>>) -> Vec<u16> {
    let sep = units(sep);
    let mut out = Vec::new();
    for (at, p) in parts.into_iter().enumerate() {
        if at > 0 {
            out.extend_from_slice(&sep);
        }
        out.extend(p);
    }
    out
}

/// Code points of a Python `str` held as UTF-16 (a lone surrogate is one).
fn code_points(s: &[u16]) -> impl Iterator<Item = u32> + '_ {
    char::decode_utf16(s.iter().copied()).map(|r| r.map(|c| c as u32).unwrap_or_else(|e| e.unpaired_surrogate() as u32))
}

fn cp_len(s: &[u16]) -> i64 {
    code_points(s).count() as i64
}

/// `_cjk`: code points past U+2E80.
fn cjk(s: &[u16]) -> i64 {
    code_points(s).filter(|&c| c > 0x2e80).count() as i64
}

/// `s[:n]` by code points.
fn cp_prefix(s: &[u16], n: usize) -> Vec<u16> {
    let mut out = Vec::new();
    for r in char::decode_utf16(s.iter().copied()).take(n) {
        match r {
            Ok(c) => out.extend(c.to_string().encode_utf16()),
            Err(e) => out.push(e.unpaired_surrogate()),
        }
    }
    out
}

fn text_of(s: &[u16]) -> Result<String, Defer> {
    String::from_utf16(s).map_err(|_| "cli.run.loop.surrogate")
}

/// Past 2**53 an int no longer converts to a float exactly, and the replay's float arithmetic over Python's unbounded ints
/// could round where this port's does not: such a value defers.
const BIG: i64 = 1 << 53;

fn small(x: i64) -> Result<i64, Defer> {
    if x.abs() > BIG {
        return Err("cli.run.loop.big_int");
    }
    Ok(x)
}

/// `_int(v)`: an int is itself (one past 2**53 defers), anything else 0.
fn int_of(v: Option<&Py>) -> Result<i64, Defer> {
    match v {
        Some(Py::Int(d)) => small(d.parse().map_err(|_| "cli.run.loop.big_int")?),
        _ => Ok(0),
    }
}

/// Python's `max(a, b)` over floats: the first unless the second is greater.
fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// `round(x)` to an int: half to even. A value past i64 defers.
fn round_int(x: f64) -> Result<i64, Defer> {
    let r = x.round_ties_even();
    if !r.is_finite() || r.abs() >= 9.2e18 {
        return Err("cli.run.loop.round");
    }
    Ok(r as i64)
}

/// `median(xs)` over ints: the middle one, or the floor of the two middles' mean.
fn median(xs: &[i64]) -> Option<i64> {
    let mut xs = xs.to_vec();
    xs.sort_unstable();
    let n = xs.len();
    if n == 0 {
        return None;
    }
    Some(if n % 2 == 1 { xs[n / 2] } else { (i128::from(xs[n / 2 - 1]) + i128::from(xs[n / 2])).div_euclid(2) as i64 })
}

/// CPython's `sum()` of floats (3.12+): Neumaier's compensated sum, started from the int 0.
fn py_fsum(xs: impl IntoIterator<Item = f64>) -> f64 {
    let mut it = xs.into_iter();
    let Some(first) = it.next() else { return 0.0 };
    let (mut total, mut c) = (0.0 + first, 0.0f64);
    for x in it {
        let t = total + x;
        if total.abs() >= x.abs() {
            c += (total - t) + x;
        } else {
            c += (x - t) + total;
        }
        total = t;
    }
    if c != 0.0 && c.is_finite() {
        total += c;
    }
    total
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// `dict.get(key)` on a parsed record; `None` for a missing key or a value that is not a dict.
fn get<'a>(d: &'a Py, key: &str) -> Option<&'a Py> {
    match d {
        Py::Dict(items) => {
            let k = units(key);
            items.iter().find(|(have, _)| *have == k).map(|(_, v)| v)
        }
        _ => None,
    }
}

/// `d.get(key)` where Python calls `.get` on whatever `d` is: a non-dict is the AttributeError Python raises.
fn need_dict(d: &Py) -> Result<&Py, Defer> {
    match d {
        Py::Dict(_) => Ok(d),
        _ => Err("cli.run.loop.not_a_dict"),
    }
}

// ---------------------------------------------------------------------------------------------------- the fold

#[derive(Clone, Copy)]
struct Req {
    at: Option<f64>,
    ctx: i64,
    cr: i64,
    cw: i64,
    inp: i64,
    out: i64,
}

struct Comp {
    at: Option<f64>,
    pre: i64,
    post: i64,
    trig: Vec<u16>,
    /// `len(reqs)` when the compaction was read: the index of the first request after it.
    k: usize,
}

struct Part {
    kind: &'static str,
    name: Vec<u16>,
    chars: i64,
    cjk: i64,
}

#[derive(Clone, Copy)]
struct First {
    at: Option<f64>,
    ctx: i64,
    cr: i64,
    cw: i64,
    inp: i64,
}

#[derive(Default)]
struct After {
    boundary: Option<usize>,
    first: Option<First>,
    first_index: Option<usize>,
    parts: Vec<Part>,
    sealed: bool,
}

struct Ups {
    ts: Py,
    text: Vec<u16>,
    command: Vec<u16>,
}

/// (inode, device, size, (mtime s, ns), (ctime s, ns)): what `Folds.read` keys a fold by.
type Key = (u64, u64, u64, (i64, i64), (i64, i64));

/// `_new_state`: one transcript's fold.
struct Fold {
    key: Key,
    offset: u64,
    lines: u64,
    /// Message ids seen, oldest first, at most [`IDS_KEEP`], with the request each one is.
    ids: VecDeque<Vec<u16>>,
    id_at: HashMap<Vec<u16>, usize>,
    reqs: Vec<Req>,
    comp: Vec<Comp>,
    after: After,
    ups: VecDeque<Ups>,
    cwd: Option<Vec<u16>>,
    summaries: Vec<i64>,
}

impl Fold {
    fn new(key: Key) -> Self {
        Fold {
            key,
            offset: 0,
            lines: 0,
            ids: VecDeque::new(),
            id_at: HashMap::new(),
            reqs: Vec::new(),
            comp: Vec::new(),
            after: After::default(),
            ups: VecDeque::new(),
            cwd: None,
            summaries: Vec::new(),
        }
    }

    /// `_part`: a floor part's text added to its (kind, name) row, unless the floor is sealed or the text is no string.
    fn part(&mut self, kind: &'static str, name: Vec<u16>, text: Option<&Py>) {
        let Some(Py::Str(text)) = text else { return };
        self.part_text(kind, name, text);
    }

    fn part_text(&mut self, kind: &'static str, name: Vec<u16>, text: &[u16]) {
        if self.after.sealed {
            return;
        }
        let (chars, wide) = (cp_len(text), cjk(text));
        match self.after.parts.iter_mut().find(|p| p.kind == kind && p.name == name) {
            Some(p) => {
                p.chars += chars;
                p.cjk += wide;
            }
            None => self.after.parts.push(Part { kind, name, chars, cjk: wide }),
        }
    }
}

/// `json.loads(line)` over a transcript line's bytes: `Ok(None)` where Python raises ValueError (the line is skipped).
/// Python decodes bytes by `json.detect_encoding` with `surrogatepass`; a line in UTF-16 or UTF-32, or one carrying an
/// encoded surrogate, defers, and so does one nested past this parser's depth or with an int past Python's digit limit.
fn parse_line(line: &[u8]) -> Result<Option<Py>, Defer> {
    let n = line.len();
    if line.starts_with(&[0xfe, 0xff]) || line.starts_with(&[0xff, 0xfe]) {
        return Err("cli.run.loop.encoding");
    }
    if (n >= 4 || n == 2) && (line[0] == 0 || line[1] == 0) {
        return Err("cli.run.loop.encoding");
    }
    let body = line.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(line);
    let text = match std::str::from_utf8(body) {
        Ok(t) => t,
        Err(_) if body.windows(2).any(|w| w[0] == 0xed && (0xa0..=0xbf).contains(&w[1])) => {
            return Err("cli.run.loop.surrogate")
        }
        Err(_) => return Ok(None),
    };
    let mut run = 0usize;
    for b in body {
        run = if b.is_ascii_digit() { run + 1 } else { 0 };
        if run > 4300 {
            return Err("cli.run.loop.digits");
        }
    }
    match pyjson::loads(text) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.contains("too deep") => Err("cli.run.loop.depth"),
        Err(_) => Ok(None),
    }
}

/// The line's record, parsed once on first need: `Ok(None)` when it does not parse (Python's ValueError skips the line).
struct Line<'a> {
    bytes: &'a [u8],
    rec: Option<Option<Py>>,
}

impl<'a> Line<'a> {
    fn rec(&mut self) -> Result<Option<&Py>, Defer> {
        if self.rec.is_none() {
            self.rec = Some(parse_line(self.bytes)?);
        }
        Ok(self.rec.as_ref().and_then(|r| r.as_ref()))
    }
}

/// `_consume`: fold one complete transcript line.
fn consume(f: &mut Fold, bytes: &[u8], home: &[u16]) -> Result<(), Defer> {
    let head = &bytes[..bytes.len().min(ATTACH_LOOK)];
    let mut line = Line { bytes, rec: None };
    if has(head, b"\"compact_boundary\"") {
        let Some(rec) = line.rec()? else { return Ok(()) };
        if is_str(get(rec, "type"), "system")
            && is_str(get(rec, "subtype"), "compact_boundary")
            && !truthy(get(rec, "isSidechain"))
        {
            let meta = dict_or_empty(get(rec, "compactMetadata"))?;
            let pre = int_of(meta.and_then(|m| get(m, "preTokens")))?;
            let post = int_of(meta.and_then(|m| get(m, "postTokens")))?;
            let trig = str_or(meta.and_then(|m| get(m, "trigger")), "auto")?;
            let at = epoch(get(rec, "timestamp"))?;
            f.comp.push(Comp { at, pre, post, trig, k: f.reqs.len() });
            f.after = After { boundary: Some(f.comp.len() - 1), ..After::default() };
            return Ok(());
        }
    }
    if has(head, b"\"api-request-shape\"") {
        let Some(rec) = line.rec()? else { return Ok(()) };
        if is_str(get(rec, "type"), "api-request-shape") && !truthy(get(rec, "isSidechain")) {
            f.after.sealed = true;
            return Ok(());
        }
    }
    if has(head, b"\"attachment\"") && (has(head, b"UserPromptSubmit") || !f.after.sealed) {
        let Some(rec) = line.rec()? else { return Ok(()) };
        let rec = need_dict(rec)?;
        if is_str(get(rec, "type"), "attachment") && !truthy(get(rec, "isSidechain")) {
            attachment(f, rec, home)?;
        }
        return Ok(());
    }
    if !f.after.sealed && has(bytes, b"\"isCompactSummary\"") {
        let Some(rec) = line.rec()? else { return Ok(()) };
        if matches!(get(rec, "isCompactSummary"), Some(Py::Bool(true))) && !truthy(get(rec, "isSidechain")) {
            let content = dict_or_empty(get(rec, "message"))?.and_then(|m| get(m, "content"));
            let text = match content {
                Some(Py::Str(s)) => s.clone(),
                other => units(&pyjson::dumps_default(other.unwrap_or(&Py::Null), true)),
            };
            f.part_text("summary", units("compaction summary"), &text);
            if f.after.boundary.is_some() {
                f.summaries.push(cp_len(&text));
            }
            return Ok(());
        }
    }
    if !has(bytes, b"\"usage\"") || !has(bytes, b"\"role\":\"assistant\"") {
        return Ok(());
    }
    let Some(rec) = line.rec()? else { return Ok(()) };
    let rec = need_dict(rec)?;
    if !is_str(get(rec, "type"), "assistant") || truthy(get(rec, "isSidechain")) {
        return Ok(());
    }
    let Some(msg) = dict_or_empty(get(rec, "message"))? else { return Ok(()) };
    let Some(usage @ Py::Dict(_)) = get(msg, "usage") else { return Ok(()) };
    if let Some(Py::Str(cwd)) = get(rec, "cwd") {
        f.cwd = Some(cwd.clone());
    }
    let cr = int_of(get(usage, "cache_read_input_tokens"))?;
    let cw = int_of(get(usage, "cache_creation_input_tokens"))?;
    let inp = int_of(get(usage, "input_tokens"))?;
    let out = int_of(get(usage, "output_tokens"))?;
    let ctx = small(inp + cr + cw)?;
    let row = Req { at: epoch(get(rec, "timestamp"))?, ctx, cr, cw, inp, out };
    let mid = match get(msg, "id") {
        m if !truthy(m) => None,
        Some(Py::Str(s)) => Some(s.clone()),
        Some(_) => return Err("cli.run.loop.message_id"),
        None => None,
    };
    let at = match mid.as_ref().and_then(|m| f.id_at.get(m)) {
        Some(&at) => {
            f.reqs[at] = row;
            at
        }
        None => {
            let at = f.reqs.len();
            if let Some(m) = mid {
                f.id_at.insert(m.clone(), at);
                f.ids.push_back(m);
                if f.ids.len() > IDS_KEEP {
                    if let Some(old) = f.ids.pop_front() {
                        f.id_at.remove(&old);
                    }
                }
            }
            f.reqs.push(row);
            at
        }
    };
    let after = &mut f.after;
    if after.first.is_none() && row.ctx > 0 {
        after.first_index = Some(at);
        after.sealed = true;
    }
    if after.first_index == Some(at) {
        after.first = Some(First { at: row.at, ctx: row.ctx, cr, cw, inp });
    }
    Ok(())
}

/// `_attachment`: what an attachment record adds to the floor's parts, or the hook text a turn was told.
fn attachment(f: &mut Fold, rec: &Py, home: &[u16]) -> Result<(), Defer> {
    let Some(a @ Py::Dict(_)) = get(rec, "attachment") else { return Ok(()) };
    let ty = get(a, "type");
    let event = get(a, "hookEvent");
    if is_str(event, "UserPromptSubmit") && (is_str(ty, "hook_success") || is_str(ty, "hook_additional_context")) {
        let mut text = match get(a, "content") {
            Some(Py::List(items)) => Some(join("\n", items.iter().map(str_of).collect::<Result<_, _>>()?)),
            Some(Py::Str(s)) => Some(s.clone()),
            _ => None,
        };
        if text.as_ref().is_none_or(|t| t.is_empty()) {
            text = Some(match get(a, "stdout") {
                Some(Py::Str(s)) => s.clone(),
                _ => Vec::new(),
            });
        }
        let text = text.unwrap_or_default();
        if !text.is_empty() {
            let command = str_or(get(a, "command"), "")?;
            f.ups.push_back(Ups { ts: get(rec, "timestamp").cloned().unwrap_or(Py::Null), text, command });
            while f.ups.len() > TEXT_KEEP {
                f.ups.pop_front();
            }
        }
        return Ok(());
    }
    if f.after.sealed {
        return Ok(());
    }
    let joined = |key: &str, sep: &str| -> Result<Vec<u16>, Defer> {
        Ok(join(sep, py_iter(get(a, key))?.iter().map(str_of).collect::<Result<_, _>>()?))
    };
    if is_str(ty, "instructions") {
        for file in py_iter(get(a, "files"))? {
            if let Py::Dict(_) = file {
                let path = tilde(get(&file, "path"), home)?;
                let kind = if path.ends_with(&units("/memory/MEMORY.md")) { "memory" } else { "claude_md" };
                f.part(kind, path, get(&file, "content"));
            }
        }
    } else if is_str(ty, "invoked_skills") {
        for skill in py_iter(get(a, "skills"))? {
            if let Py::Dict(_) = skill {
                let name = str_or(get(&skill, "name"), "?")?;
                f.part("skill", name, get(&skill, "content"));
            }
        }
    } else if is_str(ty, "deferred_tools_delta") {
        let text = joined("addedLines", "\n")?;
        f.part_text("listing", units("deferred tool names"), &text);
    } else if is_str(ty, "agent_listing_delta") {
        let text = joined("addedLines", "\n")?;
        f.part_text("listing", units("agent listing"), &text);
    } else if is_str(ty, "mcp_instructions_delta") {
        let text = joined("addedBlocks", "\n\n")?;
        f.part_text("listing", units("MCP server instructions"), &text);
    } else if is_str(ty, "skill_listing") {
        let text = match get(a, "content") {
            Some(Py::Str(s)) => s.clone(),
            _ => units(&pyjson::dumps_default(a, true)),
        };
        f.part_text("listing", units("skill listing"), &text);
    } else if is_str(ty, "hook_additional_context") && is_str(event, "SessionStart") {
        let text = match get(a, "content") {
            Some(Py::List(items)) => join("\n", items.iter().map(str_of).collect::<Result<_, _>>()?),
            other => str_or(other, "")?,
        };
        f.part_text("hook", units("SessionStart hook text"), &text);
    } else if RESTORED.iter().any(|r| is_str(ty, r)) {
        let text = units(&pyjson::dumps_default(a, true));
        f.part_text("restored", units("restored files, tasks and environment"), &text);
    }
    Ok(())
}

/// `_tilde(path)`: a path under the home spelled from `~`.
fn tilde(path: Option<&Py>, home: &[u16]) -> Result<Vec<u16>, Defer> {
    let path = str_or(path, "")?;
    let mut prefix = home.to_vec();
    prefix.push(u16::from(b'/'));
    Ok(if path.starts_with(&prefix) {
        let mut out = units("~");
        out.extend_from_slice(&path[home.len()..]);
        out
    } else {
        path
    })
}

/// `os.path.expanduser("~")` from `$HOME`, as UTF-16; unset or not UTF-8 defers.
fn user_home() -> Result<String, Defer> {
    let home = std::env::var("HOME").map_err(|_| "cli.run.loop.home")?;
    let home = home.trim_end_matches('/');
    Ok(if home.is_empty() { "/".to_string() } else { home.to_string() })
}

/// `Folds.read`: the fold of `path`, resumed when the file only grew; a shrink, a new file, or a same-size rewrite starts
/// over. A transcript that is packed, in part or whole, has its rows out of the file at `path`: it is unpacked and read from
/// its start once, and again only when that file is another. A line Python's fold would crash on discards the fold and defers.
fn fold_read(slot: &Slot, path: &Path, home: &[u16]) -> Result<(), FoldErr> {
    let mut held = relock(&slot.fold);
    let meta = fs::metadata(path).map_err(|_| FoldErr::Os)?;
    let key: Key =
        (meta.ino(), meta.dev(), meta.size(), (meta.mtime(), meta.mtime_nsec()), (meta.ctime(), meta.ctime_nsec()));
    let packed = transcript::partly_packed(path);
    let mut fold = held.take();
    let other = |f: &Fold| if packed { f.key != key } else { (f.key.0, f.key.1) != (key.0, key.1) || key.2 < f.offset };
    if fold.as_ref().is_some_and(other) {
        fold = None;
    }
    if let Some(f) = fold.as_ref() {
        if (f.key.2, f.key.3, f.key.4) == (key.2, key.3, key.4) {
            *held = fold;
            return Ok(());
        }
        if key.2 == f.key.2 && (key.3 != f.key.3 || key.4 != f.key.4) {
            fold = None;
        }
    }
    let mut fold = fold.unwrap_or_else(|| Fold::new(key));
    *relock(&slot.reading) = Some((fold.offset, key.2));
    let done = (|| -> Result<(), FoldErr> {
        if meta.is_dir() {
            return Err(FoldErr::Os);
        }
        let mut file = if packed { transcript::open(path) } else { File::open(path) }.map_err(|_| FoldErr::Os)?;
        let end = if packed { file.metadata().map_err(|_| FoldErr::Os)?.len() } else { key.2 };
        file.seek(SeekFrom::Start(fold.offset)).map_err(|_| FoldErr::Os)?;
        let mut reader = BufReader::with_capacity(1 << 20, file);
        let (mut pos, mut buf) = (fold.offset, Vec::new());
        let mut advised_to = pos;
        const ADVISE_STRIDE: u64 = 16 << 20;
        while pos < end {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf).map_err(|_| FoldErr::Os)?;
            if n == 0 || buf.last() != Some(&b'\n') {
                break;
            }
            pos += n as u64;
            fold.lines += 1;
            if fold.lines & 4095 == 0 {
                *relock(&slot.reading) = Some((pos, end));
            }
            if end >= fleetd_infra::fs::COLD_FADVISE_BYTES && pos.saturating_sub(advised_to) >= ADVISE_STRIDE {
                fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), advised_to, pos - advised_to);
                advised_to = pos;
            }
            consume(&mut fold, &buf, home).map_err(FoldErr::Defer)?;
        }
        if end >= fleetd_infra::fs::COLD_FADVISE_BYTES && pos > advised_to {
            fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), advised_to, pos - advised_to);
        }
        drop(reader);
        fold.offset = pos;
        Ok(())
    })();
    *relock(&slot.reading) = None;
    done?;
    fold.key = key;
    *held = Some(fold);
    Ok(())
}

// ---------------------------------------------------------------------------------------------------- timestamps

/// `_epoch(ts)`: `datetime.fromisoformat(ts.replace("Z", "+00:00"))` as epoch seconds, a naive time read as UTC; `None` where
/// Python's parse raises ValueError. A spelling this port does not read (a basic-format date, a week date, another
/// separator, an offset with seconds) defers rather than guess which one Python takes.
fn epoch(ts: Option<&Py>) -> Result<Option<f64>, Defer> {
    let Some(Py::Str(raw)) = ts else { return Ok(None) };
    if raw.is_empty() {
        return Ok(None);
    }
    let text = text_of(raw)?.replace('Z', "+00:00");
    Ok(iso_micros(&text)?.map(|us| us as f64 / 1e6))
}

fn digits(b: &[u8], at: usize, n: usize) -> Option<i64> {
    let part = b.get(at..at + n)?;
    if !part.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(part.iter().fold(0i64, |acc, d| acc * 10 + i64::from(d - b'0')))
}

/// `YYYY-MM-DD[(T|t| )HH[:MM[:SS[.f+]]][(+|-)HH[:]MM]]` -> microseconds since the epoch.
fn iso_micros(text: &str) -> Result<Option<i64>, Defer> {
    const ODD: Defer = "cli.run.loop.timestamp";
    let b = text.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return Err(ODD);
    }
    let (Some(y), Some(mo), Some(d)) = (digits(b, 0, 4), digits(b, 5, 2), digits(b, 8, 2)) else { return Err(ODD) };
    // A real calendar day, through fleetd-infra time.rs's one calendar (its round trip refuses Feb 30 and month 13).
    let days = fleetd_infra::time::days_from_civil(y, mo, d);
    if y < 1 || !(1..=12).contains(&mo) || d < 1 || fleetd_infra::time::civil_from_days(days) != (y, mo, d) {
        return Ok(None);
    }
    let mut secs = days * 86400;
    let mut micros = 0i64;
    if b.len() > 10 {
        if !matches!(b[10], b'T' | b't' | b' ') {
            return Err(ODD);
        }
        let mut at = 11;
        let h = digits(b, at, 2).ok_or(ODD)?;
        at += 2;
        let (mut mi, mut s) = (0, 0);
        if b.get(at) == Some(&b':') {
            mi = digits(b, at + 1, 2).ok_or(ODD)?;
            at += 3;
            if b.get(at) == Some(&b':') {
                s = digits(b, at + 1, 2).ok_or(ODD)?;
                at += 3;
                if b.get(at) == Some(&b'.') {
                    let start = at + 1;
                    let mut end = start;
                    while end < b.len() && b[end].is_ascii_digit() {
                        end += 1;
                    }
                    if end == start {
                        return Err(ODD);
                    }
                    let mut frac = b[start..end.min(start + 6)].to_vec();
                    frac.resize(6, b'0');
                    micros = digits(&frac, 0, 6).ok_or(ODD)?;
                    at = end;
                }
            }
        }
        if h == 24 {
            return Err(ODD);
        }
        if h > 23 || mi > 59 || s > 59 {
            return Ok(None);
        }
        secs += h * 3600 + mi * 60 + s;
        if at < b.len() {
            let sign = match b[at] {
                b'+' => 1,
                b'-' => -1,
                _ => return Err(ODD),
            };
            let oh = digits(b, at + 1, 2).ok_or(ODD)?;
            let rest = &b[at + 3..];
            let om = match rest {
                [b':', ..] if rest.len() == 3 => digits(rest, 1, 2).ok_or(ODD)?,
                _ if rest.len() == 2 => digits(rest, 0, 2).ok_or(ODD)?,
                _ => return Err(ODD),
            };
            if oh > 23 || om > 59 {
                return Ok(None);
            }
            secs -= sign * (oh * 3600 + om * 60);
        }
    }
    Ok(Some(secs * 1_000_000 + micros))
}

// ---------------------------------------------------------------------------------------------------- settings

/// One setting, read as Python's resolver reads it and held to its catalog law; a value outside it, or an unreadable
/// settings file, defers rather than guess what the Python side makes of it.
fn setting(mount: &LoopEstate, key: &str) -> Result<JsonValue, Defer> {
    fleetd_store::SettingsDuty::new(&mount.fleet_global)
        .fold()
        .get("fleet")
        .and_then(|p| p.lookup(key, None))
        .map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
        .ok_or("cli.run.loop.setting")
}

fn int_setting(mount: &LoopEstate, key: &str, lo: i64, hi: i64) -> Result<i64, Defer> {
    match setting(mount, key)?.as_i64() {
        Some(n) if (lo..=hi).contains(&n) => Ok(n),
        _ => Err("cli.run.loop.setting"),
    }
}

fn number_setting(mount: &LoopEstate, key: &str, lo: f64, hi: f64) -> Result<f64, Defer> {
    match setting(mount, key)?.as_f64() {
        Some(v) if v.is_finite() && (lo..=hi).contains(&v) => Ok(v),
        _ => Err("cli.run.loop.setting"),
    }
}

fn words_setting(mount: &LoopEstate, key: &str) -> Result<Vec<String>, Defer> {
    match setting(mount, key)? {
        JsonValue::Array(items) if !items.is_empty() => items
            .into_iter()
            .map(|w| match w {
                JsonValue::String(s) if !s.trim().is_empty() => Ok(s),
                _ => Err("cli.run.loop.setting"),
            })
            .collect(),
        _ => Err("cli.run.loop.setting"),
    }
}

// ---------------------------------------------------------------------------------------------------- which transcript

fn magic(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

fn utf8(p: &Path) -> Result<String, Defer> {
    p.to_str().map(String::from).ok_or("cli.run.loop.path")
}

/// `os.path.lexists`.
fn lexists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// `os.path.isdir` (follows links).
fn isdir(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_dir())
}

/// `os.path.getmtime` as CPython makes the float: seconds plus nanoseconds times 1e-9.
fn getmtime(p: &Path) -> Option<f64> {
    let m = fs::metadata(p).ok()?;
    Some(m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
}

/// glob's `_glob1`: the names in `dir` the pattern matches, hidden names left out unless the pattern is hidden; `dironly`
/// keeps directories (links followed). A directory that does not list is no names.
fn glob1(dir: &str, pat: &str, dironly: bool) -> Result<Vec<String>, Defer> {
    let Ok(it) = fs::read_dir(if dir.is_empty() { "." } else { dir }) else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for entry in it {
        let Ok(entry) = entry else { return Ok(out) };
        let name = entry.file_name().into_string().map_err(|_| "cli.run.loop.path")?;
        if dironly {
            let is_dir = match entry.file_type() {
                Ok(t) if t.is_symlink() => isdir(&entry.path()),
                Ok(t) => t.is_dir(),
                Err(_) => false,
            };
            if !is_dir {
                continue;
            }
        }
        if name.starts_with('.') && !pat.starts_with('.') {
            continue;
        }
        if fleetd_infra::glob::fnmatch_case(&name, pat) {
            out.push(name);
        }
    }
    Ok(out)
}

/// `os.path.split`.
fn split(p: &str) -> (String, String) {
    let at = p.rfind('/').map_or(0, |i| i + 1);
    let (head, tail) = p.split_at(at);
    let trimmed = head.trim_end_matches('/');
    (if trimmed.is_empty() { head.to_string() } else { trimmed.to_string() }, tail.to_string())
}

/// `os.path.join(a, b)`.
fn pjoin(a: &str, b: &str) -> String {
    if b.starts_with('/') || a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// `glob.glob(pattern)` for an absolute pattern of `*` and `?` (glob's `_iglob`, unsorted); a `[` set or a relative
/// pattern defers.
fn glob(pattern: &str) -> Result<Vec<String>, Defer> {
    if !pattern.starts_with('/') || pattern.contains('[') {
        return Err("cli.run.loop.glob");
    }
    iglob(pattern, false)
}

fn iglob(pattern: &str, dironly: bool) -> Result<Vec<String>, Defer> {
    let (dirname, basename) = split(pattern);
    if !magic(pattern) {
        let hit = if basename.is_empty() { isdir(Path::new(&dirname)) } else { lexists(Path::new(pattern)) };
        return Ok(if hit { vec![pattern.to_string()] } else { Vec::new() });
    }
    let dirs = if dirname != pattern && magic(&dirname) { iglob(&dirname, true)? } else { vec![dirname] };
    let mut out = Vec::new();
    for dir in dirs {
        let names = if magic(&basename) {
            glob1(&dir, &basename, dironly)?
        } else if basename.is_empty() {
            if isdir(Path::new(&dir)) { vec![String::new()] } else { Vec::new() }
        } else if lexists(&Path::new(&dir).join(&basename)) {
            vec![basename.clone()]
        } else {
            Vec::new()
        };
        out.extend(names.into_iter().map(|n| pjoin(&dir, &n)));
    }
    Ok(out)
}

/// `os.path.realpath` (not strict): the longest existing prefix resolved, the rest kept as spelled.
fn realpath(p: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(p) {
        return real;
    }
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) if parent != p => realpath(parent).join(name),
        _ => p.to_path_buf(),
    }
}

/// `seatconfig.homes(patterns, fleet_home)`'s real paths: every config home the patterns name, deduped, as found.
fn claude_homes(patterns: &[String], fleet_home: &str, fleet_global: &Path, user_home: &str) -> Result<Vec<String>, Defer> {
    let proxy_root = format!("{}/", utf8(&realpath(&fleet_global.join("seats")))?);
    let (mut out, mut seen) = (Vec::new(), std::collections::HashSet::new());
    for pattern in patterns {
        let spelled = pattern.replace("{fleet_home}", fleet_home);
        let spelled = match spelled.strip_prefix('~') {
            Some(rest) => format!("{user_home}{rest}"),
            None => spelled,
        };
        let mut found = glob(&spelled)?;
        found.sort();
        for path in found {
            let Ok(real) = fs::canonicalize(&path) else { continue };
            let real = utf8(&real)?;
            if seen.contains(&real) || !isdir(Path::new(&real)) || format!("{real}/").starts_with(&proxy_root) {
                continue;
            }
            seen.insert(real.clone());
            out.push(real);
        }
    }
    Ok(out)
}

fn listdir(dir: &Path) -> Result<Option<Vec<String>>, Defer> {
    let Ok(it) = fs::read_dir(dir) else { return Ok(None) };
    let mut out = Vec::new();
    for entry in it {
        let Ok(entry) = entry else { return Ok(None) };
        out.push(entry.file_name().into_string().map_err(|_| "cli.run.loop.path")?);
    }
    Ok(Some(out))
}

/// `sessioncatalog.seat_claude_roots`: every minted seat's Claude projects root, family and instance, real and sorted.
fn seat_roots(fleet_global: &Path) -> Result<Vec<String>, Defer> {
    let root = fleet_global.join("seats");
    let Some(families) = listdir(&root)? else { return Ok(Vec::new()) };
    let mut out = std::collections::BTreeSet::new();
    for family in families {
        let mut found = vec![root.join(&family).join("claude").join("projects")];
        if let Some(names) = listdir(&root.join(&family).join("instances"))? {
            found.extend(names.iter().map(|n| root.join(&family).join("instances").join(n).join("claude").join("projects")));
        }
        for path in found {
            if isdir(&path) {
                out.insert(utf8(&realpath(&path))?);
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// `transcript_dirs`: each config home's `projects` and each seat root, deduped, the ones that are directories.
fn transcript_dirs(homes: &[String], roots: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in homes.iter().map(|h| pjoin(h, "projects")).chain(roots.iter().cloned()) {
        if !out.contains(&d) {
            out.push(d);
        }
    }
    out.retain(|d| isdir(Path::new(d)));
    out
}

/// `locate(session, cwd, dirs)`: the newest `<dir>/<project>/<session>.jsonl`, or its packed twin, the cwd's folder probed
/// first.
fn locate(session: Option<&str>, cwd: Option<&Py>, dirs: &[String]) -> Result<(Option<String>, String), Defer> {
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return Ok((None, "no session is bound to this seat yet".into()));
    };
    if magic(session) || session.contains(['/', '\0']) {
        return Err("cli.run.loop.session");
    }
    let slug = text_of(&str_or(cwd, "")?)?.replace(['/', '.'], "-");
    let base = format!("{session}.jsonl");
    let mut found = Vec::new();
    for d in dirs {
        if magic(d) {
            return Err("cli.run.loop.glob");
        }
        let direct = pjoin(&pjoin(d, &slug), &base);
        if !slug.is_empty() && fs::metadata(&direct).is_ok_and(|m| m.is_file()) {
            found.push(direct);
            continue;
        }
        for name in glob1(d, "*", true)? {
            let p = pjoin(&pjoin(d, &name), &base);
            if lexists(Path::new(&p)) {
                found.push(p);
            } else if let Some((packed, _)) = transcript::in_folder(&Path::new(d).join(&name), session) {
                found.push(utf8(&packed)?);
            }
        }
    }
    let mut best: Option<(f64, String)> = None;
    for p in found {
        let Some(t) = getmtime(Path::new(&p)) else { continue };
        if best.as_ref().is_none_or(|(bt, bp)| t > *bt || (t == *bt && p > *bp)) {
            best = Some((t, p));
        }
    }
    Ok(match best {
        Some((_, p)) => (Some(p), String::new()),
        None => (
            None,
            format!(
                "no Claude transcript for session {session} under {} config homes; a seat on another harness records no \
                 per-request context",
                dirs.len()
            ),
        ),
    })
}

/// What `exact_index` read: ({part key: exact tokens}, {part key: chars as written}, the file).
#[derive(Default)]
struct Exact {
    counts: HashMap<Vec<u16>, i64>,
    counted: HashMap<Vec<u16>, Py>,
    source: Option<String>,
}

/// `exact_index(fleet_home)`: the newest floor measurement under the fleet home, or empties.
fn exact_index(fleet_home: &str) -> Result<Exact, Defer> {
    if magic(fleet_home) {
        return Err("cli.run.loop.glob");
    }
    let mut best = (0.0f64, String::new());
    for a in glob1(fleet_home, "*", true)? {
        let reviews = pjoin(&pjoin(fleet_home, &a), "reviews");
        if !lexists(Path::new(&reviews)) {
            continue;
        }
        for b in glob1(&reviews, "*", true)? {
            let p = pjoin(&pjoin(&pjoin(&reviews, &b), "floor"), "parts_index.json");
            if !lexists(Path::new(&p)) {
                continue;
            }
            let Some(t) = getmtime(Path::new(&p)) else { continue };
            if t > best.0 || (t == best.0 && p > best.1) {
                best = (t, p);
            }
        }
    }
    if best.1.is_empty() {
        return Ok(Exact::default());
    }
    let Ok(bytes) = fs::read(&best.1) else { return Ok(Exact::default()) };
    let Ok(text) = String::from_utf8(bytes) else { return Ok(Exact::default()) };
    let doc = match pyjson::loads(&text) {
        Ok(doc) => doc,
        Err(e) if e.contains("too deep") => return Err("cli.run.loop.depth"),
        Err(_) => return Ok(Exact::default()),
    };
    let Some(doc) = dict_or_empty(Some(&doc))? else { return Ok(Exact { source: Some(best.1), ..Exact::default() }) };
    let parts = match get(doc, "parts") {
        p if !truthy(p) => return Ok(Exact { source: Some(best.1), ..Exact::default() }),
        Some(Py::Dict(items)) => items,
        _ => return Err("cli.run.loop.not_a_dict"),
    };
    let mut out = Exact { source: Some(best.1), ..Exact::default() };
    for (k, v) in parts {
        if let Py::Dict(_) = v {
            match get(v, "tokens_exact") {
                Some(Py::Int(d)) => {
                    out.counts.insert(k.clone(), d.parse().map_err(|_| "cli.run.loop.big_int")?);
                }
                Some(Py::Bool(_)) => return Err("cli.run.loop.bool_int"),
                _ => {}
            }
            out.counted.insert(k.clone(), get(v, "chars").cloned().unwrap_or(Py::Null));
        }
    }
    Ok(out)
}

/// Python's `value == n` for a JSON value against an int.
fn eq_int(v: Option<&Py>, n: i64) -> bool {
    match v {
        Some(Py::Int(d)) => d.parse::<i64>().is_ok_and(|x| x == n),
        Some(Py::Float(x)) => *x == n as f64 && (n as f64) as i64 == n,
        Some(Py::Bool(b)) => i64::from(*b) == n,
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------------- what the fold says

/// `series`: `(t0, S, C)`; S rows `[t, ctx, cache_read, cache_write, input, output]`, C rows `[t, pre, post, trigger, k]`.
struct Series {
    t0: Option<i64>,
    s: Vec<[i64; 6]>,
    c: Vec<(i64, i64, i64, Vec<u16>, usize)>,
}

fn trunc(x: f64) -> Result<i64, Defer> {
    let t = x.trunc();
    if !t.is_finite() || t.abs() >= 9.2e18 {
        return Err("cli.run.loop.time");
    }
    Ok(t as i64)
}

fn series(f: &Fold) -> Result<Series, Defer> {
    let keep: Vec<usize> = (0..f.reqs.len()).filter(|&i| f.reqs[i].ctx > 0 && f.reqs[i].at.is_some()).collect();
    let Some(&first) = keep.first() else { return Ok(Series { t0: None, s: Vec::new(), c: Vec::new() }) };
    let t0 = trunc(f.reqs[first].at.unwrap_or_default())?;
    let mut s = Vec::with_capacity(keep.len());
    for &i in &keep {
        let r = f.reqs[i];
        s.push([trunc(r.at.unwrap_or_default())? - t0, r.ctx, r.cr, r.cw, r.inp, r.out]);
    }
    let mut c = Vec::new();
    for comp in &f.comp {
        if let Some(at) = comp.at {
            c.push((trunc(at)? - t0, comp.pre, comp.post, comp.trig.clone(), keep.partition_point(|&i| i < comp.k)));
        }
    }
    Ok(Series { t0: Some(t0), s, c })
}

/// `_part_key`: the floor measurement's key for a part.
fn part_key(p: &Part) -> Option<Vec<u16>> {
    match p.kind {
        "claude_md" | "memory" => Some([units("claudemd:"), p.name.clone()].concat()),
        "skill" => Some([units("skill:"), p.name.clone()].concat()),
        _ => EXACT_KEYS.iter().find(|(name, _)| units(name) == p.name).map(|(_, key)| units(key)),
    }
}

/// A part as `floor` reports it, for the JSON and the text.
struct FloorPart {
    kind: &'static str,
    name: Vec<u16>,
    chars: i64,
    cjk: i64,
    estimate: i64,
    exact: Option<i64>,
}

struct Floor {
    first: First,
    parts: Vec<FloorPart>,
    estimated: i64,
    remainder: i64,
    boundary: Option<usize>,
}

fn floor(f: &Fold, exact: &Exact) -> Result<Option<Floor>, Defer> {
    let Some(first) = f.after.first else { return Ok(None) };
    let (mut parts, mut est_sum) = (Vec::new(), 0i64);
    for p in &f.after.parts {
        let est = round_int(p.chars as f64 / CHARS_PER_TOKEN)?;
        est_sum += est;
        let exact = part_key(p).filter(|k| eq_int(exact.counted.get(k), p.chars)).and_then(|k| exact.counts.get(&k).copied());
        parts.push(FloorPart { kind: p.kind, name: p.name.clone(), chars: p.chars, cjk: p.cjk, estimate: est, exact });
    }
    let remainder = 0i64.max(first.ctx - first.cr - est_sum);
    Ok(Some(Floor { first, parts, estimated: est_sum, remainder, boundary: f.after.boundary }))
}

fn floor_py(fl: Option<&Floor>, f: &Fold, exact: &Exact) -> Py {
    let Some(fl) = fl else {
        return dict(vec![
            ("state", ps("none")),
            ("parts", Py::List(Vec::new())),
            ("measured", Py::Null),
            ("why", ps("no request has been made since the last compaction")),
        ]);
    };
    let first = fl.first;
    let comp = fl.boundary.map(|b| &f.comp[b]);
    dict(vec![
        ("state", ps("observed")),
        (
            "measured",
            dict(vec![
                ("at", popt_f(first.at)),
                ("ctx", pi(first.ctx)),
                ("cache_read", pi(first.cr)),
                ("cache_write", pi(first.cw)),
                ("input", pi(first.inp)),
            ]),
        ),
        (
            "parts",
            Py::List(
                fl.parts
                    .iter()
                    .map(|p| {
                        dict(vec![
                            ("kind", ps(p.kind)),
                            ("name", Py::Str(p.name.clone())),
                            ("chars", pi(p.chars)),
                            ("cjk", pi(p.cjk)),
                            ("estimate", pi(p.estimate)),
                            ("exact", popt_i(p.exact)),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("estimated_parts", pi(fl.estimated)),
        ("prefix", pi(first.cr)),
        ("remainder", pi(fl.remainder)),
        ("after", ps(if comp.is_some() { "compaction" } else { "session start" })),
        (
            "boundary",
            comp.map_or(Py::Null, |c| {
                dict(vec![
                    ("at", popt_f(c.at)),
                    ("pre", pi(c.pre)),
                    ("post", pi(c.post)),
                    ("trigger", Py::Str(c.trig.clone())),
                ])
            }),
        ),
        ("chars_per_token", pf(CHARS_PER_TOKEN)),
        ("exact_source", exact.source.as_deref().map_or(Py::Null, ps)),
    ])
}

/// `floors`: the measured floor after every compaction.
fn floors(f: &Fold) -> Vec<i64> {
    let mut out = Vec::new();
    for (i, comp) in f.comp.iter().enumerate() {
        if comp.at.is_none() {
            continue;
        }
        let end = f.comp.get(i + 1).map_or(f.reqs.len(), |c| c.k);
        if let Some(r) = f.reqs.get(comp.k..end.max(comp.k)).and_then(|rs| rs.iter().find(|r| r.at.is_some() && r.ctx > 0)) {
            out.push(r.ctx);
        }
    }
    out
}

/// `summary_size`: (tokens, the dict).
fn summary_size(f: &Fold, exact: &Exact) -> Result<(i64, Py), Defer> {
    if f.summaries.is_empty() {
        return Ok((
            SUMMARY_TOKENS,
            dict(vec![
                ("tokens", pi(SUMMARY_TOKENS)),
                ("how", ps("fallback")),
                ("n", pi(0)),
                ("source", ps("the floor census's measured summary (no compaction summary in this transcript yet)")),
            ]),
        ));
    }
    let med = median(&f.summaries).unwrap_or_default();
    let tokens = round_int(med as f64 / CHARS_PER_TOKEN)?;
    let mut out = Out(Vec::new());
    out.set("tokens", pi(tokens));
    out.set("how", ps("estimate"));
    out.set("n", pi(f.summaries.len() as i64));
    out.set("chars_median", pi(med));
    out.set(
        "source",
        ps(&format!(
            "median of this seat's {} compaction summaries at {} characters per token",
            f.summaries.len(),
            pyjson::py_float_repr(CHARS_PER_TOKEN)
        )),
    );
    let key = units("compact_summary");
    if let Some(&tokens) = exact.counts.get(&key).filter(|t| **t != 0) {
        let counted = exact.counted.get(&key);
        if f.summaries.iter().any(|&c| eq_int(counted, c)) {
            out.set("exact_one", dict(vec![("tokens", pi(tokens)), ("chars", counted.cloned().unwrap_or(Py::Null))]));
        }
    }
    Ok((tokens, out.py()))
}

/// `window_estimate`: the seat's automatic compactions' median size over FIRE_PCT, to the nearest 10k.
fn window_estimate(f: &Fold) -> Result<Option<i64>, Defer> {
    let pre: Vec<i64> = f.comp.iter().filter(|c| c.trig == units("auto") && c.pre > 0).map(|c| c.pre).collect();
    let Some(med) = median(&pre) else { return Ok(None) };
    Ok(Some(round_int(small(med * 100)? as f64 / FIRE_PCT as f64 / 10000.0)? * 10000))
}

// ---------------------------------------------------------------------------------------------------- the replay

/// `prep(view)`.
struct Prep<'a> {
    s: &'a [[i64; 6]],
    n: usize,
    delta: Vec<f64>,
    span: f64,
    summary: i64,
    output: i64,
}

fn prep<'a>(s: &'a [[i64; 6]], c: &[(i64, i64, i64, Vec<u16>, usize)], summary: i64) -> Result<Prep<'a>, Defer> {
    let n = s.len();
    let (mut delta, mut ci) = (vec![0.0f64; n], 0usize);
    for i in 1..n {
        while ci < c.len() && c[ci].4 < i {
            ci += 1;
        }
        delta[i] = if ci < c.len() && c[ci].4 == i { 0.0 } else { (s[i][1] - s[i - 1][1]) as f64 };
    }
    let span = if n > 0 { py_max((s[n - 1][0] - s[0][0]) as f64 / 86400.0, 1.0 / 1440.0) } else { 1.0 };
    Ok(Prep { s, n, delta, span, summary, output: sum_small(s.iter().map(|x| x[5]))? })
}

fn w_min(r: i64, f: i64) -> i64 {
    (((f * 100) as f64 / r as f64 / 10000.0).trunc() as i64 + 1) * 10000
}

/// `simulate`'s answer.
struct Sim {
    raw: f64,
    pr: f64,
    n: i64,
    fire: f64,
    w: i64,
    clamped: bool,
    share: Option<f64>,
    mean: f64,
    per_output: Option<f64>,
    overflow: i64,
    pack_median: Option<i64>,
}

/// `simulate(p, w, r, f, g, distill=ratio)`: the history replayed at window `w`, with the distill reset when `ratio` is given
/// (`chain` false, its `g` the same `g`).
/// A reset to an empty context (a distill pack of nothing where the summary outweighs the floor) divides by zero in Python's
/// share; that replay defers.
fn simulate(p: &Prep, w: i64, r: i64, f: i64, g: i64, distill: Option<f64>) -> Result<Sim, Defer> {
    let asked = w;
    let w = w.max(w_min(r, f));
    let fire = (w * r) as f64 / 100.0;
    let summ = p.summary;
    let (mut ctx, mut raw, mut pr, mut n, mut share) = (f as f64, 0.0f64, 0.0f64, 0i64, 0.0f64);
    let (mut base, mut overflow, mut packs) = (f as f64, 0i64, Vec::new());
    for &d in &p.delta {
        ctx = py_max(ctx + d, f as f64 * 0.6);
        let mut write = py_max(d, 0.0);
        if ctx >= fire {
            n += 1;
            let mut next = None;
            let mut carry = 0.0;
            if let Some(ratio) = distill {
                carry = ratio * py_max(ctx - base, 0.0) + 0.0;
                let nxt = py_max((f - summ) as f64, 0.0) + carry;
                if nxt >= fire {
                    overflow += 1;
                } else {
                    next = Some(nxt);
                }
            }
            let gg;
            match next {
                None => {
                    raw += ctx + summ as f64;
                    pr += ctx * PRICE_CACHE_READ + (summ * PRICE_OUTPUT) as f64;
                    ctx = f as f64;
                    gg = g;
                }
                Some(nxt) => {
                    packs.push(carry);
                    ctx = nxt;
                    gg = g;
                }
            }
            base = ctx;
            write = ctx;
            raw += gg as f64 * ctx;
            pr += gg as f64 * ctx * PRICE_CACHE_READ;
        }
        raw += ctx;
        pr += (ctx - write) * PRICE_CACHE_READ + write * PRICE_CACHE_WRITE;
        if ctx == 0.0 {
            return Err("cli.run.loop.zero_context");
        }
        share += summ as f64 / ctx;
    }
    let packs: Vec<i64> = packs.iter().map(|x| x.trunc() as i64).collect();
    let nn = p.n as f64;
    Ok(Sim {
        raw,
        pr,
        n,
        fire,
        w,
        clamped: w != asked,
        share: if n > 0 && p.n > 0 { Some(share / nn) } else { None },
        mean: raw / nn,
        per_output: if p.output != 0 { Some(raw / p.output as f64) } else { None },
        overflow,
        pack_median: median(&packs),
    })
}

impl Sim {
    fn py(&self) -> Py {
        dict(vec![
            ("out", Py::Null),
            ("raw", pf(self.raw)),
            ("pr", pf(self.pr)),
            ("n", pi(self.n)),
            ("fire", pf(self.fire)),
            ("W", pi(self.w)),
            ("clamped", Py::Bool(self.clamped)),
            ("share", self.share.map_or(pi(0), pf)),
            ("mean", pf(self.mean)),
            ("per_output", popt_f(self.per_output)),
            ("overflow", pi(self.overflow)),
            ("pack_median", popt_i(self.pack_median)),
        ])
    }
}

/// `actual(p)`: what ran.
struct Actual {
    raw: i64,
    pr: f64,
    n: usize,
}

/// A sum of ints, deferred past 2**53 (see [`BIG`]).
fn sum_small(mut xs: impl Iterator<Item = i64>) -> Result<i64, Defer> {
    xs.try_fold(0i64, |acc, x| acc.checked_add(x).ok_or("cli.run.loop.big_int").and_then(small))
}

fn actual(p: &Prep, comps: usize) -> Result<Actual, Defer> {
    let raw = sum_small(p.s.iter().map(|s| s[1]))?;
    let pr = py_fsum(p.s.iter().map(|s| s[2] as f64 * PRICE_CACHE_READ + s[3] as f64 * PRICE_CACHE_WRITE + s[4] as f64));
    Ok(Actual { raw, pr, n: comps })
}

/// `knobs(view, asked)`: each asked value clamped to its range and step, else the seat's own window and median floor.
fn knobs(window: Option<i64>, floor_median: Option<i64>, asked: &HashMap<String, String>) -> Result<[i64; 5], Defer> {
    let mut out = DEFAULTS;
    if let Some(w) = window.filter(|w| *w != 0) {
        out[0] = w;
    }
    if let Some(fm) = floor_median.filter(|f| *f != 0) {
        out[1] = round_int(fm as f64 / 1000.0)? * 1000;
    }
    for (at, &(key, lo, hi, step)) in KNOBS.iter().enumerate() {
        let value = match asked.get(key).filter(|v| !v.is_empty()) {
            Some(text) => py_float(text)?.unwrap_or(out[at] as f64),
            None => out[at] as f64,
        };
        let r = (value / step as f64).round_ties_even();
        if !r.is_finite() {
            return Err("cli.run.loop.knob");
        }
        out[at] = if r >= 1e15 {
            hi
        } else if r <= -1e15 {
            lo
        } else {
            (r as i64).saturating_mul(step).clamp(lo, hi)
        };
    }
    Ok(out)
}

/// Python's `float(text)`: `Ok(None)` where it raises ValueError; an underscore or a non-ASCII spelling defers.
fn py_float(text: &str) -> Result<Option<f64>, Defer> {
    if !text.is_ascii() || text.contains('_') {
        return Err("cli.run.loop.knob");
    }
    let t = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b' || ('\x1c'..='\x1f').contains(&c));
    Ok(t.parse::<f64>().ok())
}

struct Replay {
    k: [i64; 5],
    span: f64,
    actual: Actual,
    at_1m: Sim,
    at_knobs: Sim,
    best: Option<(i64, Sim)>,
    distill: Sim,
    output: i64,
    n: usize,
}

fn replay(se: &Series, summary: i64, window: Option<i64>, floor_median: Option<i64>, asked: &HashMap<String, String>) -> Result<Replay, Defer> {
    let k = knobs(window, floor_median, asked)?;
    let p = prep(&se.s, &se.c, summary)?;
    let cur = simulate(&p, k[0], FIRE_PCT, k[1], k[2], None)?;
    let mut best: Option<(i64, Sim)> = None;
    for w in (160000..=1000000).step_by(10000) {
        let s = simulate(&p, w, FIRE_PCT, k[1], k[2], None)?;
        if !s.clamped && s.n as f64 / p.span <= k[3] as f64 && best.as_ref().is_none_or(|(_, b)| s.pr < b.pr) {
            best = Some((w, s));
        }
    }
    Ok(Replay {
        k,
        span: p.span,
        actual: actual(&p, se.c.len())?,
        at_1m: simulate(&p, 1000000, 76, k[1], k[2], None)?,
        at_knobs: cur,
        best,
        distill: simulate(&p, k[0], FIRE_PCT, k[1], k[2], Some(k[4] as f64 / 100.0))?,
        output: p.output,
        n: p.n,
    })
}

impl Replay {
    fn py(&self) -> Py {
        let a = &self.actual;
        let nn = self.n as f64;
        dict(vec![
            ("knobs", Py::Dict(KNOBS.iter().zip(self.k).map(|((key, ..), v)| (units(key), pi(v))).collect())),
            ("span_days", pf(self.span)),
            (
                "actual",
                dict(vec![
                    ("raw", pi(a.raw)),
                    ("pr", pf(a.pr)),
                    ("n", pi(a.n as i64)),
                    ("mean", pf(a.raw as f64 / nn)),
                    ("fire", Py::Null),
                    ("share", Py::Null),
                    ("per_output", if self.output != 0 { pf(a.raw as f64 / self.output as f64) } else { Py::Null }),
                ]),
            ),
            ("at_1m", self.at_1m.py()),
            ("at_knobs", self.at_knobs.py()),
            ("best", self.best.as_ref().map_or(Py::Null, |(w, s)| dict(vec![("W", pi(*w)), ("sim", s.py())]))),
            ("distill", self.distill.py()),
        ])
    }
}

// ---------------------------------------------------------------------------------------------------- the model

fn facts() -> Out {
    Out(vec![
        (units("fire_pct"), pi(FIRE_PCT)),
        (units("fire_pct_range"), Py::List(vec![pi(FIRE_PCT_RANGE.0), pi(FIRE_PCT_RANGE.1)])),
        (
            units("price"),
            dict(vec![
                ("cache_read", pf(PRICE_CACHE_READ)),
                ("cache_write", pf(PRICE_CACHE_WRITE)),
                ("output", pi(PRICE_OUTPUT)),
            ]),
        ),
        (units("summary_tokens"), pi(SUMMARY_TOKENS)),
        (units("reground_reads"), pi(REGROUND_READS)),
        (units("slip_calls"), pi(SLIP_CALLS)),
        (units("chars_per_token"), pf(CHARS_PER_TOKEN)),
    ])
}

/// `budgets(setting)`: (setting, limit, what, unit), the settings first, then the fixed caps.
/// One injector budget row: (setting, value, what, unit).
type Budget = (Option<&'static str>, i64, &'static str, &'static str);

fn budgets(mount: &LoopEstate) -> Result<Vec<Budget>, Defer> {
    let mut out = Vec::new();
    for &(key, _default, what, unit, lo, hi) in BUDGETS {
        out.push((Some(key), int_setting(mount, key, lo, hi)?, what, unit));
    }
    out.extend(CAPS.iter().map(|&(limit, what)| (None, limit, what, "B")));
    Ok(out)
}

fn opt_str(s: Option<&str>) -> Py {
    s.map_or(Py::Null, ps)
}

/// What `view` read, kept for the text and the replay beside the JSON.
struct Observed {
    series: Series,
    summary_tokens: i64,
    floor: Option<Floor>,
    floor_median: Option<i64>,
    window: Option<i64>,
}

struct View {
    py: Out,
    state: &'static str,
    seat: Option<String>,
    session: Option<String>,
    why: String,
    budgets: Vec<(Option<&'static str>, i64, &'static str, &'static str)>,
    observed: Option<Observed>,
}

/// `view(folds, path, ...)`: the Loop's model for one transcript.
#[allow(clippy::too_many_arguments)]
fn view(
    lm: &Arc<LoopMount>,
    mount: &LoopEstate,
    path: Option<&str>,
    fleet_home: &str,
    seat: Option<&str>,
    session: Option<&str>,
    why: &str,
    wall_s: f64,
) -> Result<View, Defer> {
    let budgets = budgets(mount)?;
    let budgets_py = Py::List(
        budgets
            .iter()
            .map(|&(key, limit, what, unit)| {
                dict(vec![("setting", opt_str(key)), ("limit", pi(limit)), ("what", ps(what)), ("unit", ps(unit))])
            })
            .collect(),
    );
    let mut out = Out(vec![
        (units("state"), ps("none")),
        (units("seat"), opt_str(seat)),
        (units("session"), opt_str(session)),
        (units("transcript"), opt_str(path)),
        (units("why"), ps(why)),
        (units("facts"), facts().py()),
        (units("budgets"), budgets_py),
        (units("S"), Py::List(Vec::new())),
        (units("C"), Py::List(Vec::new())),
    ]);
    let mut v = View {
        py: Out(Vec::new()),
        state: "none",
        seat: seat.map(String::from),
        session: session.map(String::from),
        why: why.to_string(),
        budgets,
        observed: None,
    };
    let Some(path) = path else {
        if v.why.is_empty() {
            v.why = "no transcript".into();
        }
        out.set("why", ps(&v.why));
        v.py = out;
        return Ok(v);
    };
    let started = Instant::now();
    let cap = int_setting(mount, "loop.cache_max", 1, 200)? as usize;
    let home = units(&user_home()?);
    let slot = match lm.read_within(Path::new(path), wall_s, cap, home) {
        Within::Ready(slot) => slot,
        Within::Folding(done, end) => {
            v.state = "folding";
            v.why = format!(
                "reading the transcript for the first time: {} of {} MB so far; it goes on behind this answer, ask again \
                 (loop.read_wall_s)",
                done >> 20,
                end >> 20
            );
            out.set("state", ps("folding"));
            out.set("why", ps(&v.why));
            v.py = out;
            return Ok(v);
        }
        Within::Failed(FoldErr::Os) => {
            v.why = "the transcript did not read: OSError".into();
            out.set("why", ps(&v.why));
            v.py = out;
            return Ok(v);
        }
        Within::Failed(FoldErr::Defer(d)) => return Err(d),
    };
    let held = relock(&slot.fold);
    let Some(f) = held.as_ref() else { return Err("cli.run.loop.fold") };
    let se = series(f)?;
    out.set("t0", popt_i(se.t0));
    out.set("S", Py::List(se.s.iter().map(|r| Py::List(r.iter().map(|&x| pi(x)).collect())).collect()));
    out.set(
        "C",
        Py::List(
            se.c.iter()
                .map(|(t, pre, post, trig, k)| {
                    Py::List(vec![pi(*t), pi(*pre), pi(*post), Py::Str(trig.clone()), pi(*k as i64)])
                })
                .collect(),
        ),
    );
    let read_s = format!("{:.3}", started.elapsed().as_secs_f64()).parse::<f64>().unwrap_or(0.0);
    out.set("read_s", pf(read_s));
    out.set("bytes", pi(f.offset as i64));
    out.set("cwd", f.cwd.clone().map_or(Py::Null, Py::Str));
    if se.s.is_empty() {
        v.why = "this session has made no request yet".into();
        out.set("why", ps(&v.why));
        v.py = out;
        return Ok(v);
    }
    let exact = exact_index(fleet_home)?;
    let fl = floors(f);
    let (summary_tokens, summary) = summary_size(f, &exact)?;
    let mut facts = facts();
    facts.set("summary_tokens", pi(summary_tokens));
    facts.set("summary", summary);
    out.set("facts", facts.py());
    let floor = floor(f, &exact)?;
    let floor_median = median(&fl);
    let window = window_estimate(f)?;
    let ctx_now = se.s[se.s.len() - 1][1];
    let mut turns = Vec::new();
    for u in f.ups.iter().rev().take(12) {
        let bytes = text_of(&u.text)?.len();
        let tail = match u.command.iter().rposition(|&c| c == u16::from(b'/')) {
            Some(at) => &u.command[at + 1..],
            None => &u.command[..],
        };
        turns.push(dict(vec![
            ("ts", u.ts.clone()),
            ("bytes", pi(bytes as i64)),
            ("text", Py::Str(u.text.clone())),
            ("command", Py::Str(cp_prefix(tail, 120))),
        ]));
    }
    out.set("state", ps("observed"));
    out.set("floor", floor_py(floor.as_ref(), f, &exact));
    out.set("floors", Py::List(fl[fl.len().saturating_sub(12)..].iter().map(|&x| pi(x)).collect()));
    out.set("floor_median", popt_i(floor_median));
    out.set("window_estimate", popt_i(window));
    out.set("ctx_now", pi(ctx_now));
    out.set("why", ps(""));
    out.set("turns", Py::List(turns));
    v.state = "observed";
    v.why = String::new();
    v.py = out;
    v.observed = Some(Observed { series: se, summary_tokens, floor, floor_median, window });
    Ok(v)
}

/// `summary_lines(v, rep)`: the model as `fleet loop` prints it.
fn summary_lines(v: &View, rep: Option<&Replay>) -> Result<Vec<String>, Defer> {
    let named = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
    let Some(o) = v.observed.as_ref() else {
        let who = named(&v.seat).or(named(&v.session)).unwrap_or_else(|| "loop".into());
        return Ok(vec![format!("{who}: {}", v.why)]);
    };
    let s = &o.series.s;
    let span = (s[s.len() - 1][0] - s[0][0]) as f64 / 86400.0;
    let mut lines = vec![format!(
        "{} session {}: {} requests, {} compactions over {:.1} days; context now {} tokens; median floor {}; window {}",
        named(&v.seat).unwrap_or_else(|| "-".into()),
        named(&v.session).unwrap_or_else(|| "-".into()),
        s.len(),
        o.series.c.len(),
        span,
        s[s.len() - 1][1],
        o.floor_median.map_or("UNKNOWN".into(), |m| m.to_string()),
        match o.window {
            Some(w) if w != 0 => format!("{w} (ESTIMATE from its compactions)"),
            _ => "UNKNOWN".into(),
        }
    )];
    if let Some(f) = o.floor.as_ref() {
        lines.push(format!(
            "floor: {} tokens MEASURED after {}; cached prefix {} MEASURED; everything else {} ESTIMATE",
            f.first.ctx,
            if f.boundary.is_some() { "compaction" } else { "session start" },
            f.first.cr,
            f.remainder
        ));
        let mut parts: Vec<&FloorPart> = f.parts.iter().collect();
        parts.sort_by_key(|p| -p.estimate);
        for p in parts {
            let exact = p.exact.map_or(String::new(), |e| format!(" (exact {e})"));
            lines.push(format!("  {:<9} {:>7}  {}{exact}", p.kind, p.estimate, text_of(&p.name)?));
        }
    }
    if let Some(rep) = rep {
        let k = rep.k;
        let rows: [(String, String, f64, i64); 3] = [
            ("ran".into(), rep.actual.raw.to_string(), rep.actual.pr, rep.actual.n as i64),
            ("at 1M".into(), trunc(rep.at_1m.raw)?.to_string(), rep.at_1m.pr, rep.at_1m.n),
            (format!("at W={} F={} G={}", k[0], k[1], k[2]), trunc(rep.at_knobs.raw)?.to_string(), rep.at_knobs.pr, rep.at_knobs.n),
        ];
        for (label, raw, pr, n) in rows {
            lines.push(format!(
                "replay {label}: {raw} tokens re-sent, {pr:.0} priced units, {:.1} compactions/day",
                n as f64 / rep.span
            ));
        }
        lines.push(format!(
            "best window under {} compactions/day: {}",
            k[3],
            rep.best.as_ref().map_or("none under 1M".into(), |(w, _)| w.to_string())
        ));
        let (d, c) = (&rep.distill, &rep.at_knobs);
        if let (Some(dp), Some(cp)) = (d.per_output.filter(|x| *x != 0.0), c.per_output.filter(|x| *x != 0.0)) {
            lines.push(format!(
                "replay distill at the same trigger, pack D={}% of each window's growth: {dp:.0} input tokens per output \
                 token against {cp:.0} compacting ({:+.1}%), {} resets could not distill",
                k[4],
                100.0 * (dp / cp - 1.0),
                d.overflow
            ));
        }
    }
    for &(key, limit, what, unit) in &v.budgets {
        let set = key.map_or(String::new(), |k| format!(" (setting {k})"));
        lines.push(format!("budget {what}: {limit} {unit}{set}"));
    }
    Ok(lines)
}

/// A roster row's cwd as `str(cwd or "")` reads it.
fn chat_str(v: Option<&JsonValue>) -> Result<Option<Py>, Defer> {
    Ok(match v {
        None | Some(JsonValue::Null) | Some(JsonValue::Bool(false)) => None,
        Some(JsonValue::Number(n)) if n.as_f64() == Some(0.0) => None,
        Some(JsonValue::Array(a)) if a.is_empty() => None,
        Some(JsonValue::Object(o)) if o.is_empty() => None,
        Some(JsonValue::String(s)) => Some(ps(s)),
        Some(_) => return Err("cli.run.loop.str"),
    })
}

/// `Loop.seats()`: (seat, session, cwd) for every roster seat, sorted by name.
/// One roster seat: (seat, session, cwd).
type SeatRow = (String, Option<String>, Option<Py>);

fn seats(mount: &LoopEstate) -> Result<Vec<SeatRow>, Defer> {
    let chat_dir = mount.chat_dir.as_ref().ok_or("cli.run.loop.chat_dir")?;
    let store = fleetd_chat::ChatStore::new(chat_dir.clone(), mount.state_root.clone());
    let (rows, _failed) = fleetd_chat::roster::roster_checked_shared(&store);
    let mut names: Vec<&String> = rows.keys().collect();
    names.sort();
    let mut out = Vec::new();
    for seat in names {
        let Some(row) = rows.get(seat).and_then(JsonValue::as_object) else { continue };
        let session = match row.get("session") {
            Some(JsonValue::String(s)) => Some(s.clone()),
            None | Some(JsonValue::Null) => None,
            Some(_) => return Err("cli.run.loop.roster"),
        };
        out.push((seat.clone(), session, chat_str(row.get("cwd"))?));
    }
    Ok(out)
}

fn refuse(why: String) -> Answer {
    Answer { lines: Vec::new(), notes: vec![why], rc: 2 }
}

/// `fleet loop ARGS` (ops.py `loop_verb` -> contextloop.py `serve`): `args` the words after the verb.
pub fn answer(mount: &LoopEstate, args: &[String]) -> Answer {
    if asks_help(args) {
        return Answer { lines: USAGE.split('\n').map(String::from).collect(), notes: Vec::new(), rc: 0 };
    }
    match serve(mount, args) {
        Ok(a) => a,
        Err(why) => refuse(format!(
            "fleet loop: not served in fleet 0.1 yet ({why})"
        )),
    }
}

fn serve(mount: &LoopEstate, args: &[String]) -> Result<Answer, Defer> {
    let first = USAGE.split('\n').next().unwrap_or_default();
    let (mut asked, mut seat, mut as_json, mut i) = (HashMap::new(), None::<String>, false, 0);
    while i < args.len() {
        let a = &args[i];
        if VALUED.contains(&a.as_str()) {
            let Some(value) = args.get(i + 1) else { return Ok(refuse(format!("fleet loop: {a} needs a value"))) };
            asked.insert(a[2..].to_string(), value.clone());
            i += 2;
            continue;
        }
        if a == "--json" {
            as_json = true;
        } else if a.starts_with('-') {
            return Ok(refuse(format!("fleet loop: unknown flag {a} ({first})")));
        } else if seat.is_none() {
            seat = Some(a.clone());
        } else {
            return Ok(refuse(format!("fleet loop: one seat at a time ({first})")));
        }
        i += 1;
    }
    let asked_session = asked.get("session").filter(|s| !s.is_empty()).cloned();
    if seat.is_none() && asked_session.is_none() {
        let rows = seats(mount)?;
        if as_json {
            let rows = rows
                .iter()
                .map(|(s, sid, _)| dict(vec![("seat", ps(s)), ("session", opt_str(sid.as_deref()))]))
                .collect();
            return Ok(Answer { lines: vec![pyjson::dumps_default(&dict(vec![("seats", Py::List(rows))]), true)], notes: Vec::new(), rc: 0 });
        }
        let lines = rows.iter().map(|(s, sid, _)| format!("{s} {}", sid.as_deref().filter(|x| !x.is_empty()).unwrap_or("-"))).collect();
        return Ok(Answer { lines, notes: Vec::new(), rc: 0 });
    }
    let wall_s = number_setting(mount, "loop.read_wall_s", 1.0, 25.0)?;
    let fleet_global = &mount.fleet_global;
    let fleet_home = utf8(fleet_global.parent().ok_or("cli.run.loop.fleet_home")?)?;
    let lm = mount.arm_mount(|_| LoopMount::new());
    let seat_s = seat.as_deref().filter(|s| !s.is_empty());
    let rows = if seat_s.is_some() { seats(mount)? } else { Vec::new() };
    let row = seat_s.and_then(|s| rows.iter().find(|r| r.0 == s));
    let v = if seat_s.is_some() && row.is_none() && asked_session.is_none() {
        let why = format!("no roster seat is named {}", seat.as_deref().unwrap_or_default());
        view(&lm, mount, None, &fleet_home, seat.as_deref(), None, &why, wall_s)?
    } else {
        let session = asked_session.or_else(|| row.and_then(|r| r.1.clone()));
        let homes = claude_homes(&words_setting(mount, "seatconfig.claude_homes")?, &fleet_home, fleet_global, &user_home()?)?;
        let dirs = transcript_dirs(&homes, &seat_roots(fleet_global)?);
        let (path, why) = locate(session.as_deref(), row.and_then(|r| r.2.as_ref()), &dirs)?;
        view(&lm, mount, path.as_deref(), &fleet_home, seat.as_deref(), session.as_deref(), &why, wall_s)?
    };
    let rep = match v.observed.as_ref() {
        Some(o) => Some(replay(&o.series, o.summary_tokens, o.window, o.floor_median, &asked)?),
        None => None,
    };
    let rc = match v.state {
        "observed" => 0,
        "folding" => 3,
        _ => 1,
    };
    if as_json {
        let mut out = Out(v.py.0.clone());
        out.set("replay", rep.as_ref().map_or(Py::Null, Replay::py));
        return Ok(Answer { lines: vec![pyjson::dumps_default(&out.py(), true)], notes: Vec::new(), rc });
    }
    Ok(Answer { lines: summary_lines(&v, rep.as_ref())?, notes: Vec::new(), rc })
}

// ---------------------------------------------------------------------------------------------------- Python's values

#[derive(Clone, Debug, PartialEq)]
enum Py {
    Null,
    Bool(bool),
    Int(String),
    Float(f64),
    Str(Vec<u16>),
    List(Vec<Py>),
    Dict(Vec<(Vec<u16>, Py)>),
}

mod pyjson {
    use super::Py;
    use fleetd_infra::pyjson::{self as infra, PyJson};

    fn from(v: PyJson) -> Py {
        match v {
            PyJson::Null => Py::Null,
            PyJson::Bool(b) => Py::Bool(b),
            PyJson::Int(d) => Py::Int(d),
            PyJson::Float(f) => Py::Float(f),
            PyJson::Str(s) => Py::Str(s.encode_utf16().collect()),
            PyJson::Array(items) => Py::List(items.into_iter().map(from).collect()),
            PyJson::Object(pairs) => Py::Dict(pairs.into_iter().map(|(k, v)| (k.encode_utf16().collect(), from(v))).collect()),
        }
    }

    fn to(v: &Py) -> PyJson {
        match v {
            Py::Null => PyJson::Null,
            Py::Bool(b) => PyJson::Bool(*b),
            Py::Int(d) => PyJson::Int(d.clone()),
            Py::Float(f) => PyJson::Float(*f),
            Py::Str(s) => PyJson::Str(String::from_utf16_lossy(s)),
            Py::List(items) => PyJson::Array(items.iter().map(to).collect()),
            Py::Dict(pairs) => PyJson::Object(pairs.iter().map(|(k, v)| (String::from_utf16_lossy(k), to(v))).collect()),
        }
    }

    /// Python's `repr(float)`.
    pub(super) fn py_float_repr(f: f64) -> String {
        infra::float_repr(f)
    }

    /// `json.loads(text)`; Err where Python raises.
    pub(super) fn loads(text: &str) -> Result<Py, String> {
        infra::loads(text).map(from).ok_or_else(|| "not one JSON document".to_owned())
    }

    /// `json.dumps(value)` with Python's default separators, `ensure_ascii` as asked.
    pub(super) fn dumps_default(value: &Py, ensure_ascii: bool) -> String {
        let v = to(value);
        if ensure_ascii {
            infra::dumps_spaced(&v)
        } else {
            infra::dumps_spaced_utf8(&v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_formats_round_as_python_percent_formats_do() {
        // python3.14: '%.0f|%.1f|%+.1f|%d' % (x, x, x, x)
        let cases: &[(f64, &str, &str, &str, i64)] = &[
            (0.5, "0", "0.5", "+0.5", 0),
            (1.5, "2", "1.5", "+1.5", 1),
            (2.5, "2", "2.5", "+2.5", 2),
            (0.25, "0", "0.2", "+0.2", 0),
            (0.35, "0", "0.3", "+0.3", 0),
            (0.05, "0", "0.1", "+0.1", 0),
            (-0.0, "-0", "-0.0", "-0.0", 0),
            (-0.04, "-0", "-0.0", "-0.0", 0),
            (1e17, "100000000000000000", "100000000000000000.0", "+100000000000000000.0", 100000000000000000),
            (123456.789, "123457", "123456.8", "+123456.8", 123456),
            (0.125, "0", "0.1", "+0.1", 0),
            (2.675, "3", "2.7", "+2.7", 2),
            (-2.5, "-2", "-2.5", "-2.5", -2),
            (99.95, "100", "100.0", "+100.0", 99),
            (0.0, "0", "0.0", "+0.0", 0),
        ];
        for &(x, f0, f1, p1, d) in cases {
            assert_eq!((format!("{x:.0}"), format!("{x:.1}"), format!("{x:+.1}"), trunc(x).unwrap()), (f0.into(), f1.into(), p1.into(), d), "{x}");
        }
        assert_eq!(round_int(0.5).unwrap(), 0);
        assert_eq!(round_int(1.5).unwrap(), 2);
        assert_eq!(round_int(-2.5).unwrap(), -2);
        assert_eq!(format!("{:.3}", 0.0005_f64).parse::<f64>().unwrap(), 0.001);
    }

    #[test]
    fn float_sum_is_cpythons_compensated_sum() {
        let xs = [323832.76483316236,150849.17392450193,650934.4730398537,72436.28666754276,535882.0043066893,365688.91691258556,57998.92477470681,507435.73318942025,37495.65844198488,433645.68366238585,69855.42357461894,90713.01334386505,424519.18914251396,826852.124672038,123801.96114964559,223238.96460701452,627433.2224055893,947708.9424570056,577102.9486174986,396680.47465078015,976255.1055929201,46582.680617756276,858468.4590486796,289609.28633167624,144255.08335743754,117792.23807836836,308481.8241019344,816126.3591200314,180726.37992393746,581600.1636624662,638913.4689261841,372397.5427257312,547744.4657095579,62788.974973323144,59601.16996623266,205958.71281932655,680399.9731817859,427592.3056694029,314147.1703767915,585561.8635076387,453184.37637077534,299766.99686368235,794379.4815224912,698994.4337295713,244096.5107221529,574423.710258671,525196.5038114515,875137.4955734289,729445.2894392177,287937.76489018655,1e16,1.0,-1e16,3.3];
        assert_eq!(py_fsum(xs), 21141675.975246213);
        assert_eq!(py_fsum([0.1, 0.2, 0.3]), 0.6);
        assert_eq!(py_fsum(std::iter::empty()), 0.0);
    }

    #[test]
    fn knobs_clamp_as_pythons_unbounded_ints_do() {
        let ask = |w: &str| knobs(None, None, &HashMap::from([("W".to_string(), w.to_string())])).map(|k| k[0]);
        assert_eq!(ask("9.5e18"), Ok(1000000));
        assert_eq!(ask("-9.5e18"), Ok(120000));
        assert_eq!(ask("1e300"), Ok(1000000));
        assert_eq!(ask("-1e300"), Ok(120000));
        assert_eq!(ask("455000"), Ok(460000));
        assert_eq!(ask("abc"), Ok(400000));
        assert!(ask("nan").is_err() && ask("inf").is_err() && ask("1_0").is_err());
    }

    #[test]
    fn a_reset_to_an_empty_context_defers_and_big_ints_defer() {
        let s = [[0, 30000, 0, 30000, 0, 10], [60, 70000, 0, 70000, 0, 10], [120, 90000, 0, 90000, 0, 10]];
        let p = prep(&s, &[], 50000).unwrap();
        assert!(simulate(&p, 120000, FIRE_PCT, 40000, 0, Some(0.0)).is_err());
        assert!(simulate(&p, 120000, FIRE_PCT, 40000, 0, None).is_ok());
        assert_eq!(median(&[i64::MAX - 1, i64::MAX - 3]), Some(i64::MAX - 2));
        assert!(int_of(Some(&Py::Int("9007199254740993".into()))).is_err());
        assert_eq!(int_of(Some(&Py::Int("9007199254740992".into()))), Ok(1 << 53));
    }

    #[test]
    fn timestamps_read_as_fromisoformat_reads_them() {
        let at = |s: &str| epoch(Some(&ps(s)));
        assert_eq!(at("2026-11-08T00:00:01Z"), Ok(Some(1794096001.0)));
        assert_eq!(at("2026-11-08T00:00:01.123456789Z"), Ok(Some(1794096001.123456)));
        assert_eq!(at("2026-11-08T00:00:01.5+05:30"), Ok(Some(1794076201.5)));
        assert_eq!(at("2026-11-08"), Ok(Some(1794096000.0)));
        assert_eq!(at("2026-11-08T00:00"), Ok(Some(1794096000.0)));
        assert_eq!(at("2026-11-08 10:11:12.1"), Ok(Some(1794132672.1)));
        assert_eq!(at("2026-11-08T00:00:01.123-0130"), Ok(Some(1794101401.123)));
        assert_eq!(at("2026-02-30T00:00:00Z"), Ok(None));
        assert_eq!(at("2026-11-08T25:00:00Z"), Ok(None));
        assert_eq!(at(""), Ok(None));
        assert_eq!(epoch(Some(&pi(5))), Ok(None));
        assert!(at("20261108T000000").is_err());
        assert!(at("yesterday").is_err());
    }

    #[test]
    fn glob_pieces_match_pythons() {
        assert!(!truthy(Some(&Py::Int("-0".into()))) && truthy(Some(&Py::Int("10".into()))) && !truthy(Some(&Py::Float(-0.0))));
        assert_eq!(split("/a/b/c"), ("/a/b".into(), "c".into()));
        assert_eq!(split("/a"), ("/".into(), "a".into()));
        assert_eq!(split("/a/b/"), ("/a/b".into(), "".into()));
        assert_eq!(pjoin("/a", "b"), "/a/b");
        assert_eq!(pjoin("/a/", "b"), "/a/b");
        let dir = std::env::temp_dir().join(format!("cli-loop-glob-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["one/home", "two/home", ".hidden/home", "three"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let base = dir.to_str().unwrap();
        let mut got = glob(&format!("{base}/*/home")).unwrap();
        got.sort();
        assert_eq!(got, vec![format!("{base}/one/home"), format!("{base}/two/home")]);
        assert!(glob("relative/*").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_fold_measures_the_floor_and_seals_it() {
        let mut f = Fold::new((0, 0, 0, (0, 0), (0, 0)));
        let lines = [
            r#"{"type":"system","subtype":"compact_boundary","timestamp":"2026-11-08T00:00:00Z","compactMetadata":{"preTokens":740000,"postTokens":9000,"trigger":"auto"}}"#,
            r#"{"type":"attachment","attachment":{"type":"instructions","files":[{"path":"/x/CLAUDE.md","content":"abcdefghij"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-08T00:00:01Z","message":{"id":"m1","role":"assistant","usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":7}}}"#,
            r#"{"type":"attachment","attachment":{"type":"instructions","files":[{"path":"/x/LATE.md","content":"zz"}]}}"#,
            r#"not json "usage" "role":"assistant""#,
        ];
        for l in lines {
            consume(&mut f, format!("{l}\n").as_bytes(), &units("/home/u")).unwrap();
        }
        assert_eq!(f.reqs.len(), 1);
        assert_eq!(f.comp.len(), 1);
        assert_eq!(f.after.parts.len(), 1);
        let fl = floor(&f, &Exact::default()).unwrap().unwrap();
        assert_eq!((fl.first.ctx, fl.estimated, fl.remainder), (125, 4, 21));
        assert_eq!(floors(&f), vec![125]);
        assert_eq!(window_estimate(&f).unwrap(), Some(1000000));
        let bad = format!("{}\n", r#"[{"role":"assistant","usage":1}]"#);
        assert!(consume(&mut f, bad.as_bytes(), &units("/home/u")).is_err());
    }

    #[test]
    fn timed_out_fold_releases_runner_and_evicts_slot_past_cap() {
        let dir = std::env::temp_dir().join(format!("cli-loop-runner-leak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let line = concat!(
            r#"{"type":"assistant","timestamp":"2026-11-08T00:00:01Z","message":{"id":"m1","role":"assistant","#,
            r#""usage":{"input_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":7}}}"#,
            "\n"
        );
        let t1 = dir.join("one.jsonl");
        let t2 = dir.join("two.jsonl");
        fs::write(&t1, line).unwrap();
        fs::write(&t2, line).unwrap();

        let mount = Arc::new(LoopMount::new());
        let slot1 = mount.slot(&t1, 1);
        let hold = relock(&slot1.fold);
        assert!(matches!(mount.read_within(&t1, 0.0, 1, units("/home/u")), Within::Folding(_, _)));
        assert_eq!(mount.census_counts().0, 1);

        let runner = Arc::clone(relock(&mount.runners).get(&t1).expect("in-flight runner"));
        let weak_runner = Arc::downgrade(&runner);
        drop(hold);
        drop(slot1);

        {
            let mut done = relock(&runner.done);
            while done.is_none() {
                done = runner.cv.wait(done).unwrap_or_else(|e| e.into_inner());
            }
        }
        drop(runner);
        assert_eq!(mount.census_counts().0, 0);
        while weak_runner.strong_count() > 0 {
            std::thread::yield_now();
        }

        let slot2 = match mount.read_within(&t2, 10.0, 1, units("/home/u")) {
            Within::Ready(slot) => slot,
            Within::Folding(_, _) => panic!("expected t2 fold to finish"),
            Within::Failed(_) => panic!("expected t2 fold to succeed"),
        };
        drop(slot2);
        let held: Vec<PathBuf> = relock(&mount.slots).iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(held, vec![t2]);
        assert_eq!(mount.census_counts().0, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_guard_drop_clears_runners_and_wakes_waiter_on_panic() {
        let mount = Arc::new(LoopMount::new());
        let path = PathBuf::from("/nonexistent/panic-transcript.jsonl");
        let runner = Arc::new(Runner::default());
        relock(&mount.runners).insert(path.clone(), Arc::clone(&runner));
        assert_eq!(mount.census_counts().0, 1);

        let guard = RunnerGuard { mount: Arc::clone(&mount), path, runner: Some(Arc::clone(&runner)) };
        drop(guard);

        assert_eq!(mount.census_counts().0, 0);
        assert!(matches!(*relock(&runner.done), Some(Err(FoldErr::Defer("cli.run.loop.panic")))));
    }
}
