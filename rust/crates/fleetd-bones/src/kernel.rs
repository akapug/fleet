
use crate::clock::{add_instant, add_system_time, hold, Body, Ctx, Input, Outcome};
use fleetd_infra::fs::LockGuard;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Open,
    Discharged,
    Breached,
}

/// What a discharge answers: the ground it holds on (discharged), none (not yet), or why it could not read.
pub type Discharge = Box<dyn FnMut(SystemTime) -> Result<Option<String>, String> + Send>;

pub type Went = Box<dyn FnMut(SystemTime) -> Option<String> + Send>;

/// A duty another seat or job owes, held to a deadline.
pub struct Obligation {
    pub id: String,
    pub owner: String,
    pub deadline: SystemTime,
    pub remedy: String,
    pub args: Value,
    pub why: String,
    /// A missed deadline does not end the duty: its discharge is still read, its remedy is not run again.
    pub keep_breached: bool,
    pub revisable: Option<Went>,
    pub inputs: Vec<Input>,
    pub discharge: Discharge,
}

/// A remedy's answer.
pub enum Answer {
    Done(String),
    Retry {
        why: String,
        after: Duration,
    },
}

/// What a remedy is handed about the obligation it settles.
pub struct Breach<'a> {
    pub id: &'a str,
    pub owner: &'a str,
    pub args: &'a Value,
    pub why: &'a str,
}

pub type RemedyFn = Box<dyn FnMut(&Breach) -> Answer + Send>;

/// A mounted remedy and whether running it twice has one effect (idempotent).
type Mounted = (Arc<Mutex<RemedyFn>>, bool);

/// The obligations as readers see them (`fleet q obligations`).
#[derive(Clone, Debug)]
pub struct Held {
    pub owner: String,
    pub deadline: SystemTime,
    pub opened_at: SystemTime,
    pub remedy: String,
    pub why: String,
    pub state: State,
    pub closed_at: Option<SystemTime>,
    pub result: Option<String>,
}

/// Maximum number of evictable `done` outcomes held in RAM (`Kernel::outcomes`); older `done`
/// outcomes remain durable in `bones-outcomes.jsonl` and are caught via `EvictedBloom` on lookup.
const MAX_CACHED_OUTCOMES: usize = 2_048;

/// Compact in-memory projection of one outcome row (replaces storing a full `serde_json::Value` map).
#[derive(Clone, Debug)]
struct RecordedOutcome {
    done: bool,
    at: Option<f64>,
    result: Option<String>,
}

impl RecordedOutcome {
    fn from_row(row: &Value) -> Self {
        let done = row["phase"].as_str() == Some("done");
        Self {
            done,
            at: row["at"].as_f64(),
            result: if done {
                row["result"].as_str().map(str::to_owned)
            } else {
                None
            },
        }
    }
}

/// Fixed 32 KiB Bloom filter (262,144 bits, 4 SHA-256 probes) for evicted `done` outcome keys so
/// brand-new breaches pay zero disk I/O while evicted historical keys always fall back to disk.
struct EvictedBloom {
    bits: Box<[u64; 4096]>,
    any: bool,
}

impl EvictedBloom {
    fn new() -> Self {
        Self {
            bits: Box::new([0u64; 4096]),
            any: false,
        }
    }

    fn probes(id: &str, remedy: &str) -> [usize; 4] {
        let d = fleetd_infra::crypto::sha256(&[id.as_bytes(), b"\0", remedy.as_bytes()]);
        let mask = (4096 * 64) - 1;
        [
            (u32::from_le_bytes([d[0], d[1], d[2], d[3]]) as usize) & mask,
            (u32::from_le_bytes([d[4], d[5], d[6], d[7]]) as usize) & mask,
            (u32::from_le_bytes([d[8], d[9], d[10], d[11]]) as usize) & mask,
            (u32::from_le_bytes([d[12], d[13], d[14], d[15]]) as usize) & mask,
        ]
    }

    fn insert(&mut self, id: &str, remedy: &str) {
        self.any = true;
        for bit in Self::probes(id, remedy) {
            self.bits[bit >> 6] |= 1u64 << (bit & 63);
        }
    }

