
use crate::codemode::{self, Knobs};
use crate::helperresults;
use crate::settings::Settings;
use crate::tokencost;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::{checkpoint, duty::CliAnswer, fs::open_no_follow, time::UtcTimestamp, transcript};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HOUR: f64 = 3600.0;
#[cfg(not(test))]
const SLICE_BYTES: u64 = 32 << 20;
/// The same cut in the unit tests, on a smaller slice: three slices are 13 MB to write and fold, not 100 MB.
#[cfg(test)]
const SLICE_BYTES: u64 = 4 << 20;
/// How long the pass rests between two slices of a read cut at [`SLICE_BYTES`]: at most a slice a second, so a cold read paces
/// itself under the hooks' disks.
const SLICE_PAUSE: Duration = Duration::from_secs(1);
/// Hard cap on `Reading::session_seat` entries kept beyond active fold sessions.
const SESSION_SEAT_MAX: usize = 4096;

/// Every transcript of every home as (path, session, agent), as one walk listed it.
type Listing = Arc<Vec<(PathBuf, String, String)>>;

/// The lead's own line, as the fold names a session's main transcript.
const LEAD: &str = "lead";
const SPAWN_FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];
/// The ledger ids duty 5's clock runs these bodies under.
pub const PASS_ID: &str = "timer:pass:agent-cost";
pub const SENSOR_ID: &str = "timer:kernel:tick:agent-cost";