    fn may_contain(&self, id: &str, remedy: &str) -> bool {
        if !self.any {
            return false;
        }
        Self::probes(id, remedy)
            .into_iter()
            .all(|bit| (self.bits[bit >> 6] & (1u64 << (bit & 63))) != 0)
    }
}

struct OutcomesCache {
    rows: HashMap<(String, String), RecordedOutcome>,
    evicted: EvictedBloom,
    /// Newest durable `done` outcome per remedy name: `(at_s, obligation_id, result)`.
    /// Kept across cache eviction and populated on `Kernel::open` so `fleet jobs list`
    /// survives in-place handovers without extra disk scans.
    latest_by_remedy: HashMap<String, (f64, String, Option<String>)>,
}

impl OutcomesCache {
    fn new(rows: HashMap<(String, String), RecordedOutcome>, cap: usize) -> Self {
        let mut latest_by_remedy: HashMap<String, (f64, String, Option<String>)> = HashMap::new();
        for ((id, remedy), row) in &rows {
            if !row.done {
                continue;
            }
            let at = row.at.unwrap_or(0.0);
            if latest_by_remedy.get(remedy).is_none_or(|cur| at >= cur.0) {
                latest_by_remedy.insert(remedy.clone(), (at, id.clone(), row.result.clone()));
            }
        }
        let mut cache = Self {
            rows,
            evicted: EvictedBloom::new(),
            latest_by_remedy,
        };
        cache.evict_to(cap, cap, &HashSet::new());
        cache
    }

    /// Evict oldest `done` entries whose obligation id is not in `active_ids` when evictable count
    /// exceeds `trigger`, reducing down to `target`. Un-completed `intent` rows are never evicted.
    fn evict_to(&mut self, trigger: usize, target: usize, active_ids: &HashSet<String>) {
        if self.rows.len() <= trigger {
            return;
        }
        let mut evictable: Vec<(f64, (String, String))> = self
            .rows
            .iter()
            .filter(|((id, _), row)| row.done && !active_ids.contains(id))
            .map(|(k, row)| (row.at.unwrap_or(f64::NEG_INFINITY), k.clone()))
            .collect();
        if evictable.len() <= trigger {
            return;
        }
        evictable.sort_by(|a, b| a.0.total_cmp(&b.0));
        let drop_n = evictable.len().saturating_sub(target);
        for (_, key) in evictable.into_iter().take(drop_n) {
            self.evicted.insert(&key.0, &key.1);
            self.rows.remove(&key);
        }
        if self.rows.capacity() > self.rows.len().max(trigger).saturating_mul(2) {
            self.rows.shrink_to_fit();
        }
    }

    /// The cache's heap: its table, each key's and result's text, and the evicted keys' bloom words.
    fn heap_bytes(&self) -> usize {
        let table = self.rows.capacity()
            * (std::mem::size_of::<((String, String), RecordedOutcome)>() + 1);
        let inner: usize = self
            .rows
            .iter()
            .map(|((id, rem), row)| {
                id.capacity() + rem.capacity() + row.result.as_ref().map_or(0, String::capacity)
            })
            .sum();
        table + inner + std::mem::size_of::<[u64; 4096]>()
    }
}

/// The remedies, the outcome record and the obligations' public state, shared by every settle job.
pub struct Kernel {
    pub held: Mutex<BTreeMap<String, Held>>,
    remedies: Mutex<HashMap<String, Mounted>>,
    outcomes: Mutex<OutcomesCache>,
    path: PathBuf,
    /// Remedies the ledger registers, with the duty that owns each body.
    registered: HashMap<String, Option<u8>>,
    /// How long an append waits on another writer of the record, and its retry step.
    lock_wait: (Duration, Duration),
    /// Shared `say(kind, about, to, text, still)` notice ledger beside `bones-outcomes.jsonl`.
    say: crate::say::SayBook,
}

impl Kernel {
    pub fn open(
        path: PathBuf,
        registered: HashMap<String, Option<u8>>,
        lock_wait: (Duration, Duration),
    ) -> Kernel {
        let say_path = path.parent().unwrap_or_else(|| Path::new(".")).join(crate::say::SAY_FILE);
        Kernel {
            held: Mutex::new(BTreeMap::new()),
            remedies: Mutex::new(HashMap::new()),
            outcomes: Mutex::new(OutcomesCache::new(load(&path), MAX_CACHED_OUTCOMES)),
            path,
            registered,
            lock_wait,
            say: crate::say::SayBook::at_file(say_path, lock_wait),
        }
    }

    /// Shared `say` ledger handle owned by this kernel.
    pub fn say_book(&self) -> crate::say::SayBook {
        self.say.clone()
    }

    pub fn say(
        &self,
        kind: &str,
        about: &str,
        to: &str,
        text: &str,
        still: &crate::say::Still,
        deliver: impl FnMut(&crate::say::Delivery<'_>) -> Result<(), String>,
    ) -> Result<crate::say::SayOutcome, String> {
        self.say.say(kind, about, to, text, still, deliver)
    }

    #[cfg(test)]
    fn outcomes_len(&self) -> usize {
        hold(&self.outcomes).rows.len()
    }

    #[cfg(test)]
    fn outcomes_heap_bytes(&self) -> usize {
        hold(&self.outcomes).heap_bytes()
    }

    pub fn remedy(&self, name: &str, idempotent: bool, f: RemedyFn) -> Result<(), String> {
        let mut r = hold(&self.remedies);
        if r.contains_key(name) {
            return Err(format!("remedy {name} is mounted already"));
        }
        r.insert(name.to_string(), (Arc::new(Mutex::new(f)), idempotent));
        Ok(())
    }

    pub fn has_remedy(&self, name: &str) -> bool {
        hold(&self.remedies).contains_key(name)
    }

    /// Newest durable `done` outcome recorded for each remedy name across handovers and cache evictions.
    pub(crate) fn latest_remedy_outcomes(&self) -> BTreeMap<String, (f64, String, Option<String>)> {
        hold(&self.outcomes)
            .latest_by_remedy
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Prune closed obligations older than `retain`; a kept breach is a duty still, never history.
    /// Also bounds the in-memory `done` outcome cache while preserving all active and `intent` rows.
    pub fn prune(&self, retain: Duration) {
        let cut = SystemTime::now().checked_sub(retain).unwrap_or(UNIX_EPOCH);
        let active_ids: HashSet<String> = {
            let mut held = hold(&self.held);
            held.retain(|_, h| h.state == State::Open || h.closed_at.is_none_or(|at| at >= cut));
            held.keys().cloned().collect()
        };
        hold(&self.outcomes).evict_to(MAX_CACHED_OUTCOMES, MAX_CACHED_OUTCOMES, &active_ids);
    }

    fn lookup_outcome(&self, id: &str, remedy: &str) -> Option<RecordedOutcome> {
        let key = (id.to_string(), remedy.to_string());
        let check_disk = {
            let cache = hold(&self.outcomes);
            if let Some(row) = cache.rows.get(&key) {
                return Some(row.clone());
            }
            cache.evicted.may_contain(id, remedy)
        };
        if check_disk {
            lookup_on_disk(&self.path, id, remedy)
        } else {
            None
        }
    }

    fn record(
        &self,
        id: &str,
        remedy: &str,
        phase: &str,
        (why, result): (Option<&str>, Option<&str>),
        at: SystemTime,
    ) -> bool {
        let mut row =
            json!({"id": id, "remedy": remedy, "phase": phase, "result": result, "at": secs(at)});
        if let Some(why) = why {
            row["why"] = why.into();
        }
        let key = (id.to_string(), remedy.to_string());
        let needs_evict = {
            let mut cache = hold(&self.outcomes);
            if phase == "retry" {
                cache.rows.remove(&key);
            } else {
                let recorded = RecordedOutcome::from_row(&row);
                if recorded.done {
                    let at_s = recorded.at.unwrap_or(0.0);
                    if cache
                        .latest_by_remedy
                        .get(remedy)
                        .is_none_or(|cur| at_s >= cur.0)
                    {
                        cache
                            .latest_by_remedy
                            .insert(remedy.to_string(), (at_s, id.to_string(), recorded.result.clone()));
                    }
                }
                cache.rows.insert(key, recorded);
            }
            cache.rows.len() > MAX_CACHED_OUTCOMES
        };
        if needs_evict {
            let active_ids: HashSet<String> = hold(&self.held).keys().cloned().collect();
            let target = MAX_CACHED_OUTCOMES - (MAX_CACHED_OUTCOMES / 8);
            hold(&self.outcomes).evict_to(MAX_CACHED_OUTCOMES, target, &active_ids);
        }
        append(&self.path, &row, self.lock_wait).is_ok()
    }
}

/// The settle job of one obligation.
pub struct Settle {
    pub kernel: Arc<Kernel>,
    pub id: String,
    pub owner: String,
    pub remedy: String,
    pub args: Value,
    pub why: String,
    pub keep_breached: bool,
    pub revisable: Option<Went>,
    pub deadline: SystemTime,
    pub discharge: Discharge,
    /// Times this resident has run the remedy for this obligation (a `Retry` runs it again).
    pub tries: u32,
}

impl Settle {
    /// One line on the resident's stderr, its journal.
    fn say(&self, text: &str) {
        eprintln!("fleetd-bones: {} {}", self.id, text.replace('\n', " "));
    }

    fn set(&self, ctx: &mut Ctx, state: State, result: Option<String>, event: &str) {
        let now = ctx.now;
        if let Some(h) = hold(&self.kernel.held).get_mut(&self.id) {
            h.state = state;
            h.closed_at = (state != State::Open).then_some(now);
            h.result = result.clone();
            h.deadline = self.deadline;
        }
        if !event.is_empty() {
            ctx.emit(
                event,
                &self.id,
                json!({"id": self.id, "remedy": self.remedy, "result": result}),
            );
        }
    }

    fn state(&self) -> State {
        hold(&self.kernel.held)
            .get(&self.id)
            .map_or(State::Open, |h| h.state)
    }

    fn wait_for_deadline(&self, ctx: &mut Ctx) {
        if let Ok(left) = self.deadline.duration_since(ctx.now) {
            ctx.wake_in(left);
        }
    }

    fn breach(&mut self, ctx: &mut Ctx) {
        let now = ctx.now;
        let held_row = self.kernel.lookup_outcome(&self.id, &self.remedy);
        let mounted = hold(&self.kernel.remedies).get(&self.remedy).cloned();
        let idempotent = mounted.as_ref().is_some_and(|(_, i)| *i);
        let result = match (held_row, mounted) {
            (Some(row), _) if row.done => {
                format!(
                    "{} (on record since {}; not run again)",
                    row.result.as_deref().unwrap_or("?"),
                    clock_hm(row.at)
                )
            }
            (Some(_), _) if !idempotent => {
                let r = format!(
                    "UNKNOWN: {}'s intent is on record with no outcome; not run again",
                    self.remedy
                );
                self.kernel
                    .record(&self.id, &self.remedy, "done", (None, Some(&r)), now);
                format!("{r} [page owed: chat delivery is not bound in fleet 0.1 yet]")
            }
            (_, None) => {
                // Nothing ran and nothing is recorded, so a start with the remedy mounted runs it.
                let duty = self.kernel.registered.get(&self.remedy).copied().flatten();
                Outcome::NotImplemented(duty)
                    .text()
                    .replace("this body", &format!("remedy {}", self.remedy))
            }
            (_, Some((f, _))) => {
                self.tries = self.tries.saturating_add(1);
                self.say(&format!("breached ({}): try {} runs remedy {}", self.why, self.tries, self.remedy));
                self.kernel
                    .record(&self.id, &self.remedy, "intent", (Some(&self.why), None), now);
                let breach = Breach {
                    id: &self.id,
                    owner: &self.owner,
                    args: &self.args,
                    why: &self.why,
                };
                let answer =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (hold(&f))(&breach)))
                        .unwrap_or_else(|_| Answer::Done("remedy failed: it panicked".into()));
                match answer {
                    Answer::Retry { why, after } => {
                        self.kernel
                            .record(&self.id, &self.remedy, "retry", (None, Some(&why)), now);
                        self.deadline = add_system_time(now, after);
                        ctx.wake_in(after);
                        let r = format!("retry: {why}");
                        self.say(&format!("remedy {} said: {r}", self.remedy));
                        self.set(ctx, State::Open, Some(r), "obligation.retried");
                        return;
                    }
                    Answer::Done(text) => {
                        let text = if text.is_empty() {
                            "ran".to_string()
                        } else {
                            text
                        };
                        self.say(&format!("remedy {} said: {text}", self.remedy));
                        if !self
                            .kernel
                            .record(&self.id, &self.remedy, "done", (None, Some(&text)), now)
                        {
                            format!("{text} [outcome not recorded]")
                        } else {
                            text
                        }
                    }
                }
            }
        };
        self.set(ctx, State::Breached, Some(result), "obligation.breached");
    }
}