type BucketMap = BTreeMap<(String, String, String), [u64; 7]>;
type GroupSum = ([u64; 7], f64, f64, bool);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Switch {
    from: String,
    to: String,
    at: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Agent {
    session: String,
    kind: Option<String>,
    spawn: Option<String>,
    first: String,
    last_at: f64,
    n: u64,
    switch: Option<Switch>,
    since: [u64; 7],
    #[serde(default)]
    first_at: f64,
    #[serde(default)]
    work: Option<String>,
    #[serde(default)]
    path: String,
    #[serde(default)]
    by_model: BTreeMap<String, [u64; 7]>,
}

impl Agent {
    /// Whether its meta file says it ended (Claude Code writes `finished` there when a helper returns); an error where that
    /// could not be read, which the table counts by itself, never as an end.
    fn finished(&self, id: &str) -> std::io::Result<bool> {
        let meta = Path::new(&self.path).with_file_name(format!("agent-{id}.meta.json"));
        let (bytes, _) = fleetd_infra::fs::read_no_follow(&meta, 65536, false)?;
        let doc = fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(doc.get("finished") == Some(&Value::Bool(true)))
    }
}

/// The shape of the checkpoint. Another one is read whole again, since what a new field counts is in bytes already read.
const SHAPE: u32 = 2;
/// How much of a helper's transcript is read for its brief: the first record or two.
const BRIEF_BYTES: u64 = 512 << 10;

pub use fleetd_infra::helperplaces::stated_kind;

/// A transcript opened for reading: a plain file as always, and one a cold-file cleaner packed (`.jsonl.zst`) decoded to
/// a nameless plain file the same seek-and-follow reader reads. Where the bytes do not decode this is an Err, counted as
/// an open failure: a packed transcript is read, or its loss is said, never taken for a file that holds nothing.
fn open_transcript(path: &Path) -> std::io::Result<std::fs::File> {
    if transcript::is_packed(path) {
        return transcript::open_own(path);
    }
    let file = open_no_follow(path, OpenOptions::new().read(true), true)?;
    Ok(file)
}

/// The kind of work stated in the brief a helper's transcript opens with.
fn work_of(transcript: &Path) -> std::io::Result<Option<String>> {
    let file = open_transcript(transcript)?;
    let brief = BufReader::new(file.take(BRIEF_BYTES)).lines().take(8).map_while(Result::ok).find_map(|line| {
        let rec = fleetd_infra::json::decode::<Value>(line.as_bytes()).ok()?;
        if rec.get("type").and_then(Value::as_str) != Some("user") { return None; }
        match rec.get("message")?.get("content")? {
            Value::String(text) => Some(text.clone()),
            Value::Array(parts) => Some(parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")),
            _ => None,
        }
    });
    Ok(brief.as_deref().and_then(stated_kind))
}

#[derive(Default)]
struct Fold {
    retain_s: f64,
    bytes_read: u64,
    cursors: BTreeMap<String, (u64, u64, u64, String, String)>,
    buckets: BTreeMap<i64, BucketMap>,
    ids: HashMap<String, f64>,
    failures: BTreeMap<String, u64>,
    agents: BTreeMap<String, Agent>,
    /// agent -> (kind, spawn model) from its meta file, read once.
    meta: BTreeMap<String, (Option<String>, Option<String>)>,
    /// agent -> what its own calls and answers say it did, for `--by kind`.
    seen: BTreeMap<String, helperresults::Seen>,
    /// Claude's tokens, every kind added up, by [`SLOT_S`] and the project folder of the transcript: what the loop test
    /// holds a login's burn against (looptest.rs), finer than the hour buckets.
    slots: BTreeMap<i64, BTreeMap<String, u64>>,
}

/// The length of one of [`Fold::slots`], a part of an hour.
const SLOT_S: i64 = 300;

/// The project folder a transcript stands in.
fn place_of(path: &str) -> &str {
    path.split_once("/projects/").map_or("", |(_, rest)| rest.split('/').next().unwrap_or_default())
}

#[derive(Serialize, Deserialize)]
struct FoldWire {
    #[serde(default)]
    shape: u32,
    retain_s: f64,
    bytes_read: u64,
    cursors: Vec<(String, u64, u64, u64, String, String)>,
    buckets: Vec<(i64, String, String, String, [u64; 7])>,
    ids: HashMap<String, f64>,
    failures: BTreeMap<String, u64>,
    #[serde(default)]
    agents: BTreeMap<String, Agent>,
    #[serde(default)]
    meta: Vec<(String, Option<String>, Option<String>)>,
    #[serde(default)]
    seen: BTreeMap<String, helperresults::Seen>,
    #[serde(default)]
    slots: BTreeMap<i64, BTreeMap<String, u64>>,
}

fn family(model: &str) -> &str {
    let mut parts = model.split('-');
    match (parts.next(), parts.next()) {
        (Some("claude"), Some(f)) => f,
        _ => model,
    }
}

fn tokens_of(s: &[u64; 7]) -> Value {
    json!({"uncached_input": s[2], "cached_input": s[3], "cache_write": s[4].saturating_add(s[5]), "cache_write_1h": s[5], "output_non_reasoning": s[6]})
}

impl Fold {
    fn to_bytes(&self) -> Result<Vec<u8>, String> {
        let w = FoldWire {
            shape: SHAPE,
            retain_s: self.retain_s,
            bytes_read: self.bytes_read,
            cursors: self.cursors.iter().map(|(p, c)| (p.clone(), c.0, c.1, c.2, c.3.clone(), c.4.clone())).collect(),
            buckets: self.buckets.iter().flat_map(|(&h, m)| m.iter().map(move |(k, &s)| (h, k.0.clone(), k.1.clone(), k.2.clone(), s))).collect(),
            ids: self.ids.clone(),
            failures: self.failures.clone(),
            agents: self.agents.clone(),
            meta: self.meta.iter().map(|(a, (k, s))| (a.clone(), k.clone(), s.clone())).collect(),
            seen: self.seen.clone(),
            slots: self.slots.clone(),
        };
        fleetd_infra::json::encode(&w).map_err(|e| e.to_string())
    }

    fn from_bytes(bytes: &[u8], retain_s: f64) -> Result<Self, String> {
        let w: FoldWire = fleetd_infra::json::decode(bytes).map_err(|_| "checkpoint payload is of another shape".to_owned())?;
        if w.shape != SHAPE { return Err("checkpoint is of another shape".into()); }
        if (w.retain_s - retain_s).abs() > 1e-6 { return Err("checkpoint retention (agentcost.retain_h moved) is of another shape".into()); }
        let mut f = Self { retain_s, bytes_read: w.bytes_read, ids: w.ids, failures: w.failures, agents: w.agents, seen: w.seen, slots: w.slots, ..Self::default() };
        for (a, k, s) in w.meta { f.meta.insert(a, (k, s)); }
        // Collapse legacy symlink-aliased cursors (multiple homes symlinking `projects/` to the same dir)
        // onto each live inode's canonical path, keeping the furthest offset so upgrading never triggers a cold re-read.
        let mut by_inode: HashMap<(u64, u64), (String, u64, String, String)> = HashMap::new();
        for (p, d, i, o, s, a) in w.cursors {
            let canon = std::fs::canonicalize(&p)
                .ok()
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or(p);
            if d == 0 && i == 0 {
                f.cursors.insert(canon, (d, i, o, s, a));
                continue;
            }
            match by_inode.get_mut(&(d, i)) {
                Some(prev) => {
                    if o > prev.1 || (o == prev.1 && canon < prev.0) {
                        *prev = (canon, o, s, a);
                    }
                }
                None => {
                    by_inode.insert((d, i), (canon, o, s, a));
                }
            }
        }
        for ((d, i), (canon, o, s, a)) in by_inode {
            f.cursors.insert(canon, (d, i, o, s, a));
        }
        for (h, m, s, a, v) in w.buckets { f.buckets.entry(h).or_default().insert((m, s, a), v); }
        if f.slots.is_empty() { f.slots_from_hours(); }
        Ok(f)
    }

    /// A checkpoint from before the slots holds the hours alone: each hour's sum spread over it, so nothing is read again.
    fn slots_from_hours(&mut self) {
        let place: HashMap<(&str, &str), &str> = self.cursors.iter().map(|(p, c)| ((c.3.as_str(), c.4.as_str()), place_of(p))).collect();
        let parts = 3600 / SLOT_S;
        for (hour, rows) in &self.buckets {
            for ((_, session, agent), sums) in rows.iter().filter(|((m, _, _), _)| m.starts_with("claude-")) {
                let place = place.get(&(session.as_str(), agent.as_str())).copied().unwrap_or_default();
                for i in 0..parts {
                    let slot = self.slots.entry(hour + i * SLOT_S).or_default().entry(place.to_owned()).or_default();
                    *slot = slot.saturating_add(sums[1].saturating_add(sums[6]) / parts as u64);
                }
            }
        }
    }

    /// What this fold counted up to `now`, for the loop test.
    fn spent(&self, now: f64) -> crate::looptest::Spent {
        let slots = self.slots.iter().flat_map(|(at, m)| m.iter().map(|(p, n)| (*at as f64, SLOT_S as f64, p.clone(), *n as f64))).collect();
        crate::looptest::Spent { from: now - self.retain_s, upto: now, slots }
    }

    /// Fold the appended whole lines of `list[from..]`, at most `budget` bytes of them; -> None when it caught up, else the
    /// index of the transcript the next read resumes at (its offset holds where in it).
    fn read(&mut self, list: &[(PathBuf, String, String)], from: usize, now: f64, knobs: &Knobs, budget: u64) -> Option<usize> {
        let floor = now - self.retain_s;
        let start = self.bytes_read;
        let mut cut = None;
        for (i, (path, sess, agent)) in list.iter().enumerate().skip(from) {
            if self.bytes_read - start >= budget {
                cut = Some(i);
                break;
            }
            let (path, sess, agent) = (path.clone(), sess.clone(), agent.clone());
            let key = path.to_string_lossy().into_owned();
            let Ok(st) = std::fs::metadata(&path) else { *self.failures.entry("transcript stat failed".into()).or_default() += 1; continue; };
            if (st.mtime() as f64) < floor {
                self.cursors.remove(&key);
                continue;
            }
            let (dev, ino, size) = (st.dev(), st.ino(), st.len());
            if self.cursors.get(&key).is_some_and(|c| c.0 == dev && c.1 == ino && size == c.2) { continue; }
            let mut file = match open_transcript(&path) {
                Ok(f) => f,
                Err(_) => { *self.failures.entry("transcript open failed".into()).or_default() += 1; continue; }
            };
            let mut off = match self.cursors.get(&key) {
                Some(c) if c.0 == dev && c.1 == ino && size >= c.2 => c.2,
                _ => codemode::seek(&mut file, size, floor, knobs).unwrap_or(0),
            };
            let start_off = off;
            if file.seek(SeekFrom::Start(off)).is_err() { continue; }
            if agent != LEAD { self.meta_of(&path, &agent); }
            let (mut r, mut raw) = (BufReader::new(file), Vec::new());
            while self.bytes_read - start < budget && { raw.clear(); r.read_until(b'\n', &mut raw).is_ok_and(|n| n > 0 && raw.ends_with(b"\n")) } {
                off += raw.len() as u64;
                self.bytes_read += raw.len() as u64;
                if agent != LEAD { self.seen.entry(agent.clone()).or_default().line(&raw); }
                if codemode::find(&raw, b"\"usage\"").is_none() || codemode::find(&raw, b"\"assistant\"").is_none() { continue; }
                let Ok(rec) = fleetd_infra::json::decode::<Value>(&raw) else { continue };
                let Some((mid, req)) = codemode::request_of(&rec) else { continue };
                if req.at < floor || self.ids.contains_key(&mid) { continue; }
                self.ids.insert(mid, req.at);
                let total_in = req.unc.saturating_add(req.read).saturating_add(req.w5).saturating_add(req.w1);
                let sums = [1u64, total_in, req.unc, req.read, req.w5, req.w1, req.out];
                let hr = ((req.at / HOUR).floor() as i64).saturating_mul(3600i64);
                let e = self.buckets.entry(hr).or_default().entry((req.model.clone(), sess.clone(), agent.clone())).or_default();
                for (d, v) in e.iter_mut().zip(sums) { *d = d.saturating_add(v); }
                if req.model.starts_with("claude-") {
                    let at = ((req.at / SLOT_S as f64).floor() as i64).saturating_mul(SLOT_S);
                    let slot = self.slots.entry(at).or_default().entry(place_of(&key).to_owned()).or_default();
                    *slot = slot.saturating_add(total_in.saturating_add(req.out));
                }
                if agent != LEAD { self.add_agent(&path, &agent, &sess, &req.model, req.at, sums); }
            }
            if size >= fleetd_infra::fs::COLD_FADVISE_BYTES && off > start_off {
                fleetd_infra::fs::fadvise_dontneed_range(r.get_ref(), start_off, off - start_off);
            }
            drop(r);
            if off < size && self.bytes_read - start >= budget {
                cut = Some(i);
            }
            self.cursors.insert(key, (dev, ino, off, sess, agent));
            if cut.is_some() {
                break;
            }
        }
        self.buckets.retain(|&h, _| (h as f64) + HOUR > floor);
        self.slots.retain(|&at, _| (at + SLOT_S) as f64 > floor);
        if self.ids.len() > 1024 { self.ids.retain(|_, at| *at >= floor - HOUR); }
        self.agents.retain(|_, a| a.last_at >= floor);
        // Bounded by what exists: a pass that walked the whole listing drops the offsets of transcripts gone from it, and the
        // meta of agents gone from the window (read again if the agent's transcript grows).
        if cut.is_none() {
            let listed: std::collections::HashSet<String> = list.iter().map(|(p, _, _)| p.to_string_lossy().into_owned()).collect();
            self.cursors.retain(|k, _| listed.contains(k));
        }
        let agents = &self.agents;
        self.meta.retain(|k, _| agents.contains_key(k));
        if cut.is_none() { self.seen.retain(|k, _| agents.contains_key(k)); }
        cut
    }

    fn meta_of(&mut self, path: &Path, agent: &str) {
        if self.meta.contains_key(agent) { return; }
        let meta = path.with_file_name(format!("agent-{agent}.meta.json"));
        let doc = match fleetd_infra::fs::read_no_follow(&meta, 65536, false) {
            Ok((bytes, _)) => fleetd_infra::json::decode::<Value>(&bytes).unwrap_or_else(|_| {
                *self.failures.entry("agent meta unreadable".into()).or_default() += 1;
                Value::Null
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
            Err(_) => { *self.failures.entry("agent meta unreadable".into()).or_default() += 1; Value::Null }
        };
        let text = |k: &str| doc.get(k).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
        self.meta.insert(agent.to_owned(), (text("agentType"), text("model")));
    }

    fn add_agent(&mut self, path: &Path, agent: &str, session: &str, model: &str, at: f64, sums: [u64; 7]) {
        let (kind, spawn) = self.meta.get(agent).cloned().unwrap_or_default();
        let failures = &mut self.failures;
        let a = self.agents.entry(agent.to_owned()).or_insert_with(|| {
            let work = work_of(path).unwrap_or_else(|_| { *failures.entry("helper brief unreadable".into()).or_default() += 1; None });
            let switch = spawn.as_deref()
                .filter(|s| family(model) != *s && SPAWN_FAMILIES.contains(s))
                .map(|s| Switch { from: format!("{s} (spawned)"), to: model.to_owned(), at });
            Agent { session: session.to_owned(), kind, spawn, first: model.to_owned(), first_at: at, last_at: at, n: 0, switch, since: [0; 7],
                    work, path: path.to_string_lossy().into_owned(), by_model: BTreeMap::new() }
        });
        if !a.path.is_empty() {
            for (d, v) in a.by_model.entry(model.to_owned()).or_default().iter_mut().zip(sums) { *d = d.saturating_add(v); }
        }
        a.session = session.to_owned();
        a.first_at = a.first_at.min(at);
        a.last_at = a.last_at.max(at);
        a.n = a.n.saturating_add(1u64);
        if a.switch.is_none() && model != a.first {
            a.switch = Some(Switch { from: a.first.clone(), to: model.to_owned(), at });
        }
        if a.switch.is_some() {
            for (d, v) in a.since.iter_mut().zip(sums) { *d = d.saturating_add(v); }
        }
    }

    fn switches(&self) -> Vec<(&String, &Agent, &Switch)> {
        let mut rows: Vec<_> = self.agents.iter().filter_map(|(id, a)| a.switch.as_ref().map(|s| (id, a, s))).collect();
        rows.sort_by(|x, y| x.2.at.total_cmp(&y.2.at).then_with(|| x.0.cmp(y.0)));
        rows
    }
}

fn when(at: f64) -> String {
    let iso = UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|u| u.format_utc_seconds()).unwrap_or_default();
    match (iso.get(5..10), iso.get(11..16)) {
        (Some(d), Some(t)) => format!("{d} {t}Z"),
        _ => iso,
    }
}

fn transcripts(homes: &[PathBuf], floor: f64) -> Vec<(PathBuf, String, String)> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for home in homes {
        if let Ok(real) = std::fs::canonicalize(home.join("projects")) {
            if real.is_dir() && !roots.contains(&real) {
                roots.push(real);
            }
        }
    }
    let mut seen_inodes: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
    let mut keep = |p: &Path| -> bool {
        let Ok(st) = std::fs::metadata(p) else { return true; };
        if (st.mtime() as f64) < floor {
            return false;
        }
        seen_inodes.insert((st.dev(), st.ino()))
    };
    let mut out = Vec::new();
    for projects in roots {
        for proj in std::fs::read_dir(&projects).into_iter().flatten().flatten().filter(|p| p.file_type().is_ok_and(|t| t.is_dir())) {
            for e in std::fs::read_dir(proj.path()).into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                // A cold-file cleaner packs an idle session as `<session>.jsonl.zst`: `transcript::stem` names either
                // form, so a packed session and its packed sub-agents count where `.jsonl` alone dropped them in silence.
                if let Some(s) = transcript::stem(&name) {
                    let p = e.path();
                    if keep(&p) { out.push((p, s.into(), LEAD.into())); }
                } else if e.file_type().is_ok_and(|t| t.is_dir()) && name != "memory" {
                    for se in std::fs::read_dir(e.path().join("subagents")).into_iter().flatten().flatten() {
                        if let Some(a) = se.file_name().to_string_lossy().strip_prefix("agent-").and_then(transcript::stem) {
                            let p = se.path();
                            if keep(&p) { out.push((p, name.clone(), a.into())); }
                        }
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub(crate) struct Reading {
    ckpt: PathBuf,
    fold: Option<Fold>,
    began: Option<String>,
    saved: Option<String>,
    saved_at: Option<f64>,
    saved_bytes: u64,
    /// session -> seat, kept for the fold's life: a seat's earlier sessions stay its own after it moves to a new one.
    session_seat: BTreeMap<String, String>,
    /// agent -> how its switch was told ("delivered to <seat>" or "undelivered to <seat>: why").
    delivered: BTreeMap<String, String>,
    /// The last refresh's failure, printed by `fleet q cost`, never raised.
    error: Option<String>,
    /// The last read was cut at [`SLICE_BYTES`]: the fold is still reading its backlog, and `fleet q cost` says so.
    behind: bool,
    /// The listing a cut read resumes in, and the index it resumes at.
    backlog: Option<(Listing, usize)>,
}

/// One keyed row to a seat: (seat, text, key) (duty 5's delivery, bound by the front to duty 9).
pub type Tell = fleetd_bones::bnw::Tell;
/// {claude session id: seat}, from the seat register and the live census (duty 2, bound by the front).
pub type Sessions = Arc<dyn Fn() -> BTreeMap<String, String> + Send + Sync>;
/// The escalation seat for a session no seat holds.
pub type Lead = Arc<dyn Fn() -> Option<String> + Send + Sync>;

impl Reading {
    pub(crate) fn new(root: &Path) -> Self {
        Self { ckpt: root.join("folds/agentcost.ckpt"), fold: None, began: None, saved: None, saved_at: None, saved_bytes: 0,
               session_seat: BTreeMap::new(), delivered: BTreeMap::new(), error: None, behind: false, backlog: None }
    }

    fn refresh(&mut self, root: &Path, s: &Settings, now: f64) -> (u64, bool) {
        let retain_s = s.number("agentcost.retain_h").unwrap_or(48.0).max(1.0) * HOUR;
        if self.fold.is_none() {
            match checkpoint::load(&self.ckpt).and_then(|c| Fold::from_bytes(&c.payload, retain_s)) {
                Ok(mut f) => { self.began = Some(format!("resumed from the checkpoint ({} transcripts' cursors)", f.cursors.len())); f.bytes_read = 0; self.saved_bytes = 0; self.fold = Some(f); }
                Err(why) => { self.began = Some(format!("read whole: {why}")); self.fold = Some(Fold { retain_s, ..Fold::default() }); }
            }
        }
        let homes = fleetd_seats::home::config_homes(&s.words("seatconfig.claude_homes"), root.parent().unwrap_or(root));
        let fold = self.fold.as_mut().expect("initialized");
        let before = fold.bytes_read;
        let cursors_before = fold.cursors.len();
        let floor = now - fold.retain_s;
        // Filter to transcripts modified inside the retention window so `backlog` and the cursor-retention set never pin
        // hundreds of thousands of expired historical paths in memory.
        let (list, from) = match self.backlog.take() {
            Some(b) => b,
            None => (Arc::new(transcripts(&homes, floor)), 0),
        };
        let next = fold.read(&list, from, now, &Knobs::of(s), SLICE_BYTES);
        let caught_up = next.is_none();
        self.backlog = next.map(|at| (list, at));
        self.delivered.retain(|agent, _| fold.agents.contains_key(agent));
        let pruned_cursors = fold.cursors.len() < cursors_before;
        // A read that just caught up with a backlog saves at once: a restart before the next timed save would read the
        // whole backlog again.
        let finished_backlog = self.behind && caught_up;
        self.behind = !caught_up;
        if caught_up {
            crate::looptest::publish(root, "claude", fold.spent(now));
        }
        let every = s.number("agentcost.checkpoint_every_s").unwrap_or(600.0);
        if every > 0.0 && (fold.bytes_read != self.saved_bytes || pruned_cursors) && (finished_backlog || pruned_cursors || self.saved_at.is_none_or(|t| now - t >= every)) {
            self.saved = Some(match fold.to_bytes().and_then(|p| checkpoint::save(&self.ckpt, "fleetd-planner::agentcost", &[], &p)) {
                Ok(n) => format!("saved {}B", fmt_k(n as f64)),
                Err(e) => format!("not saved: {e}"),
            });
            self.saved_at = Some(now);
            self.saved_bytes = fold.bytes_read;
        }
        (fold.bytes_read - before, caught_up)
    }

    fn record_sessions(&mut self, seats: BTreeMap<String, String>) {
        let live: std::collections::HashSet<String> = seats.iter().filter(|(k, v)| !k.is_empty() && !v.is_empty()).map(|(k, _)| k.clone()).collect();
        self.session_seat.extend(seats.into_iter().filter(|(k, v)| !k.is_empty() && !v.is_empty()));
        if self.session_seat.len() <= SESSION_SEAT_MAX { return; }
        let fold = self.fold.as_ref();
        self.session_seat.retain(|s, _| live.contains(s) || fold.is_some_and(|f| f.agents.values().any(|a| a.session == *s) || f.cursors.values().any(|c| c.3 == *s)));
        while self.session_seat.len() > SESSION_SEAT_MAX { let _ = self.session_seat.pop_first(); }
    }

    fn switch_line(s: &Settings, agent: &str, a: &Agent, sw: &Switch) -> String {
        let setting = tokencost::setting_of(s);
        let p = tokencost::price(&tokens_of(&a.since), Some(tokencost::ratios(Some(&setting))),
                                 tokencost::model_price(&sw.to, Some(&setting)).as_ref(), false);
        format!("model switch: agent {agent} ({}) of session {} moved {} -> {} at {}; {} requests and {} input-equivalent since{}",
                a.kind.as_deref().unwrap_or("kind unrecorded"), a.session.chars().take(8).collect::<String>(), sw.from, sw.to,
                when(sw.at), a.since[0], fmt_k(p.input_equivalent), p.usd.map_or(String::new(), |u| format!(" (${u:.2})")))
    }

    fn sense(&mut self, s: &Settings, now: f64, lead: Option<&Lead>, tell: Option<&Tell>) -> (usize, bool) {
        const SENSOR_FRESH_S: f64 = 3600.0;
        let fresh = SENSOR_FRESH_S;
        let Some(fold) = self.fold.as_ref() else { return (0, false) };
        let (mut told, mut owed) = (0, false);
        let mut out = Vec::new();
        for (agent, a, sw) in fold.switches() {
            if self.delivered.contains_key(agent) || now - sw.at > fresh {
                continue;
            }
            let Some(seat) = self.session_seat.get(&a.session).cloned().or_else(|| lead.and_then(|l| l())) else {
                owed = true;
                continue;
            };
            let said = match tell {
                None => "undelivered: no delivery is bound".to_owned(),
                Some(t) => match t(&seat, &format!("{}. `fleet q cost --by agent`", Self::switch_line(s, agent, a, sw)), &format!("agentcost-switch:{agent}")) {
                    Ok(()) => { told += 1; format!("delivered to {seat}") }
                    Err(why) => format!("undelivered to {seat}: {why}"),
                },
            };
            out.push((agent.clone(), said));
        }
        self.delivered.extend(out);
        (told, owed)
    }

    pub(crate) fn serve(&mut self, root: &Path, args: &[String], now: f64) -> CliAnswer {
        let s = match Settings::load(root) { Ok(s) => s, Err(why) => return CliAnswer::refuse(1, format!("cost: {why}")) };
        if args.first().map(String::as_str) == Some("what-if") {
            return self.what_if(root, &s, &args[1..], now);
        }
        let by = args.windows(2).find(|w| w[0] == "--by").map(|w| w[1].as_str()).unwrap_or("model");
        if !["model", "agent", "session", "seat", "kind"].contains(&by) { return CliAnswer::refuse(2, "cost: --by takes model, agent, session, seat or kind".into()); }
        let retain_s = s.number("agentcost.retain_h").unwrap_or(48.0).max(1.0) * HOUR;
        let asked = match args.windows(2).find(|w| w[0] == "--hours").map(|w| w[1].parse::<f64>().ok().filter(|h| h.is_finite() && *h > 0.0)) {
            Some(None) => return CliAnswer::refuse(2, "cost: --hours takes a number of hours".into()),
            Some(h) => h,
            None => None,
        };
        self.refresh(root, &s, now);
        if by == "kind" { return self.by_kind(root, &s, asked, now); }
        let fold = self.fold.as_ref().expect("initialized");
        let win_h = asked.unwrap_or(24.0).min(retain_s / HOUR);
        let since = (now - win_h * HOUR).max(now - retain_s);
        let (setting, mut groups): (_, BTreeMap<String, GroupSum>) = (tokencost::setting_of(&s), BTreeMap::new());
        let rates = tokencost::ratios(Some(&setting));
        for (&hr, keys) in &fold.buckets {
            if (hr as f64) + HOUR <= since || (hr as f64) > now { continue; }
            for ((model, sess, agent), sums) in keys {
                let g = match by { "model" => model, "agent" => agent, _ => sess }.clone();
                let entry = groups.entry(g).or_default();
                for (d, v) in entry.0.iter_mut().zip(sums) { *d = d.saturating_add(*v); }
                let p = tokencost::price(&tokens_of(sums), Some(rates), tokencost::model_price(model, Some(&setting)).as_ref(), false);
                entry.1 += p.input_equivalent;
                match p.usd { Some(u) => entry.2 += u, None => entry.3 = true }
            }
        }
        let when = UtcTimestamp::from_unix_parts(since.floor() as i64, 0).map(|u| u.format_utc_seconds()).unwrap_or_default();
        let saved_note = self.saved.as_deref().map_or(String::new(), |t| format!("; checkpoint {t}"));
        let saved_note = if self.behind { format!("{saved_note}; still reading its backlog, a slice at a time") } else { saved_note };
        let mut out = vec![
            format!("cost since {when} ({:.1}h; {} transcripts, {:.0} MB read since the resident started, {}{saved_note}): by {by}",
                (now - since) / HOUR, fold.cursors.len(), fold.bytes_read as f64 / 1e6, self.began.as_deref().unwrap_or("not begun")),
            format!("  {:<34} {:>7} {:>9} {:>11} {:>11} {:>9} {:>12} {:>10}", by, "reqs", "mean-ctx", "cached-read", "cache-write", "output", "input-equiv", "usd"),
        ];
        let mut rows: Vec<_> = groups.into_iter().collect();
        rows.sort_by(|a, b| b.1.1.total_cmp(&a.1.1).then_with(|| a.0.cmp(&b.0)));
        for (name, (s, eq, usd, unp)) in rows {
            let mean_cost = if s[0] > 0 { fmt_k(s[1] as f64 / s[0] as f64) } else { "-".into() };
            let u = if unp { "-".into() } else { format!("${usd:.2}") };
            out.push(format!("  {:<34} {:>7} {:>9} {:>11} {:>11} {:>9} {:>12} {:>10}", &name[..name.floor_char_boundary(34)], s[0], mean_cost, fmt_k(s[3] as f64), fmt_k(s[4].saturating_add(s[5]) as f64), fmt_k(s[6] as f64), fmt_k(eq), u));
        }
        let switches = fold.switches();
        out.push(format!("model switches in the retention: {}", switches.len()));
        for (agent, a, sw) in switches {
            let said = self.delivered.get(agent).map_or("not delivered (older than agentcost.sensor_fresh_s)", String::as_str);
            out.push(format!("  {}; {said}", Self::switch_line(&s, agent, a, sw)));
        }
        if !fold.failures.is_empty() || self.error.is_some() {
            out.push("could not read:".into());
            for (w, n) in &fold.failures { out.push(format!("  {w}: {n}")); }
            if let Some(e) = &self.error { out.push(format!("  the last refresh failed: {e}")); }
        }
        CliAnswer::out(0, out)
    }

    fn by_kind(&self, root: &Path, s: &Settings, asked_h: Option<f64>, now: f64) -> CliAnswer {
        let fold = self.fold.as_ref().expect("initialized");
        let kept_h = fold.retain_s / HOUR;
        let hours = asked_h.unwrap_or(24.0).min(kept_h);
        let since = now - hours * HOUR;
        let helpers: Vec<helperresults::Helper> = fold.agents.iter().filter(|(_, a)| a.last_at >= since).filter_map(|(id, a)| {
            // A helper that ran two models counts under the one that answered most.
            let model = a.by_model.iter().max_by_key(|(_, sums)| sums[0])?.0;
            let tokens = a.by_model.values().map(|sums| sums[1].saturating_add(sums[6])).sum();
            // A brief that goes on after its kind on one line (`build. CLASS: ..`) is still that kind.
            let kind = a.work.as_deref().unwrap_or("unstated").split('.').next().unwrap_or("unstated");
            Some(helperresults::Helper { kind, model, session: &a.session, first_at: a.first_at,
                last_at: a.last_at, finished: a.finished(id).unwrap_or(false), tokens, seen: fold.seen.get(id) })
        }).collect();
        let (read, pieces, unread) = helperresults::mains(root, s, now - fold.retain_s - 24.0 * HOUR);
        let mut out = vec![format!("helpers of the last {hours:.0} h by kind of work and exact model (at most {kept_h:.0} h are held){}",
            if self.behind { "; STILL READING the backlog, so these counts are short: ask again" } else { "" })];
        out.extend(helperresults::table(&helpers, &pieces, now));
        out.push(format!("mains read: {}", if read.is_empty() { "none".into() } else { read.join(", ") }));
        out.extend(unread.into_iter().map(|why| format!("could not read {why}")));
        CliAnswer::out(0, out)
    }

    fn what_if(&mut self, root: &Path, s: &Settings, args: &[String], now: f64) -> CliAnswer {
        let Some(prefix) = args.first().map(String::as_str).filter(|p| !p.starts_with('-')) else {
            return CliAnswer::refuse(2, "usage: fleet q cost what-if <session-prefix> [--idle-s N]".into());
        };
        let idle_s = args
            .windows(2)
            .find(|w| w[0] == "--idle-s")
            .and_then(|w| w[1].parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0);
        let lifetime_s = 3600.0_f64;
        self.refresh(root, s, now);
        let fold = self.fold.as_ref().expect("initialized");
        let mut matches: BTreeMap<String, (String, u64)> = BTreeMap::new();
        for keys in fold.buckets.values() {
            for ((model, sess, agent), sums) in keys {
                if agent == "lead" && sess.starts_with(prefix) {
                    let ctx = sums[1].saturating_add(sums[3]).saturating_add(sums[4]).saturating_add(sums[5]);
                    matches
                        .entry(sess.clone())
                        .and_modify(|e| {
                            if ctx > e.1 {
                                *e = (model.clone(), ctx);
                            }
                        })
                        .or_insert_with(|| (model.clone(), ctx));
                }
            }
        }
        if matches.len() > 1 {
            return CliAnswer::out(0, vec![format!("cost what-if: {} sessions start {prefix}; name more of the id", matches.len())]);
        }
        let Some((sid, (model, prefix_tokens))) = matches.into_iter().next() else {
            return CliAnswer::out(0, vec![format!("cost what-if: no lead line of a session starting {prefix} in the retention")]);
        };
        let setting = tokencost::setting_of(s);
        let rates = tokencost::ratios(Some(&setting));
        let warm = idle_s <= lifetime_s;
        let (mode, ratio) = if warm {
            ("cache-read", rates.cache_read)
        } else if lifetime_s > 300.0 {
            ("cache-write-1h", rates.cache_write_1h)
        } else {
            ("cache-write-5m", rates.cache_write_5m)
        };
        let equiv = (prefix_tokens as f64) * ratio;
        CliAnswer::out(
            0,
            vec![format!(
                "cost what-if {sid} ({model}): prefix={} idle={idle_s:.0}s lifetime={lifetime_s:.0}s -> {mode} (ratio={ratio:.2}, input-equiv={})",
                fmt_k(prefix_tokens as f64),
                fmt_k(equiv),
            )],
        )
    }
}

pub(crate) fn serve_bounded(reading: &Mutex<Reading>, root: &Path, args: &[String], now: f64) -> CliAnswer {
    const READ_WALL_S: f64 = 20.0;
    serve_bounded_with_wall(reading, root, args, now, READ_WALL_S)
}

fn serve_bounded_with_wall(reading: &Mutex<Reading>, root: &Path, args: &[String], now: f64, wall_s: f64) -> CliAnswer {
    let deadline = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(wall_s);
    loop {
        match reading.try_lock() {
            Ok(mut guard) => return guard.serve(root, args, now),
            Err(std::sync::TryLockError::Poisoned(p)) => return p.into_inner().serve(root, args, now),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return CliAnswer::out(
                        0,
                        vec!["cost: the first read of the transcripts is still running; ask again".into()],
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn now_of(ctx: &Ctx) -> f64 {
    ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn every(s: &Settings) -> Duration {
    let raw = s.number("agentcost.refresh_s").unwrap_or(60.0);
    let clamped = if raw.is_finite() { raw.clamp(1.0, 86_400.0) } else { 60.0 };
    fleetd_infra::time::safe_duration_secs(clamped)
}

fn sensor_offset(period: Duration) -> Duration {
    (period / 3).clamp(Duration::from_millis(200), Duration::from_secs(5))
}

fn hold(r: &Mutex<Reading>) -> std::sync::MutexGuard<'_, Reading> {
    r.lock().unwrap_or_else(|p| p.into_inner())
}

pub struct Pass {
    root: PathBuf,
    reading: Arc<Mutex<Reading>>,
    worker: Option<std::thread::JoinHandle<(u64, bool)>>,
}

/// The sensor on duty 5's clock (`timer:kernel:tick:agent-cost`): every `agentcost.refresh_s`, the held fold's fresh
/// switches told once (it reads the fold, never the transcripts).
pub struct Sensor {
    root: PathBuf,
    reading: Arc<Mutex<Reading>>,
    sessions: Option<Sessions>,
    lead: Option<Lead>,
    tell: Option<Tell>,
}

pub const PASS_DOC: &str = "the agent-cost fold's refresh: each Claude transcript's appended usage lines, every agentcost.refresh_s";
pub const SENSOR_DOC: &str = "the model-switch sensor: a helper whose model changed, told once to the seat holding its session";

impl Pass {
    pub(crate) fn new(root: &Path, reading: Arc<Mutex<Reading>>) -> Pass {
        Pass { root: root.to_path_buf(), reading, worker: None }
    }

    pub(crate) fn first(root: &Path) -> Duration {
        every(&Settings::load(root).unwrap_or_else(|_| Settings::empty()))
    }

    fn spawn(&mut self, s: Settings, now: f64) -> Result<(), String> {
        let (root, reading) = (self.root.clone(), Arc::clone(&self.reading));
        self.worker = Some(std::thread::Builder::new().name("agent-cost".into()).spawn(move || {
            fleetd_infra::dutyio::fold("agent-cost", || {
                let mut r = hold(&reading); let got = r.refresh(&root, &s, now); r.error = None; got
            })
        }).map_err(|e| format!("the agent-cost worker did not start: {e}"))?);
        Ok(())
    }
}

impl Sensor {
    pub(crate) fn new(root: &Path, reading: Arc<Mutex<Reading>>, sessions: Option<Sessions>, lead: Option<Lead>, tell: Option<Tell>) -> Sensor {
        Sensor { root: root.to_path_buf(), reading, sessions, lead, tell }
    }

    /// Offset past `Pass::first` so the first refresh finishes before the sensor tries the lock.
    pub(crate) fn first(root: &Path) -> Duration {
        let base = Pass::first(root);
        base + sensor_offset(base)
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match Settings::load(&self.root) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                hold(&self.reading).error = Some(why.clone());
                return Outcome::Failed(why);
            }
        };
        if self.worker.as_ref().is_some_and(|w| !w.is_finished()) {
            ctx.wake_in(SLICE_PAUSE);
            return Outcome::Unchanged;
        }
        if let Some(worker) = self.worker.take() {
            let (got, caught_up) = match worker.join() {
                Err(_) => { hold(&self.reading).error = Some("the refresh panicked".into()); (0, true) }
                Ok(v) => v,
            };
            if caught_up {
                ctx.wake_in(every(&s));
            } else {
                if let Err(e) = self.spawn(s, now_of(ctx)) {
                    return Outcome::Failed(e);
                }
                ctx.wake_in(SLICE_PAUSE);
            }
            return if got > 0 { Outcome::Changed } else { Outcome::Unchanged };
        }
        if let Err(e) = self.spawn(s, now_of(ctx)) {
            return Outcome::Failed(e);
        }
        ctx.wake_in(SLICE_PAUSE);
        Outcome::Unchanged
    }
}

impl Body for Sensor {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match Settings::load(&self.root) {
            Ok(s) => s,
            Err(why) => { ctx.wake_in(Duration::from_secs(60)); return Outcome::Failed(why); }
        };
        // Read outside the fold's lock: the census may take a while, and `fleet q cost` waits on that lock.
        let seats = self.sessions.as_ref().map(|f| f()).unwrap_or_default();
        // The worker holds the lock for a whole refresh (a cold read: minutes); the clock thread never waits on it.
        // Retry off-phase (never at `every(&s)`) so the sensor cannot phase-lock behind `Pass`'s worker on every tick.
        let mut r = match self.reading.try_lock() {
            Ok(r) => r,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                ctx.wake_in(sensor_offset(every(&s)));
                return Outcome::Unchanged;
            }
        };
        r.record_sessions(seats);
        let (told, _owed) = r.sense(&s, now_of(ctx), self.lead.as_ref(), self.tell.as_ref());
        ctx.wake_in(every(&s));
        if told > 0 { Outcome::Changed } else { Outcome::Unchanged }
    }
}

pub(crate) fn fmt_k(n: f64) -> String {
    for (u, d) in [("B", 1e9), ("M", 1e6), ("k", 1e3)] { if n.abs() >= d { return format!("{:.1}{u}", n / d); } }
    format!("{n:.0}")
}


impl Reading {
    /// The agent-cost fold: its per-file cursors, the dedup ids and the hour buckets kept `retain_s`, the agents and
    /// their meta (values by size alone where their type is not walked).
    pub(crate) fn census(&self) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{bytes_of, shallow_tree, Reading};
        let Some(f) = &self.fold else {
            return Reading::new("planner.agentcost.fold", "agentcost.rs:Reading::fold", "agentcost retain_s");
        };
        let entries = f.cursors.len() + f.buckets.len() + f.ids.len() + f.agents.len() + f.meta.len();
        let bytes = bytes_of(&f.cursors) + shallow_tree(&f.buckets) as u64 + bytes_of(&f.ids) + bytes_of(&f.failures) + shallow_tree(&f.agents) as u64 + bytes_of(&f.meta) + shallow_tree(&f.seen) as u64 + bytes_of(&f.slots)
            + bytes_of(&self.session_seat) + bytes_of(&self.delivered);
        Reading::new("planner.agentcost.fold", "agentcost.rs:Reading::fold", "agentcost retain_s").entries(entries).bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn iso(at: f64) -> String {
        UtcTimestamp::from_unix_parts(at.floor() as i64, 0).expect("timestamp").format_utc_seconds()
    }

    #[test]
    fn a_kind_line_states_one_word_and_nothing_past_its_separator() {
        for (brief, want) in [
            ("KIND: build. CLASS: x", Some("build")),
            ("CLASS: x\nKIND: build\nwork", Some("build")),
            ("KIND: build.", Some("build")),
            ("- `KIND`: Long build | two days", Some("long-build")),
            ("KIND: long build, sweep", Some("long-build")),
            ("KIND: long build; sweep", Some("long-build")),
            ("KIND: long build (small)", Some("long-build")),
            ("KIND: v1.2 build", Some("v1.2-build")),
            ("KIND: build.two days", Some("build.two-days")),
            ("kind: Deployment\nthis KIND: build is mid-line", None),
        ] {
            assert_eq!(stated_kind(brief).as_deref(), want, "{brief:?}");
        }
    }

    /// One request line of about 1 KiB, as Claude Code writes an assistant record.
    fn line(id: usize, at: f64) -> String {
        let pad = "x".repeat(900);
        format!("{}\n", json!({"type": "assistant", "timestamp": iso(at), "message": {"id": format!("m-{id}"), "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": pad}],
            "usage": {"input_tokens": 1, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 0, "output_tokens": 3}}}))
    }

    /// Dates a transcript to 2023, before every retention, in this process: no program is started per file.
    fn set_old(path: &Path) {
        let at = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::File::options().write(true).open(path).and_then(|f| f.set_modified(at)).expect("date the old transcript");
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentcost-slice-{}", fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap())));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_cold_read_is_cut_into_slices_and_a_caught_up_read_takes_only_the_append() {
        let root = scratch();
        let proj = root.join("home/projects/demo");
        std::fs::create_dir_all(&proj).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        // 3 slices and a bit of fresh requests in one lead transcript.
        let n = (3 * SLICE_BYTES as usize) / 1024 + 500;
        let mut f = std::io::BufWriter::new(std::fs::File::create(proj.join("sess-big.jsonl")).unwrap());
        for i in 0..n {
            f.write_all(line(i, now - 3600.0 + i as f64 * 1e-3).as_bytes()).unwrap();
        }
        drop(f);
        let size = std::fs::metadata(proj.join("sess-big.jsonl")).unwrap().len();
        // An old transcript: every line and its mtime before the 48 h retention.
        let old = proj.join("sess-old.jsonl");
        std::fs::write(&old, (0..2000).map(|i| line(n + i, now - 72.0 * HOUR)).collect::<String>()).unwrap();
        set_old(&old);
        std::fs::write(root.join("settings.json"), json!({"seatconfig.claude_homes": [root.join("home").to_string_lossy()]}).to_string()).unwrap();
        let s = Settings::load(&root).unwrap();
        let mut r = Reading::new(&root);
        let (got, caught_up) = r.refresh(&root, &s, now);
        assert!(!caught_up, "a read past a slice is cut: {got} of {size}");
        assert!(got <= SLICE_BYTES + 4096, "one run folds at most a slice: {got} > {SLICE_BYTES}");
        assert!(r.serve(&root, &[], now).lines.first().is_some_and(|l| l.contains("still reading its backlog")), "q cost says it is behind");
        let mut runs = 1;
        loop {
            let (got, caught_up) = r.refresh(&root, &s, now);
            assert!(got <= SLICE_BYTES + 4096, "every run folds at most a slice: {got}");
            runs += 1;
            if caught_up {
                break;
            }
            assert!(runs < 20, "the slices converge");
        }
        let fold = r.fold.as_ref().unwrap();
        assert_eq!(fold.bytes_read, size, "the slices read the fresh transcript exactly once, and the old one not at all");
        assert_eq!(fold.ids.len(), n, "every request counted once");
        assert!(!fold.cursors.contains_key(old.to_string_lossy().as_ref()), "the old transcript is never opened and keeps no cursor");
        assert!(r.saved.as_deref().is_some_and(|t| t.starts_with("saved")), "the read that caught up saved its offsets: {:?}", r.saved);
        let mut resumed = Reading::new(&root);
        let (got, caught_up) = resumed.refresh(&root, &s, now);
        assert!(caught_up && got == 0, "a start after the save resumes from the checkpoint and reads nothing: {got}");
        let mut f = std::fs::OpenOptions::new().append(true).open(proj.join("sess-big.jsonl")).unwrap();
        let more = line(n + 5000, now);
        f.write_all(more.as_bytes()).unwrap();
        let (got, caught_up) = r.refresh(&root, &s, now + 1.0);
        assert!(caught_up);
        assert_eq!(got, more.len() as u64, "caught up, a run reads only the appended line");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn q_cost_hours_sets_the_window_and_the_rows_counted_in_it() {
        let root = scratch();
        let proj = root.join("home/projects/demo");
        std::fs::create_dir_all(&proj).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        std::fs::write(proj.join("sess-a.jsonl"), line(1, now - 12.0 * HOUR) + &line(2, now - 60.0)).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seatconfig.claude_homes": [root.join("home").to_string_lossy()]}).to_string()).unwrap();
        let mut r = Reading::new(&root);
        let mut ask = |hours: &str| r.serve(&root, &["--hours".to_owned(), hours.to_owned()], now);
        let got = ask("6");
        assert!(got.lines[0].contains("(6.0h;"), "{:?}", got.lines);
        let row = got.lines.iter().find(|l| l.contains("claude-opus-5-5")).expect("the model's row");
        assert_eq!(row.split_whitespace().nth(1), Some("1"), "only the request inside 6 h is counted: {row}");
        assert_eq!(ask("x").notes, ["cost: --hours takes a number of hours"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cold_read_of_a_big_transcript_reads_only_its_window() {
        let root = scratch();
        let proj = root.join("home/projects/demo");
        std::fs::create_dir_all(&proj).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let big = proj.join("sess-long.jsonl");
        let mut f = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&big).unwrap());
        let block: String = (0..1024).map(|i| line(i, now - 30.0 * 24.0 * HOUR)).collect();
        let mut written = 0u64;
        while written < (64 << 20) {
            f.write_all(block.as_bytes()).unwrap();
            written += block.len() as u64;
        }
        let fresh: String = (0..3600).map(|i| line(1_000_000 + i, now - 3600.0 + i as f64)).collect();
        f.write_all(fresh.as_bytes()).unwrap();
        drop(f);
        for i in 0..200 {
            let p = proj.join(format!("old-{i}.jsonl"));
            std::fs::write(&p, (0..50).map(|j| line(2_000_000 + i * 50 + j, now - 72.0 * HOUR)).collect::<String>()).unwrap();
            set_old(&p);
        }
        std::fs::write(root.join("settings.json"), json!({"seatconfig.claude_homes": [root.join("home").to_string_lossy()]}).to_string()).unwrap();
        let s = Settings::load(&root).unwrap();
        let mut r = Reading::new(&root);
        let mut total = 0;
        for _ in 0..20 {
            let (got, caught_up) = r.refresh(&root, &s, now);
            total += got;
            if caught_up { break; }
        }
        let fold = r.fold.as_ref().unwrap();
        assert!(total < 16_000_000, "a cold read of {written} B of old lines and 1 h of new ones read {total} B");
        assert!(total >= fresh.len() as u64, "it read the new hour: {total} < {}", fresh.len());
        assert_eq!(fold.ids.len(), 3600, "every request of the hour counted once, none older");
        assert_eq!(fold.cursors.len(), 1, "only the transcript it read keeps a cursor");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn passes_over_an_unchanged_corpus_leave_the_fold_the_same_size() {
        let root = scratch();
        let proj = root.join("home/projects/demo");
        std::fs::create_dir_all(proj.join("sess-a/subagents")).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        std::fs::write(proj.join("sess-a.jsonl"), (0..50).map(|i| line(i, now - 600.0 + i as f64)).collect::<String>()).unwrap();
        for a in 0..20 {
            std::fs::write(proj.join(format!("sess-a/subagents/agent-a{a}.jsonl")), (0..10).map(|i| line(1000 + a * 10 + i, now - 300.0)).collect::<String>()).unwrap();
        }
        std::fs::write(root.join("settings.json"), json!({"seatconfig.claude_homes": [root.join("home").to_string_lossy()]}).to_string()).unwrap();
        let s = Settings::load(&root).unwrap();
        let mut r = Reading::new(&root);
        let sizes = |r: &Reading| { let f = r.fold.as_ref().unwrap(); (f.cursors.len(), f.ids.len(), f.agents.len(), f.meta.len(), f.buckets.len()) };
        r.refresh(&root, &s, now);
        let first = sizes(&r);
        assert_eq!(first.0, 21, "one offset a transcript");
        for k in 1..=50 {
            let (got, caught_up) = r.refresh(&root, &s, now + k as f64);
            assert!(caught_up && got == 0, "an unchanged corpus reads nothing: pass {k} read {got}");
            assert_eq!(sizes(&r), first, "pass {k} over an unchanged corpus grew the fold");
        }
        std::fs::remove_file(proj.join("sess-a/subagents/agent-a0.jsonl")).unwrap();
        r.refresh(&root, &s, now + 60.0);
        assert_eq!(sizes(&r).0, 20, "a transcript gone from the homes takes its offset with it");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Live hot21: `agentcost.retain_h=1` held 261,526 stale cursors (98.1 MiB census, 64.5 MiB ckpt, 100% of sampled
    /// files older than 1h), `backlog` held all 434k historical paths, and `delivered`/`session_seat` never pruned.
    /// Every cursor whose file mtime is older than `floor` must be evicted (including on checkpoint resume), `backlog`
    /// must hold only in-window transcripts, and `delivered` / `session_seat` must stay bounded.
    #[test]
    fn stale_cursors_backlog_and_delivered_are_evicted_past_retention() {
        let root = scratch();
        let proj = root.join("home/projects/demo");
        std::fs::create_dir_all(proj.join("sess-fresh/subagents")).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let fresh = proj.join("sess-fresh.jsonl");
        std::fs::write(&fresh, (0..10).map(|i| line(i, now - 120.0 + i as f64)).collect::<String>()).unwrap();
        let helper = proj.join("sess-fresh/subagents/agent-h1.jsonl");
        let h_lines = format!(
            "{}\n{}\n",
            json!({"type": "assistant", "timestamp": iso(now - 90.0), "message": {"id": "h-1", "model": "claude-sonnet-4-5",
                "usage": {"input_tokens": 1, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 0, "output_tokens": 3}}}),
            json!({"type": "assistant", "timestamp": iso(now - 60.0), "message": {"id": "h-2", "model": "claude-opus-4-5",
                "usage": {"input_tokens": 1, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 0, "output_tokens": 3}}}),
        );
        std::fs::write(&helper, h_lines).unwrap();
        // Plant 150 old transcripts (mtime << now - 1h) and pre-populate a checkpoint with cursors for all 150.
        let mut stale_fold = Fold { retain_s: HOUR, ..Fold::default() };
        for i in 0..150 {
            let p = proj.join(format!("old-{i}.jsonl"));
            std::fs::write(&p, line(1000 + i, now - 72.0 * HOUR)).unwrap();
            set_old(&p);
            let st = std::fs::metadata(&p).unwrap();
            stale_fold.cursors.insert(
                p.to_string_lossy().into_owned(),
                (st.dev(), st.ino(), st.len(), format!("old-{i}"), LEAD.into()),
            );
        }
        let payload = stale_fold.to_bytes().unwrap();
        checkpoint::save(&root.join("folds/agentcost.ckpt"), "fleetd-planner::agentcost", &[], &payload).unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({"seatconfig.claude_homes": [root.join("home").to_string_lossy()], "agentcost.retain_h": 1}).to_string(),
        )
        .unwrap();
        let s = Settings::load(&root).unwrap();
        let mut r = Reading::new(&root);
        let (_, caught_up) = r.refresh(&root, &s, now);
        assert!(caught_up);
        assert_eq!(
            r.fold.as_ref().unwrap().cursors.len(),
            2,
            "all 150 stale checkpoint cursors (mtime < floor) must be evicted on refresh"
        );
        let ckpt = checkpoint::load(&root.join("folds/agentcost.ckpt")).unwrap();
        let reloaded = Fold::from_bytes(&ckpt.payload, HOUR).unwrap();
        assert_eq!(reloaded.cursors.len(), 2, "shrunk checkpoint must drop evicted stale cursors");

        // Record a delivered switch and verify it is pruned once the agent ages past retain_s.
        let tell: Tell = Arc::new(|_, _, _| Ok(()));
        let lead: Lead = Arc::new(|| Some("seat-a".into()));
        let (told, _) = r.sense(&s, now, Some(&lead), Some(&tell));
        assert_eq!(told, 1);
        assert_eq!(r.delivered.len(), 1);
        let (_, caught_up) = r.refresh(&root, &s, now + 2.0 * HOUR);
        assert!(caught_up);
        assert_eq!(
            r.fold.as_ref().unwrap().cursors.len(),
            0,
            "fresh transcripts aged past retain_s must drop their cursors"
        );
        assert!(r.delivered.is_empty(), "delivered switches for expired agents must be pruned");

        // Backlog during a sliced read must not retain old (mtime < floor) transcripts.
        let big = proj.join("sess-big.jsonl");
        let n = (SLICE_BYTES as usize) / 1024 + 2048;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&big).unwrap());
        for i in 0..n {
            f.write_all(line(10_000 + i, now - 120.0 + i as f64 * 1e-4).as_bytes()).unwrap();
        }
        drop(f);
        let mut r2 = Reading::new(&root);
        let (_, caught_up) = r2.refresh(&root, &s, now);
        assert!(!caught_up, "a single slice must cut a fresh transcript longer than SLICE_BYTES");
        let backlog_len = r2.backlog.as_ref().expect("cut read keeps backlog").0.len();
        assert!(
            backlog_len <= 3,
            "backlog must only hold in-window transcripts, not 150 old ones: got {backlog_len}"
        );
        // session_seat must stay bounded at SESSION_SEAT_MAX.
        let flood: BTreeMap<String, String> = (0..SESSION_SEAT_MAX + 500)
            .map(|i| (format!("sess-{i:05}"), "seat-a".into()))
            .collect();
        r2.record_sessions(flood);
        assert!(
            r2.session_seat.len() <= SESSION_SEAT_MAX,
            "session_seat must stay bounded: {}",
            r2.session_seat.len()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pass_drains_multi_slice_backlog_without_waiting_refresh_s() {
        let root = scratch();
        let proj = root.join("home/projects/demo");
        std::fs::create_dir_all(&proj).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let big = proj.join("sess-big.jsonl");
        let n = (SLICE_BYTES as usize) / 1024 + 2048;
        let mut f = std::io::BufWriter::new(std::fs::File::create(&big).unwrap());
        for i in 0..n {
            f.write_all(line(i, now - 120.0 + i as f64 * 1e-4).as_bytes()).unwrap();
        }
        drop(f);
        let size = std::fs::metadata(&big).unwrap().len();
        std::fs::write(
            root.join("settings.json"),
            json!({
                "seatconfig.claude_homes": [root.join("home").to_string_lossy()],
                "agentcost.retain_h": 1,
                "agentcost.refresh_s": 3600
            })
            .to_string(),
        )
        .unwrap();
        let reading = Arc::new(Mutex::new(Reading::new(&root)));
        let bones = fleetd_bones::Bones::start(&root).expect("bones start");
        bones
            .mount(
                PASS_ID,
                fleetd_bones::clock::Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: true,
                    doc: PASS_DOC.into(),
                    body: Box::new(Pass::new(&root, Arc::clone(&reading))),
                },
            )
            .expect("mount agentcost pass");
        const STALL: Duration = Duration::from_secs(60);
        let mut seen = None;
        let mut since = std::time::Instant::now();
        let drained = loop {
            {
                let r = hold(&reading);
                let read = r.fold.as_ref().map(|f| f.bytes_read);
                if r.backlog.is_none() && read.is_some_and(|b| b >= size) {
                    break true;
                }
                if read != seen {
                    (seen, since) = (read, std::time::Instant::now());
                } else if since.elapsed() > STALL {
                    break false;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        bones.stop();
        let r = hold(&reading);
        assert!(
            drained,
            "Pass with refresh_s=3600 stalled {}s with backlog pinned instead of waking on SLICE_PAUSE: behind={} backlog_some={} bytes_read={:?}/{size}",
            STALL.as_secs(),
            r.behind,
            r.backlog.is_some(),
            r.fold.as_ref().map(|f| f.bytes_read),
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prod_panic_audit_serve_handles_multibyte_utf8_model_over_34_bytes() {
        let root = scratch();
        let proj = root.join("home/projects/demo");
        std::fs::create_dir_all(&proj).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let model = format!("a{}", "é".repeat(20));
        let rec = format!(
            "{}\n",
            json!({
                "type": "assistant",
                "timestamp": iso(now - 60.0),
                "message": {
                    "id": "m-utf8-1",
                    "model": model,
                    "usage": {"input_tokens": 10, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0, "output_tokens": 5}
                }
            })
        );
        std::fs::write(proj.join("sess-utf8.jsonl"), rec).unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({"seatconfig.claude_homes": [root.join("home").to_string_lossy()]}).to_string(),
        )
        .unwrap();
        let mut r = Reading::new(&root);
        let ans = r.serve(&root, &[], now);
        assert_eq!(ans.rc, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testsupport/thread_io.rs"));

    /// Hub Phase 5 regression + A/B `/proc/thread-self/io` proof:
    /// 15 Claude homes whose `projects` symlink to one canonical `projects/` dir must list and read
    /// each transcript ONCE (not 15x), and resuming from a legacy 15x symlink-duplicated checkpoint
    /// must collapse to 1 cursor with 0 bytes re-read.
    #[test]
    fn p5_symlinked_projects_read_once_and_collapse_legacy_checkpoint() {
        let root = scratch();
        let real_home = root.join("home-0");
        let real_proj = real_home.join("projects/demo");
        std::fs::create_dir_all(&real_proj).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();

        // Seed a ~3 MiB transcript inside the 1h retention window.
        let transcript = real_proj.join("sess-shared.jsonl");
        let mut f = std::io::BufWriter::new(std::fs::File::create(&transcript).unwrap());
        for i in 0..3000usize {
            f.write_all(line(i, now - 600.0 + i as f64 * 0.1).as_bytes()).unwrap();
        }
        drop(f);
        let file_size = std::fs::metadata(&transcript).unwrap().len();
        assert!(file_size > 2_500_000, "transcript must be multi-MB: {file_size}");

        // Mirror the live hub layout: 15 homes all symlinking `projects -> home-0/projects`.
        let mut homes = vec![real_home.to_string_lossy().into_owned()];
        for k in 1..15usize {
            let h = root.join(format!("home-{k}"));
            std::fs::create_dir_all(&h).unwrap();
            std::os::unix::fs::symlink(real_home.join("projects"), h.join("projects")).unwrap();
            homes.push(h.to_string_lossy().into_owned());
        }
        std::fs::write(
            root.join("settings.json"),
            json!({"seatconfig.claude_homes": homes, "agentcost.retain_h": 1}).to_string(),
        )
        .unwrap();
        let s = Settings::load(&root).unwrap();

        let mut r = Reading::new(&root);
        let (r0, s0) = thread_io();
        let (got, caught_up) = r.refresh(&root, &s, now);
        let (r1, s1) = thread_io();
        let rchar_delta = r1.saturating_sub(r0);
        let syscr_delta = s1.saturating_sub(s0);
        eprintln!("AB_AGENTCOST: file_size={file_size} (15x={}) got={got} rchar={rchar_delta} syscr={syscr_delta}", file_size * 15);

        assert!(caught_up, "3 MiB transcript must finish in one slice");
        assert_eq!(got, file_size, "must read transcript 1x ({file_size} B), not 15x: got {got}");
        assert_eq!(
            r.fold.as_ref().unwrap().cursors.len(),
            1,
            "must hold exactly 1 canonical cursor across 15 symlinked homes"
        );
        assert!(
            rchar_delta < file_size * 2,
            "15 symlinked homes must not multiply rchar 15x: rchar={rchar_delta} syscr={syscr_delta} file_size={file_size}"
        );

        // Legacy checkpoint upgrade proof: seed a checkpoint with 15 symlink-aliased cursors for the same inode.
        let st = std::fs::metadata(&transcript).unwrap();
        let mut legacy = Fold { retain_s: HOUR, ..Fold::default() };
        for (idx, h) in homes.iter().enumerate() {
            let p = PathBuf::from(h).join("projects/demo/sess-shared.jsonl");
            let off = if idx == 7 { st.len() } else { st.len() / 2 };
            legacy.cursors.insert(
                p.to_string_lossy().into_owned(),
                (st.dev(), st.ino(), off, "sess-shared".into(), LEAD.into()),
            );
        }
        let payload = legacy.to_bytes().unwrap();
        checkpoint::save(&root.join("folds/agentcost.ckpt"), "fleetd-planner::agentcost", &[], &payload).unwrap();

        let mut resumed = Reading::new(&root);
        let (rr0, rs0) = thread_io();
        let (got_resumed, caught_up_resumed) = resumed.refresh(&root, &s, now + 1.0);
        let (rr1, rs1) = thread_io();
        assert!(caught_up_resumed);
        assert_eq!(got_resumed, 0, "collapsing legacy 15x cursors keeping max offset must re-read 0 bytes");
        assert_eq!(
            resumed.fold.as_ref().unwrap().cursors.len(),
            1,
            "legacy 15x checkpoint cursors must collapse to 1 canonical cursor"
        );
        assert!(
            rr1.saturating_sub(rr0) < 256_000,
            "collapsed legacy resume must read <256 KiB (rchar={}, syscr={})",
            rr1.saturating_sub(rr0),
            rs1.saturating_sub(rs0)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_packed_session_and_its_packed_subagents_are_read_not_skipped_in_silence() {
        let root = scratch();
        let proj = root.join("home/projects/demo");
        std::fs::create_dir_all(proj.join("sess-a/subagents")).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let pack = |path: PathBuf, rows: Vec<String>| {
            std::fs::write(path.with_extension("jsonl.zst"), fleetd_infra::transcript::stored_frame(rows.join("").as_bytes())).unwrap();
        };
        pack(proj.join("sess-a.jsonl"), (0..3).map(|i| line(i, now - 600.0 + i as f64)).collect());
        pack(proj.join("sess-a/subagents/agent-a0.jsonl"), (0..2).map(|i| line(100 + i, now - 300.0 + i as f64)).collect());
        std::fs::write(root.join("settings.json"), json!({"seatconfig.claude_homes": [root.join("home").to_string_lossy()]}).to_string()).unwrap();
        let s = Settings::load(&root).unwrap();
        let mut r = Reading::new(&root);
        r.refresh(&root, &s, now);
        let fold = r.fold.as_ref().expect("the fold ran");
        assert_eq!(fold.cursors.len(), 2, "one offset each for the packed session and its packed sub-agent");
        assert_eq!(fold.ids.len(), 5, "every request line inside the packed files counts");
        assert!(fold.failures.is_empty(), "nothing failed: {:?}", fold.failures);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn every_clamps_huge_refresh_setting() {
        let mut doc = serde_json::Map::new();
        doc.insert("agentcost.refresh_s".into(), json!(1e30));
        let d = every(&Settings::from_doc(doc));
        assert!(d <= Duration::from_secs(86_400), "every must clamp huge refresh_s, got {d:?}");
    }

    #[test]
    fn token_sums_saturate_instead_of_overflow_panicking() {
        let v = tokens_of(&[1, 0, 0, 0, u64::MAX, 1, 0]);
        assert_eq!(v["cache_write"].as_u64(), Some(u64::MAX));

        let mut fold = Fold::default();
        fold.add_agent(Path::new("/nonexistent/agent-a1.jsonl"), "a1", "s1", "claude-opus-4", 100.0, [1, 1, 1, 0, 0, 0, 0]);
        fold.add_agent(Path::new("/nonexistent/agent-a1.jsonl"), "a1", "s1", "claude-sonnet-4", 101.0, [1, u64::MAX, u64::MAX, 0, 0, 0, 0]);
        fold.add_agent(Path::new("/nonexistent/agent-a1.jsonl"), "a1", "s1", "claude-sonnet-4", 102.0, [1, 1, 1, 0, 0, 0, 0]);
        assert_eq!(fold.agents["a1"].since[1], u64::MAX);
    }

    #[test]
    fn what_if_respects_cache_lifetime_s_and_serve_bounded_respects_read_wall_s() {
        let dir = std::env::temp_dir().join(format!("g5-agentcost-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let proj = dir.join("home/projects/demo");
        std::fs::create_dir_all(&proj).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let ts = UtcTimestamp::from_unix_parts(now.floor() as i64, 0).unwrap().format_utc_seconds();
        let row = json!({
            "type": "assistant",
            "timestamp": ts,
            "message": {
                "id": "m-1",
                "model": "claude-opus-5-5",
                "usage": {
                    "input_tokens": 1000,
                    "cache_read_input_tokens": 9000,
                    "cache_creation_input_tokens": 0,
                    "output_tokens": 100
                }
            }
        });
        std::fs::write(proj.join("sess-abc.jsonl"), format!("{row}\n")).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({
                "seatconfig.claude_homes": [dir.join("home").display().to_string()]
            }).to_string(),
        ).unwrap();

        let mut r = Reading::new(&dir);
        let warm = r.serve(&dir, &["what-if".into(), "sess-abc".into(), "--idle-s".into(), "60".into()], now);
        assert_eq!(warm.rc, 0);
        assert!(warm.lines[0].contains("cache-read"), "{:?}", warm.lines);

        let cold_1h = r.serve(&dir, &["what-if".into(), "sess-abc".into(), "--idle-s".into(), "4000".into()], now);
        assert_eq!(cold_1h.rc, 0);
        assert!(cold_1h.lines[0].contains("cache-write-1h"), "{:?}", cold_1h.lines);

        // Busy fold lock honors the wall bound
        let shared = Arc::new(Mutex::new(r));
        let _held = shared.lock().unwrap();
        let busy = serve_bounded_with_wall(&shared, &dir, &[], now, 1.0);
        assert_eq!(busy.rc, 0);
        assert!(busy.lines[0].contains("still running; ask again"), "{:?}", busy.lines);
        drop(_held);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