impl Body for Settle {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let before = self.state();
        let (ground, unreadable) = match (self.discharge)(ctx.now) {
            Ok(g) => (g, None),
            Err(e) => (None, Some(format!("discharge unreadable: {e}"))),
        };
        let due = ctx.now >= self.deadline;
        match (ground, before) {
            (Some(why), State::Discharged) => self.set(ctx, State::Discharged, Some(why), ""),
            (Some(why), _) => self.set(ctx, State::Discharged, Some(why), "obligation.discharged"),
            (None, State::Discharged) if self.revisable.is_some() => {
                let now = ctx.now;
                let went = self.revisable.as_mut().and_then(|w| w(now));
                let r = format!(
                    "discharge withdrawn: {}",
                    went.or(unreadable)
                        .unwrap_or_else(|| "its ground no longer holds".into())
                );
                if due {
                    self.set(ctx, State::Breached, Some(r), "obligation.breached");
                } else {
                    self.set(ctx, State::Open, Some(r), "obligation.reopened");
                    self.wait_for_deadline(ctx);
                }
            }
            (None, State::Open) if due => self.breach(ctx),
            (None, State::Open) => {
                if let Some(r) = unreadable {
                    if let Some(h) = hold(&self.kernel.held).get_mut(&self.id) {
                        h.result = Some(r);
                    }
                }
                self.wait_for_deadline(ctx);
            }
            (None, _) => {}
        }
        let after = self.state();
        let settled = match after {
            State::Open => false,
            State::Breached => !self.keep_breached,
            State::Discharged => self.revisable.is_none(),
        };
        if settled {
            ctx.retire();
        }
        if after == before {
            Outcome::Unchanged
        } else {
            Outcome::Changed
        }
    }
}

/// {(obligation id, remedy): its last row} from the outcome record; a retry row withdraws the intent before it. A line
/// that does not read is skipped (a torn last line after a crash).
fn load(path: &Path) -> HashMap<(String, String), RecordedOutcome> {
    let mut out = HashMap::new();
    let Ok(file) = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) else {
        return out;
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        let Ok(row) = fleetd_infra::json::decode::<Value>(&line) else {
            continue;
        };
        let (Some(id), Some(remedy)) = (row["id"].as_str(), row["remedy"].as_str()) else {
            continue;
        };
        let key = (id.to_string(), remedy.to_string());
        if row["phase"] == "retry" {
            out.remove(&key);
        } else {
            out.insert(key, RecordedOutcome::from_row(&row));
        }
    }
    out
}

/// Exact fallback lookup for a single `(id, remedy)` in the durable outcome ledger when evicted
/// from the bounded in-memory cache; respects `retry` withdrawals identically to [`load`].
fn lookup_on_disk(path: &Path, want_id: &str, want_remedy: &str) -> Option<RecordedOutcome> {
    // fail-open-allow: an absent bones-outcomes.jsonl holds no prior outcome for this key.
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let prefilter = !want_id
        .bytes()
        .any(|b| b == b'"' || b == b'\\' || b < 0x20);
    let mut found = None;
    loop {
        line.clear();
        let Ok(n) = reader.read_until(b'\n', &mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        if prefilter
            && std::str::from_utf8(&line).is_ok_and(|s| !s.contains(want_id))
        {
            continue;
        }
        let Ok(row) = fleetd_infra::json::decode::<Value>(&line) else {
            continue;
        };
        if row["id"].as_str() == Some(want_id) && row["remedy"].as_str() == Some(want_remedy) {
            if row["phase"] == "retry" {
                found = None;
            } else {
                found = Some(RecordedOutcome::from_row(&row));
            }
        }
    }
    found
}

/// One whole line, appended under the record's lock and synced, so two writers never interleave a row.
/// Shared with the loops ledger (`crate::loops::ratings::append_loop_row`).
pub(crate) fn append(
    path: &Path,
    row: &Value,
    (wait, poll): (Duration, Duration),
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut lock = path.to_path_buf().into_os_string();
    lock.push(".lock");
    let _guard = LockGuard::exclusive_until(&PathBuf::from(lock), add_instant(Instant::now(), wait), poll)?;
    let mut line = fleetd_infra::json::encode(row).map_err(std::io::Error::other)?;
    line.push(b'\n');
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    let mut f = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    f.write_all(&line)?;
    f.sync_data()
}

pub fn secs(at: SystemTime) -> f64 {
    at.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub fn clock_hm(at: Option<f64>) -> String {
    match at {
        Some(t) if t >= 0.0 => fleetd_infra::time::UtcTimestamp::from_unix_parts(t as i64, 0)
            .map_or_else(
                || "?".into(),
                |ts| format!("{}Z", &ts.format_utc_seconds()[11..16]),
            ),
        _ => "?".into(),
    }
}

/// The remedies the ledger registers (`timer:kernel:remedy:<name>`), with their body's duty.
pub fn registered_remedies(regs: &[crate::registry::Registration]) -> HashMap<String, Option<u8>> {
    regs.iter()
        .filter_map(|r| {
            r.id.strip_prefix("timer:kernel:remedy:")
                .map(|n| (n.to_string(), r.duty()))
        })
        .collect()
}

/// Ids already open in this kernel: an obligation opens once per id.
pub fn drop_discharged(k: &Kernel, id: &str) {
    let mut held = hold(&k.held);
    if held.get(id).is_some_and(|h| h.state == State::Discharged) {
        held.remove(id);
    }
}

pub fn is_open(k: &Kernel, id: &str) -> bool {
    hold(&k.held).contains_key(id)
}

fleetd_infra::heap_size!(Held; owner, remedy, why, result);

impl Kernel {
    /// The obligations held open (dropped as each settles) and the outcomes cached per (obligation, remedy): compact rows,
    /// at most `MAX_CACHED_OUTCOMES` settled ones beside the open intents; an evicted key is looked up on disk.
    pub fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::Reading;
        vec![
            Reading::new("bones.kernel.held", "kernel.rs:Kernel::held", "open obligations").read(&self.held, |r, held| r.of(held.len(), held)),
            Reading::new("bones.kernel.outcomes", "kernel.rs:Kernel::outcomes", "MAX_CACHED_OUTCOMES")
                .bound(MAX_CACHED_OUTCOMES)
                .read(&self.outcomes, |r, o| r.entries(o.rows.len()).bytes(o.heap_bytes() as u64)),
            self.say.census(),
        ]
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn outcomes_map_is_bounded_after_load_and_prune() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-kernel-outcomes-bound-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bones-outcomes.jsonl");
        let mut buf = String::new();
        for i in 0..3_000usize {
            let line = json!({
                "id": format!("ob-{i}"),
                "remedy": "rem",
                "phase": "done",
                "result": format!("ok-{i}"),
                "at": 1_700_000_000 + i,
            });
            buf.push_str(&line.to_string());
            buf.push('\n');
        }
        // Un-completed intent must never be evicted.
        let intent_line = json!({
            "id": "ob-intent",
            "remedy": "rem",
            "phase": "intent",
            "result": Value::Null,
            "at": 1_699_999_999,
        });
        buf.push_str(&intent_line.to_string());
        buf.push('\n');
        std::fs::write(&path, buf).unwrap();

        let k = Arc::new(Kernel::open(
            path,
            HashMap::new(),
            (Duration::from_secs(1), Duration::from_millis(10)),
        ));
        k.prune(Duration::from_secs(0));
        let held_outcomes = k.outcomes_len();
        assert!(
            held_outcomes <= MAX_CACHED_OUTCOMES + 1,
            "Kernel::outcomes must stay bounded (<= {} done + 1 intent), got {held_outcomes}",
            MAX_CACHED_OUTCOMES
        );
        assert!(
            k.outcomes_heap_bytes() < 768 * 1024,
            "compact bounded outcomes must stay < 768 KiB, got {} bytes",
            k.outcomes_heap_bytes()
        );

        // Un-completed intent stays resident in RAM.
        let intent = k.lookup_outcome("ob-intent", "rem").expect("intent retained");
        assert!(!intent.done);

        // Oldest evicted `done` outcome still resolves via Bloom + disk fallback and prevents re-run.
        let evicted = k.lookup_outcome("ob-0", "rem").expect("evicted done recovered");
        assert!(evicted.done);
        assert_eq!(evicted.result.as_deref(), Some("ok-0"));
        assert!(k.lookup_outcome("never-recorded", "rem").is_none());

        // Proves live Settle::breach never re-runs a remedy for an evicted historical outcome.
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_c = Arc::clone(&runs);
        k.remedy(
            "rem",
            false,
            Box::new(move |_| {
                runs_c.fetch_add(1, Ordering::SeqCst);
                Answer::Done("should-not-run".into())
            }),
        )
        .unwrap();
        let now = SystemTime::now();
        hold(&k.held).insert(
            "ob-0".into(),
            Held {
                owner: "seat".into(),
                deadline: now,
                opened_at: now,
                remedy: "rem".into(),
                why: "test".into(),
                state: State::Open,
                closed_at: None,
                result: None,
            },
        );
        let mut settle = Settle {
            kernel: Arc::clone(&k),
            id: "ob-0".into(),
            owner: "seat".into(),
            remedy: "rem".into(),
            args: json!({}),
            why: "test".into(),
            keep_breached: false,
            revisable: None,
            deadline: now,
            discharge: Box::new(|_| Ok(None)),
            tries: 0,
        };
        let mut ctx = Ctx::for_test(now);
        settle.breach(&mut ctx);
        assert_eq!(runs.load(Ordering::SeqCst), 0, "evicted done outcome must not re-run remedy");
        let res = hold(&k.held).get("ob-0").and_then(|h| h.result.clone()).unwrap_or_default();
        assert!(res.contains("ok-0 (on record since"), "unexpected breach result: {res}");

        // Continued recording stays strictly bounded.
        for i in 3_000..3_600usize {
            assert!(k.record(&format!("ob-{i}"), "rem", "done", (None, Some("fresh")), now));
        }
        assert!(
            k.outcomes_len() <= MAX_CACHED_OUTCOMES + 2,
            "outcomes grew past cap after 600 inserts: {}",
            k.outcomes_len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_refuses_symlink_target() {
        let dir = std::env::temp_dir().join(format!("fleet-kernel-append-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        let link = dir.join("bones-outcomes.jsonl");
        std::fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let res = append(&link, &json!({"id": "x", "remedy": "r", "phase": "done"}), (Duration::from_secs(1), Duration::from_millis(10)));
        let content = std::fs::read_to_string(&victim).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "append must refuse symlink target, got {res:?}");
        assert_eq!(content, "keep\n", "victim file must not be modified via symlink");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn settle_breach_retry_duration_max_does_not_overflow_deadline() {
        let dir = std::env::temp_dir().join(format!("g5-kernel-retry-max-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bones-outcomes.jsonl");
        let k = Arc::new(Kernel::open(
            path,
            HashMap::new(),
            (Duration::from_secs(1), Duration::from_millis(10)),
        ));
        k.remedy(
            "rem",
            true,
            Box::new(|_| Answer::Retry {
                why: "later".into(),
                after: Duration::MAX,
            }),
        )
        .unwrap();
        let now = SystemTime::now();
        hold(&k.held).insert(
            "ob-max".into(),
            Held {
                owner: "seat".into(),
                deadline: now,
                opened_at: now,
                remedy: "rem".into(),
                why: "test".into(),
                state: State::Open,
                closed_at: None,
                result: None,
            },
        );
        let mut settle = Settle {
            kernel: Arc::clone(&k),
            id: "ob-max".into(),
            owner: "seat".into(),
            remedy: "rem".into(),
            args: json!({}),
            why: "test".into(),
            keep_breached: false,
            revisable: None,
            deadline: now,
            discharge: Box::new(|_| Ok(None)),
            tries: 0,
        };
        let mut ctx = Ctx::for_test(now);
        settle.breach(&mut ctx);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(settle.deadline >= now);
    }

    #[test]
    fn append_duration_max_lock_wait_does_not_panic() {
        let dir = std::env::temp_dir().join(format!("g5-kernel-append-max-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bones-outcomes.jsonl");
        let res = append(
            &path,
            &json!({"id": "a", "remedy": "r", "phase": "done"}),
            (Duration::MAX, Duration::from_millis(10)),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_ok(), "append with Duration::MAX wait failed: {res:?}");
    }
}
