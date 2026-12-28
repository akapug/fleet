//! - `status`: one line. Entries recorded, the last head the witness kept and when, and the check's result in plain
//!   words: unaltered since witnessed, self-signed only (from entry N), or ALTERED at entry N (chain.rs).
//! - `digest`: what the agents did in a period, the record and a sorter's opinion shown apart (opinion.rs).

pub mod chain;
pub mod opinion;
pub mod receipt;
pub mod witness;

use chain::{report_words, Checker, Snapshot};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::notary_chain::{resolve_seat_log, SeatLogError};
use fleetd_infra::pyjson::{self, PyJson};
use opinion::{digest, digest_lines, masked_digest, Embedder, Window};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use witness::Witnesses;

pub const USAGE: &str = "usage: fleet notary status SEAT [--log PATH] [--audit] [--json]
       fleet notary digest SEAT [--log PATH] [--since ISO] [--until ISO] [--embedder URL] [--json] [--unmasked]
What a seat's agents asked to run, from its proxy or hook-recorded notary log: `status` is one line (entries recorded, the last head fabd's witness kept, and whether the log is unaltered since witnessed, self-signed only or ALTERED at entry N); `digest` sorts a period's calls for a person, the record and the sorter's opinion shown apart, with every password, token and key shown as [masked]; `--unmasked` prints them as the record holds them, and that use is itself recorded in `.state/notary-unmasked.jsonl` (when, whose log, who asked). SEAT's log is the `notary.log` in its proxy config, its hook-recorded `notary/notary.jsonl`, or --log. `status` checks the log against the witness's FIRST and LATEST kept heads: an endpoint check, which does not look at the heads kept between them. `status --audit` is the whole check: it reads every head the witness keeps and verifies the log from its first byte against each one, exits 3 when any page of them did not arrive, and runs outside the resident (fleet notary answers with the line to run), since it takes longer than a resident call may.";
const DISCLAIMER: &str = "Notary receipt shows the record unaltered, its origin, and what that executor saw; not that the work is right.";
const MIN_BUDGET: i64 = 1 << 20;

/// How many threads verify a log's new head signatures and witness rows at once; only a cold check has many.
const CHECK_THREADS: usize = 4;
/// Pages of the witness's kept heads one status reads before it answers, and the time they may take together.
const WITNESS_PAGES: usize = 4;
const WITNESS_BUDGET: Duration = Duration::from_secs(4);
/// The time one page of an audit's read of every kept head may take (the audit runs outside the resident).
const WITNESS_CALL: Duration = Duration::from_secs(120);
/// Bytes a log is read in per step: the peak of a whole read is about two of these.
const READ_CHUNK_BYTES: usize = 8 << 20;
/// Below this many bytes between the bounds, finding one entry by bisection reads the rest line by line.
const ENTRY_SCAN_BYTES: u64 = 65_536;
/// Characters of a call's command text a held digest entry keeps: the most any reader takes.
const TEXT_KEEP: usize = 2000;
/// How far a held digest window's checkpoint may lag the window.
const WINDOW_SAVE_EVERY: Duration = Duration::from_secs(1800);
/// The time one call to the embedder of `digest --embedder URL` may take before the rules' answer stands.
const EMBEDDER_TIMEOUT: Duration = Duration::from_secs(30);
/// Bytes before the held digest window's offset whose sha256 it checks before resuming.
const CURSOR_TAIL_BYTES: u64 = 65_536;

/// Every limit one answer runs under, read from the settings at each answer.
#[derive(Clone, Debug)]
pub struct Limits {
    pub param: String,
    pub threads: usize,
    pub witness_root: String,
    pub look: usize,
    pub pages: usize,
    pub witness_budget: Duration,
    pub witness_call: Duration,
    pub read_chunk: usize,
    pub scan_bytes: u64,
    pub text_keep: usize,
    pub save_every: Duration,
    pub embedder_timeout: Duration,
    pub tail_bytes: u64,
    pub prefix_budget: u64,
    pub window_bytes: u64,
    pub checker_bytes: u64,
}

/// A setting by key, read through the fleet's overrides.
pub type Lookup = dyn Fn(&str) -> Option<PyJson> + Send + Sync;

/// The shipped catalog, where the notary's keys stand with every other.
pub fn catalog() -> &'static fleetd_store::settings::catalog::Catalog {
    static CAT: OnceLock<Arc<fleetd_store::settings::catalog::Catalog>> = OnceLock::new();
    CAT.get_or_init(fleetd_store::settings::catalog::Catalog::shipped_fleet_arc)
}

pub fn fleet_lookup(global: &Path) -> Arc<Lookup> {
    let product = fleetd_store::settings::products::Product::fleet(global, None, catalog().clone());
    Arc::new(move |key: &str| match key {
        // The one key a green answer rests on: a pin that did not read answers with its reason, which no witness key
        // equals, never with the empty default that means "not pinned".
        "notary.witness_pk" => Some(product.lookup_host_authority(key).unwrap_or_else(|why| PyJson::str(&format!("UNREAD: {why}")))),
        _ => product.lookup(key, None).map(|(v, _)| v),
    })
}

/// The `_global` whose settings a cold run reads: the one the caller's environment names, else this user's own fleet
/// home, and only where there is none the tree the log lies in, because the settings hold the key the log is judged by.
fn cold_global(named: &[&Path], log: Option<&Path>) -> Option<PathBuf> {
    let above = |hint: &Path| {
        hint.ancestors().find(|a| a.file_name().and_then(|n| n.to_str()) == Some("_global") && a.is_dir()).map(Path::to_path_buf)
    };
    if let Some(found) = named.iter().find_map(|hint| above(hint)) {
        return Some(found);
    }
    if let Ok(fh) = std::env::var("FLEET_HOME") {
        if !fh.trim().is_empty() {
            let g = PathBuf::from(fh).join("_global");
            if g.is_dir() {
                return Some(g);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            let g = PathBuf::from(home).join(".fleet").join("_global");
            if g.is_dir() {
                return Some(g);
            }
        }
    }
    log.and_then(above)
}

pub fn env_lookup(global: Option<&Path>) -> Arc<Lookup> {
    let base: Option<Arc<Lookup>> = global.map(fleet_lookup);
    Arc::new(move |key: &str| {
        let env = |name: &str| std::env::var(name).ok();
        if key == "notary.witness_client_root" {
            if let Some(v) = env("NOTARY_WITNESS_CLIENT_ROOT") {
                return Some(PyJson::str(&v));
            }
        }
        base.as_ref()
            .and_then(|f| f(key))
            .or_else(|| catalog().default_of(key).cloned())
    })
}

impl Limits {
    /// The limits as `setting` reads them, a key it does not answer at the catalog's default.
    pub fn read(setting: &Lookup, home: &Path) -> Limits {
        let get = |k: &str| setting(k).or_else(|| catalog().default_of(k).cloned());
        let default_of = |k: &str| catalog().default_of(k);
        let int = |k: &str| {
            get(k)
                .and_then(|v| fleetd_store::settings::val::as_i64(&v))
                .or_else(|| default_of(k).and_then(fleetd_store::settings::val::as_i64))
                .unwrap_or(0)
        };
        let text = |k: &str| {
            get(k)
                .and_then(|v| v.as_str().map(str::to_owned))
                .or_else(|| default_of(k).and_then(|v| v.as_str().map(str::to_owned)))
                .unwrap_or_default()
        };
        let budget = |k: &str| {
            u64::try_from(int(k))
                .ok()
                .filter(|b| *b as i64 >= MIN_BUDGET)
                .or_else(|| {
                    default_of(k)
                        .and_then(fleetd_store::settings::val::as_i64)
                        .and_then(|n| u64::try_from(n).ok())
                })
                .unwrap_or(MIN_BUDGET as u64)
        };
        Limits {
            param: text("notary.param"),
            threads: CHECK_THREADS,
            witness_root: expand(&text("notary.witness_client_root"), home),
            look: std::env::var("NOTARY_DIGEST_LOOK")
                .ok()
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(5)
                .max(0) as usize,
            pages: WITNESS_PAGES,
            witness_budget: WITNESS_BUDGET,
            witness_call: WITNESS_CALL,
            read_chunk: READ_CHUNK_BYTES,
            scan_bytes: ENTRY_SCAN_BYTES,
            text_keep: TEXT_KEEP,
            save_every: WINDOW_SAVE_EVERY,
            embedder_timeout: EMBEDDER_TIMEOUT,
            tail_bytes: CURSOR_TAIL_BYTES,
            prefix_budget: int("notary.prefix_hash_bytes").max(1) as u64,
            window_bytes: budget("notary.window_cache_max_bytes"),
            checker_bytes: budget("notary.checker_cache_max_bytes"),
        }
    }
}

pub fn expand(value: &str, home: &Path) -> String {
    let text = value.replace("{fleet_home}", &home.to_string_lossy());
    match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => std::env::var("HOME").map_or(text.clone(), |h| format!("{h}{rest}")),
        _ => text,
    }
}

struct Lru<T> {
    items: HashMap<PathBuf, (Arc<Mutex<T>>, u64, u64)>,
    tick: u64,
    limit: u64,
}

impl<T> Lru<T> {
    fn new(limit: u64) -> Lru<T> {
        Lru { items: HashMap::new(), tick: 0, limit }
    }

    fn total_bytes(&self) -> u64 {
        let tracked = self.items.values().fold(0u64, |acc, v| acc.saturating_add(v.1));
        let keys: usize = self.items.keys().map(|k| k.as_os_str().len()).sum();
        let table = self.items.capacity().saturating_mul(std::mem::size_of::<(PathBuf, (Arc<Mutex<T>>, u64, u64))>() + 1);
        tracked.saturating_add((keys + table) as u64)
    }

    fn census(slot: &Mutex<Lru<T>>, owner: &str, source_field: &str, bound_kind: &str) -> fleetd_infra::heap::Reading {
        use fleetd_infra::heap::{peek, Reading};
        let reading = Reading::new(owner, source_field, bound_kind);
        match peek(slot) {
            Ok(cache) => {
                let r = reading.entries(cache.items.len()).bytes(cache.total_bytes());
                if cache.limit < u64::MAX { r.bound_bytes(cache.limit) } else { r }
            }
            Err(why) => reading.skipped(why),
        }
    }

    fn get(&mut self, key: &Path, make: impl FnOnce() -> T) -> Arc<Mutex<T>> {
        self.tick += 1;
        let tick = self.tick;
        let slot = self.items.entry(key.to_path_buf()).or_insert_with(|| (Arc::new(Mutex::new(make())), 0, tick));
        slot.2 = tick;
        Arc::clone(&slot.0)
    }

    fn measure(&mut self, key: &Path, bytes: u64) {
        if let Some(slot) = self.items.get_mut(key) {
            slot.1 = bytes;
        }
        while self.items.values().fold(0u64, |acc, v| acc.saturating_add(v.1)) > self.limit {
            let victim = self.items.iter().filter(|(k, _)| k.as_path() != key).min_by_key(|(_, v)| v.2).map(|(k, _)| k.clone());
            match victim {
                Some(k) => self.items.remove(&k),
                None => self.items.remove(key),
            };
        }
    }
}

/// What the resident holds across calls: each log's period and check, and what it read of each witness.
pub struct Notary {
    windows: Mutex<Lru<Window>>,
    checkers: Mutex<Lru<Checker>>,
    witnesses: Witnesses,
}

impl Default for Notary {
    fn default() -> Notary {
        Notary {
            windows: Mutex::new(Lru::new(256 << 20)),
            checkers: Mutex::new(Lru::new(512 << 20)),
            witnesses: Witnesses::default(),
        }
    }
}

impl Notary {
    pub(crate) fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{peek, Reading};
        let lru_items = {
            let reading = Reading::new(
                "front.notary.lru_items",
                "notary/mod.rs:Lru::items",
                "notary.window_cache_max_bytes+checker_cache_max_bytes",
            );
            match (peek(&self.windows), peek(&self.checkers)) {
                (Ok(windows), Ok(checkers)) => {
                    // Entries across both LRU maps; bytes stay None so front.notary.windows / checkers are not double-counted.
                    let r = reading.entries(windows.items.len().saturating_add(checkers.items.len()));
                    if windows.limit < u64::MAX && checkers.limit < u64::MAX {
                        r.bound_bytes(windows.limit.saturating_add(checkers.limit))
                    } else {
                        r
                    }
                }
                (Err(why), _) | (_, Err(why)) => reading.skipped(why),
            }
        };
        let checker_wrows = {
            let reading = Reading::new(
                "front.notary.checker_wrows",
                "notary/chain.rs:Checker::wrows",
                "notary.checker_cache_max_bytes",
            );
            match peek(&self.checkers) {
                Ok(cache) => {
                    let mut total = 0usize;
                    let mut busy = None;
                    for (slot, _, _) in cache.items.values() {
                        match peek(slot) {
                            Ok(checker) => total = total.saturating_add(checker.wrows_len()),
                            Err(why) => {
                                busy = Some(why);
                                break;
                            }
                        }
                    }
                    // Bytes stay None because Checker::bytes() already counts wrows inside front.notary.checkers.
                    match busy {
                        Some(why) => reading.skipped(why),
                        None => {
                            let r = reading.entries(total);
                            if cache.limit < u64::MAX { r.bound_bytes(cache.limit) } else { r }
                        }
                    }
                }
                Err(why) => reading.skipped(why),
            }
        };
        vec![
            Lru::census(&self.windows, "front.notary.windows", "notary/mod.rs:Notary::windows", "notary.window_cache_max_bytes"),
            Lru::census(&self.checkers, "front.notary.checkers", "notary/mod.rs:Notary::checkers", "notary.checker_cache_max_bytes"),
            lru_items,
            checker_wrows,
            self.witnesses.census(),
        ]
    }
}

/// Where a call reads: the settings, the seats folder and fleet home, and the resident's checkpoint folder.
pub struct Home {
    pub setting: Arc<Lookup>,
    pub seats_dir: PathBuf,
    pub fleet_home: PathBuf,
    pub checkpoint_dir: Option<PathBuf>,
}

fn answer(lines: Vec<String>, rc: i32) -> CliAnswer {
    CliAnswer::out(rc, lines)
}

/// The word that asks for a digest's texts as the record holds them.
const UNMASKED: &str = "--unmasked";

/// A use of `--unmasked`, appended and synced before anything is read out: when, whose log, which period, and who asked.
fn record_unmasked(home: &Home, seat: &str, asker: &str, log: &Path, since: Option<f64>, until: Option<f64>) -> Result<(), String> {
    use fleetd_infra::ledger::{Bounds, Fault, Ledger};
    let state = home.seats_dir.parent().filter(|p| p.is_dir()).ok_or("this fleet's folder is not there")?.join(".state");
    fleetd_infra::fs::create_private_dirs(&state).map_err(|e| e.to_string())?;
    let said = |fault: Fault| match fault {
        Fault::Busy => "its writer lock is held".to_string(),
        Fault::NotPrivate => "the ledger is a link, or another user's".into(),
        Fault::Torn => "the ledger ends inside a row".into(),
        Fault::TooBig(most) => format!("the row is over {most} bytes"),
        Fault::Read(why) | Fault::Open(why) | Fault::Write(why) => why,
    };
    let bounds = Bounds { lock_wait: Duration::from_secs(2), ..Bounds::default() };
    let mut ledger = Ledger::open(state.join("notary-unmasked.jsonl"), bounds).map_err(said)?;
    let _held = ledger.lock().map_err(said)?;
    ledger.read().map_err(said)?;
    let row = serde_json::json!({
        "at": fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()),
        "seat": seat, "log": log.display().to_string(), "since": since, "until": until, "asker": asker,
    });
    ledger.append(row.as_object().expect("an object")).map_err(said)
}

/// How many of a seat's newest calls the Signing page's document carries: its feed shows this many lines in all.
const NEWEST_CALLS: usize = 8;

/// When the document was read; the page holds it for minutes and says so.
fn now_epoch() -> Option<f64> {
    fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64())
}

fn usage() -> CliAnswer {
    answer(USAGE.split('\n').map(str::to_owned).collect(), 2)
}

fn take(args: &mut Vec<String>, flag: &str) -> Option<String> {
    let i = args.iter().position(|a| a == flag)?;
    let value = args.get(i + 1).cloned();
    args.drain(i..(i + 2).min(args.len()));
    value
}

/// Python's `datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp()`: ISO 8601 as fleetd-infra reads it, and a
/// time with no zone is the host's local time, as Python reads a naive one.
pub fn iso(text: &str) -> Option<f64> {
    let t = text.trim();
    let zoned = t.ends_with(['Z', 'z']) || t.get(10..).is_some_and(|rest| rest.contains(['+', '-']));
    let at = fleetd_infra::time::UtcTimestamp::parse_iso_utc(t)?.as_unix_f64();
    Some(if zoned { at } else { at - fleetd_infra::time::Zone::local().offset_at(at as i64) as f64 })
}

fn seat_log_error_line(seat: &str, err: SeatLogError) -> String {
    match err {
        SeatLogError::ProxyConfig(why) => format!("{seat}: its proxy config could not be read: {why}"),
        SeatLogError::NotaryLog(why) => format!("{seat}: the notary log could not be read: {why}"),
    }
}

fn seat_log_entry_error_why(err: SeatLogError) -> String {
    match err {
        SeatLogError::ProxyConfig(why) => format!("proxy config could not be read: {why}"),
        SeatLogError::NotaryLog(why) => format!("notary log could not be read: {why}"),
    }
}

fn unreadable(seat: &str, e: &std::io::Error) -> CliAnswer {
    let kind = if e.kind() == std::io::ErrorKind::InvalidData { e.to_string() } else { error_type(e) };
    answer(vec![format!("{seat}: the notary log could not be read: {kind}")], 3)
}

/// The Python exception an OSError of this kind is.
fn error_type(e: &std::io::Error) -> String {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::NotFound => "FileNotFoundError",
        K::PermissionDenied => "PermissionError",
        K::IsADirectory => "IsADirectoryError",
        K::NotADirectory => "NotADirectoryError",
        _ => "OSError",
    }
    .into()
}

impl Notary {
    pub fn answer(&self, home: &Home, args: &[String], resident: bool, embedder_url: Option<String>) -> CliAnswer {
        self.answer_to(home, args, resident, embedder_url, "a caller that proved no seat")
    }

    /// `answer`, to `asker`, whom the record names when it asks for the texts unmasked.
    pub fn answer_to(&self, home: &Home, args: &[String], resident: bool, embedder_url: Option<String>, asker: &str) -> CliAnswer {
        let mut args = args.to_vec();
        let unmasked = args.iter().any(|a| a == UNMASKED);
        args.retain(|a| a != UNMASKED);
        let as_json = args.iter().any(|a| a == "--json");
        args.retain(|a| a != "--json");
        let audit = args.iter().any(|a| a == "--audit");
        if let Some(i) = args.iter().position(|a| a == "--audit") {
            args.remove(i);
        }
        let log = take(&mut args, "--log");
        let (since, until) = (take(&mut args, "--since"), take(&mut args, "--until"));
        let (Some(since), Some(until)) = (since.map_or(Some(None), |s| iso(&s).map(Some)), until.map_or(Some(None), |s| iso(&s).map(Some))) else {
            return usage();
        };
        let embedder_url = take(&mut args, "--embedder").or(embedder_url);
        // The Signing page's own ask: the newest calls beside the digest, every text masked. The verb's answer has neither.
        let newest = take(&mut args, "--newest").and_then(|n| n.parse::<usize>().ok());
        if args.len() != 2 || !matches!(args[0].as_str(), "status" | "digest") {
            return usage();
        }
        let (verb, seat) = (args[0].as_str(), args[1].as_str());
        let limits = Limits::read(&*home.setting, &home.fleet_home);
        let log = match log {
            Some(l) => Some(l),
            None => match resolve_seat_log(&home.seats_dir, seat) {
                Ok(l) => l.map(|found| found.into_path().to_string_lossy().into_owned()),
                Err(err) => return answer(vec![seat_log_error_line(seat, err)], 3),
            },
        };
        let Some(log) = log else {
            return answer(vec![format!("{seat}: no notary log: its proxy config has notary off (notary.enabled) or names no log")], 3);
        };
        let path = PathBuf::from(&log);
        if audit && verb != "status" {
            return usage();
        }
        if verb == "status" && audit && resident {
            return answer(vec![format!(
                "{seat}: the audit is not run inside the resident: it reads every head the witness keeps (123 MB for one seat on 11-22) and verifies the log from its first byte against each, longer than a resident call may take. Run it as its own process: NOTARY_WITNESS_CLIENT_ROOT={} {} notary status {seat} --log {log} --audit",
                if limits.witness_root.is_empty() { "?" } else { &limits.witness_root },
                fleetd_seats::duty::fleetd_word()
            )], 2);
        }
        if unmasked {
            if verb != "digest" {
                return usage();
            }
            if let Err(why) = record_unmasked(home, seat, asker, &path, since, until) {
                return answer(vec![format!("{seat}: not shown unmasked: its use could not be recorded ({why}); the digest without {UNMASKED} masks every secret")], 3);
            }
        }
        if verb == "status" {
            return self.status(seat, &path, as_json, audit, &limits, Some(&*home.setting));
        }
        self.digest(seat, &path, since, until, embedder_url, as_json, unmasked, newest, home, &limits)
    }

    #[allow(clippy::too_many_arguments)]
    fn digest(&self, seat: &str, path: &Path, since: Option<f64>, until: Option<f64>, url: Option<String>, as_json: bool, unmasked: bool, newest: Option<usize>, home: &Home, limits: &Limits) -> CliAnswer {
        let started = Instant::now();
        // A period with a start is held: the page's refills ask for one. One without reads whole and holds nothing, so a
        // person's whole-log digest never pins every entry of the log in this process.
        let held = since.map(|_| {
            let mut cache = self.windows.lock().unwrap_or_else(|p| p.into_inner());
            cache.limit = limits.window_bytes;
            let point = home.checkpoint_dir.as_ref().map(|d| {
                let key = fleetd_infra::crypto::sha256_hex(std::fs::canonicalize(path).unwrap_or(path.to_path_buf()).to_string_lossy().as_bytes());
                d.join(format!("notary-window-{}.ckpt", &key[..12]))
            });
            cache.get(path, || Window::new(point))
        });
        let fresh = Arc::new(Mutex::new(Window::new(None)));
        let window = held.clone().unwrap_or(fresh);
        let mut w = window.lock().unwrap_or_else(|p| p.into_inner());
        let read = w.read(path, since, limits);
        if held.is_some() {
            let bytes = w.bytes();
            self.windows.lock().unwrap_or_else(|p| p.into_inner()).measure(path, bytes);
        }
        let opens = match read {
            Ok(opens) => opens,
            Err(e) => return unreadable(seat, &e),
        };
        if !opens {
            return answer(vec![format!("{seat}: the notary log does not open with its genesis row: ALTERED at entry 0")], 1);
        }
        let mut embedder = url.map(|u| Embedder::new(&u, limits));
        let mut d = digest(&w.entries, since, until, embedder.as_mut(), limits.look);
        if !unmasked {
            d = masked_digest(d);
        }
        let round = |x: f64| (x * 1000.0).round() / 1000.0;
        d.push(("cost_s".into(), PyJson::Float(round(started.elapsed().as_secs_f64()))));
        d.push(("embedder_calls".into(), PyJson::int(embedder.as_ref().map_or(0, |e| e.calls as i64))));
        d.push(("embedder_s".into(), PyJson::Float(embedder.as_ref().map_or(0.0, |e| round(e.seconds)))));
        if as_json {
            let shown = PyJson::Object(match newest {
                Some(count) => opinion::page_digest(d, count),
                None => d.into_iter().filter(|(k, _)| k != "calls_sorted").collect(),
            });
            return answer(vec![pyjson::dumps_spaced(&shown)], 0);
        }
        answer(digest_lines(seat, &d), 0)
    }

    fn status_check(
        &self,
        seat: &str,
        path: &Path,
        audit: bool,
        limits: &Limits,
        setting: Option<&Lookup>,
    ) -> Result<StatusCheck, CliAnswer> {
        let mut target = match Snapshot::open(path, (!audit).then_some(limits.prefix_budget)) {
            Ok(target) => target,
            Err(e) => return status_read_error(seat, e),
        };
        let first = match target.first_line() {
            Ok(line) => line,
            Err(e) => return status_read_error(seat, e),
        };
        let genesis = parse_genesis_identity(seat, &first)?;
        let budget = if audit { limits.witness_call } else { limits.witness_budget };
        let read = match setting {
            Some(s) => self.witnesses.rows_with_lookup(&limits.witness_root, &genesis.log_id, audit, limits.pages, budget, Some(s)),
            None => self.witnesses.rows(&limits.witness_root, &genesis.log_id, audit, limits.pages, budget),
        };
        let (witnessed, pk, witness_id, how) = match read {
            Ok(r) => (Some(witness::py(&r.rows)), r.pk, r.id, Some(r.read)),
            Err(why) => (None, None, why, None),
        };
        // If an active seat appended to the log during the witness RPC, reopen the verification
        // snapshot under the remaining byte budget and verify the genesis identity (`log`, `param`,
        // `pk`) is unchanged; `refresh_target` still enforces `target.stable()` over the local read.
        if let Err(err) = target.stable() {
            if chain::unknown(&err).is_none() {
                return status_read_error(seat, err);
            }
            let remaining = (!audit).then(|| target.remaining_budget());
            drop(target);
            target = match Snapshot::open(path, remaining) {
                Ok(fresh) => fresh,
                Err(e) => return status_read_error(seat, e),
            };
            let fresh_first = match target.first_line() {
                Ok(line) => line,
                Err(e) => return status_read_error(seat, e),
            };
            let fresh_genesis = parse_genesis_identity(seat, &fresh_first)?;
            if fresh_genesis != genesis {
                return status_read_error(seat, chain::moved_error());
            }
        }
        let bad_value = || answer(vec![format!("{seat}: the notary log could not be read: ValueError")], 3);
        let param_name = genesis.param.as_deref().unwrap_or(&limits.param);
        let param = fleetd_infra::slhdsa::param(param_name).ok_or_else(bad_value)?;
        let box_hex = witnessed
            .iter()
            .flatten()
            .find_map(|w| chain::text(w, "box_pk").filter(|k| !k.is_empty()))
            .or(genesis.pk.as_deref())
            .unwrap_or("");
        let (box_pk, witness_pk) = fleetd_infra::crypto::hex_decode_lower(box_hex).zip(pk.as_deref().map_or(Some(None), |p| fleetd_infra::crypto::hex_decode_lower(p).map(Some))).ok_or_else(bad_value)?;
        let (words, at, entries, cold) = if audit && witnessed.is_none() {
            match target.count_entries(limits.read_chunk) {
                Ok(n) => (format!("no audit: {witness_id}"), None, Some(n), None),
                Err(e) => return status_read_error(seat, e),
            }
        } else {
            let checker = if audit {
                Arc::new(Mutex::new(Checker::new(path, param, limits.threads).without_writer_proof()))
            } else {
                let mut cache = self.checkers.lock().unwrap_or_else(|p| p.into_inner());
                cache.limit = limits.checker_bytes;
                cache.get(path, || Checker::new(path, param, limits.threads))
            };
            let mut c = checker.lock().unwrap_or_else(|p| p.into_inner());
            let report = c.refresh_target(&mut target, witnessed.as_deref(), &box_pk, witness_pk.as_deref(), limits.read_chunk);
            if !audit {
                self.checkers.lock().unwrap_or_else(|p| p.into_inner()).measure(path, c.bytes());
            }
            match report {
                Ok(rep) => {
                    let (w, at) = report_words(&rep);
                    (w, at, rep.unknown.is_none().then_some(c.entries), (!audit).then_some(c.cold))
                }
                Err(e) => return status_read_error(seat, e),
            }
        };
        Ok(StatusCheck { words, at, entries, cold, witnessed, witness_id, how })
    }

    fn status(
        &self,
        seat: &str,
        path: &Path,
        as_json: bool,
        audit: bool,
        limits: &Limits,
        setting: Option<&Lookup>,
    ) -> CliAnswer {
        let StatusCheck { words, at, entries, cold, witnessed, witness_id, how } = match self.status_check(seat, path, audit, limits, setting) {
            Ok(check) => check,
            Err(answer) => return answer,
        };
        let unknown = words.starts_with("UNKNOWN");
        let rc = if (audit && witnessed.is_none()) || unknown { 3 } else { i32::from(at.is_some() || words.starts_with("ALTERED")) };
        let status = read_status(path);
        let last = witnessed.iter().flatten().fold(None, |best: Option<&PyJson>, w| match best {
            Some(b) if chain::int(b.get("seq")) >= chain::int(w.get("seq")) => Some(b),
            _ => Some(w),
        });
        let head = match last {
            Some(l) => format!("last witnessed head: entry {} at {} by {witness_id}", chain::int(l.get("seq")).unwrap_or(0), chain::utc(chain::num(l.get("seen")).unwrap_or(0.0), ' ')),
            None if witnessed.is_some() => "no witnessed head".into(),
            None => format!("no witnessed head ({witness_id})"),
        };
        let held = last.map(|l| (chain::int(l.get("seq")).unwrap_or(0), chain::text(l, "fp").unwrap_or("").to_owned()));
        let gap = held.and_then(|(kept, fp)| standing_gap(path, kept, &fp));
        let gap_word = match &gap {
            Some(g) => format!("; standing: {g}"),
            None => String::new(),
        };
        let any = witnessed.as_ref().is_some_and(|w| !w.is_empty());
        let checked = any && !unknown;
        let against = match (checked, how) {
            (true, Some(witness::Read::Every)) => format!("; checked against every head the witness keeps ({})", witnessed.as_ref().map_or(0, Vec::len)),
            (true, _) => format!("; checked against the witness's first and latest kept heads, not the ones between (every one: fleet notary status {seat} --audit)"),
            _ => String::new(),
        };
        let counters = match &status {
            Some(s @ PyJson::Object(pairs)) if !pairs.is_empty() => {
                let c = |k: &str| s.get(k).map_or("0".to_string(), py_str);
                format!("; proxy counted {} dropped, {} core errors, {} witness errors", c("dropped"), c("core_errors"), c("witness_errors"))
            }
            _ => String::new(),
        };
        if as_json {
            let mut pairs: Vec<(String, PyJson)> = vec![
                ("seat".into(), PyJson::str(seat)),
                ("entries".into(), entries.map_or(PyJson::Null, |n| PyJson::int(n as i64))),
                ("witnessed_seq".into(), last.and_then(|l| l.get("seq").cloned()).unwrap_or(PyJson::Null)),
                ("witnessed_at".into(), last.and_then(|l| l.get("seen").cloned()).unwrap_or(PyJson::Null)),
                ("check".into(), PyJson::str(&words)),
                ("status".into(), status.unwrap_or(PyJson::Null)),
                ("witness_unread".into(), if witnessed.is_some() { PyJson::Null } else { PyJson::str(&witness_id) }),
                ("witness_checked".into(), match (checked, how) {
                    (true, Some(h)) => PyJson::str(h.word()),
                    _ => PyJson::Null,
                }),
            ];
            if let Some(g) = gap.as_ref() {
                pairs.push(("standing_gap".into(), PyJson::str(g)));
            }
            pairs.extend([
                ("witness_rows".into(), PyJson::int(if any { witnessed.as_ref().map_or(0, Vec::len) as i64 } else { 0 })),
                ("cold_checks".into(), cold.map_or(PyJson::Null, |c| PyJson::int(c as i64))),
            ]);
            return answer(vec![pyjson::dumps_spaced(&PyJson::Object(pairs))], rc);
        }
        let count = entries.map_or_else(|| "entry count unknown".to_owned(), |n| format!("{n} entries recorded"));
        answer(vec![format!("{seat} notary: {count}; {head}; check: {words}{gap_word}{against}{counters}")], rc)
    }
}

/// Why the witness cannot keep past the head it holds, read from this seat's own record alone. The witness takes
/// the row after the one it holds only when that row chains from its fingerprint (its `extends()`, on the machine
/// that keeps the heads); a log whose rotated segment opens with a continuation genesis breaks there, because that
/// program takes a genesis row only for a first head, and never closes again.
/// `None` stands for no such break: the segment's first entry chains from the fingerprint the witness holds, or
/// none is found, or the record will not read.
fn standing_gap(log_path: &Path, kept: i64, held_fp: &str) -> Option<String> {
    let segs = fleetd_infra::notary_chain::closed_segments_with_ranges(log_path).ok()?;
    let (seg_first, _, seg_path) = segs.into_iter().find(|(first, last, _)| *first == kept + 1 && *last > kept)?;
    // fail-open-allow: the standing gap only adds a word to the seat's row; status_check has already surfaced any unreadable log
    let Ok(file) = fleetd_infra::fs::open_no_follow(&seg_path, std::fs::OpenOptions::new().read(true), false) else {
        return None;
    };
    let mut reader = std::io::BufReader::new(file);
    let mut rows = Vec::new();
    // A segment opens with its genesis and then its first entry: two lines, the last of them bounded.
    for _ in 0..2 {
        let mut line = String::new();
        // fail-open-allow: a line that will not read leaves the row as it was; the resident's journal still says the witness refused.
        if !std::io::BufRead::read_line(&mut reader, &mut line).is_ok() || line.trim().is_empty() {
            break;
        }
        if let Some(row) = pyjson::loads(&line) {
            rows.push(row);
        }
    }
    let entry = rows.iter().find(|r| chain::text(r, "k") == Some("e"))?;
    let through_genesis = rows
        .iter()
        .any(|r| chain::text(r, "k") == Some("g") && chain::text(r, "prev").is_some_and(|p| !p.is_empty()));
    (chain::text(entry, "prev") != Some(held_fp)).then(|| {
        let why = if through_genesis {
            "; the segment opens with a continuation genesis, and the witness takes a genesis row only for a first head"
        } else {
            ""
        };
        format!(
            "the witness cannot keep past entry {kept}: entry {seg_first} of {} does not chain from the fingerprint of entry {kept} it holds{why}",
            seg_path.file_name().unwrap_or_default().to_string_lossy()
        )
    })
}

fn py_str(v: &PyJson) -> String {
    match v {
        PyJson::Str(s) => s.clone(),
        PyJson::Null => "None".into(),
        PyJson::Bool(b) => if *b { "True" } else { "False" }.into(),
        PyJson::Float(f) => pyjson::float_repr(*f),
        PyJson::Int(d) => d.clone(),
        other => pyjson::dumps_spaced(other),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GenesisIdentity {
    log_id: String,
    param: Option<String>,
    pk: Option<String>,
}

fn parse_genesis_identity(seat: &str, first: &[u8]) -> Result<GenesisIdentity, CliAnswer> {
    let genesis = if first.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        Some(chain::row(first).map_err(|e| unreadable(seat, &e))?)
    };
    let log_id = genesis
        .as_ref()
        .filter(|g| chain::text(g, "k") == Some("g"))
        .and_then(|g| chain::text(g, "log"))
        .filter(|l| !l.is_empty());
    let (Some(genesis), Some(log_id)) = (genesis.as_ref(), log_id) else {
        return Err(answer(
            vec![format!("{seat}: the notary log does not open with its genesis row: ALTERED at entry 0")],
            1,
        ));
    };
    Ok(GenesisIdentity {
        log_id: log_id.to_owned(),
        param: chain::text(genesis, "param").filter(|p| !p.is_empty()).map(str::to_owned),
        pk: chain::text(genesis, "pk").map(str::to_owned),
    })
}

/// An entry as the console may show it, and whether that differs from the record. The chain's own hash and public key are
/// no secret, though a seat's token has the same look.
fn entry_shown(entry: Value) -> (Value, bool) {
    let mut shown = entry.clone();
    fleetd_infra::mask::mask_value(&mut shown);
    for own in ["prev", "pk"] {
        if entry[own].as_str().is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())) {
            shown[own] = entry[own].clone();
        }
    }
    let masked = shown != entry;
    (shown, masked)
}

struct StatusCheck {
    words: String,
    at: Option<i64>,
    entries: Option<u64>,
    cold: Option<u64>,
    witnessed: Option<Vec<PyJson>>,
    witness_id: String,
    how: Option<witness::Read>,
}

fn status_read_error(seat: &str, err: std::io::Error) -> Result<StatusCheck, CliAnswer> {
    match chain::unknown(&err) {
        Some(report) => Ok(StatusCheck {
            words: report_words(&report).0,
            at: None,
            entries: None,
            cold: None,
            witnessed: None,
            witness_id: "log target was not proved".into(),
            how: None,
        }),
        None => Err(unreadable(seat, &err)),
    }
}

pub fn read_status(path: &Path) -> Option<PyJson> {
    let mut name = path.as_os_str().to_owned();
    name.push(".status.json");
    let (bytes, _) = fleetd_infra::fs::read_no_follow(Path::new(&name), 1 << 20, false).ok()?;
    std::str::from_utf8(&bytes).ok().and_then(|t| pyjson::loads(t.trim()))
}

pub struct NotaryDuty {
    notary: Notary,
    global: PathBuf,
    state_root: PathBuf,
    setting: Arc<Lookup>,
}

impl NotaryDuty {
    pub fn new(global: &Path, state_root: &Path) -> NotaryDuty {
        NotaryDuty { notary: Notary::default(), global: global.to_path_buf(), state_root: state_root.to_path_buf(), setting: fleet_lookup(global) }
    }

    fn home(&self) -> Home {
        Home {
            setting: Arc::clone(&self.setting),
            seats_dir: self.global.join("seats"),
            fleet_home: self.global.parent().unwrap_or(&self.global).to_path_buf(),
            checkpoint_dir: Some(self.state_root.join("folds")),
        }
    }

    pub fn signing_seats_doc(&self) -> Value {
        let seats_dir = self.global.join("seats");
        let dir = match std::fs::read_dir(&seats_dir) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return serde_json::json!({"state": "ok", "proxied": 0, "read_at": now_epoch(), "rows": []});
            }
            Err(e) => {
                return serde_json::json!({"state": "UNKNOWN", "why": format!("seats folder unreadable: {e}")});
            }
        };
        let mut names = Vec::new();
        for entry in dir.flatten() {
            let path = entry.path();
            if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_dir()) {
                continue;
            }
            if let Some(name) = entry.file_name().to_str() {
                if !name.is_empty() && !name.starts_with('.') {
                    names.push(name.to_owned());
                }
            }
        }
        names.sort();
        let home = self.home();
        let since_iso = fleetd_infra::time::UtcTimestamp::now().and_then(|now| {
            let secs = (now.as_unix_f64() - 86_400.0).floor() as i64;
            fleetd_infra::time::UtcTimestamp::from_unix_parts(secs, 0).map(|t| t.format_utc_seconds())
        });
        let mut proxied = 0u64;
        let mut rows = Vec::new();
        for seat in names {
            let cfg_path = seats_dir.join(&seat).join("config.yaml");
            if std::fs::symlink_metadata(&cfg_path).is_ok_and(|m| m.file_type().is_file()) {
                proxied += 1;
            }
            let log_path = match resolve_seat_log(&seats_dir, &seat) {
                Ok(Some(found)) => found.into_path().to_string_lossy().into_owned(),
                Ok(None) => continue,
                Err(err) => {
                    let msg = seat_log_error_line(&seat, err);
                    rows.push(serde_json::json!({
                        "seat": seat,
                        "box": seat,
                        "begins": Value::Null,
                        "rc": 3,
                        "status": {"line": msg},
                        "digest": {"line": msg},
                    }));
                    continue;
                }
            };
            let status_ans = self.notary.answer(
                &home,
                &["status".into(), seat.clone(), "--log".into(), log_path.clone(), "--json".into()],
                true,
                None,
            );
            let status_val = status_ans
                .lines
                .first()
                .and_then(|l| serde_json::from_str::<Value>(l).ok())
                .unwrap_or_else(|| serde_json::json!({"line": status_ans.lines.join("\n")}));
            let mut digest_args = vec!["digest".into(), seat.clone(), "--log".into(), log_path.clone()];
            if let Some(since) = &since_iso {
                digest_args.push("--since".into());
                digest_args.push(since.clone());
            }
            digest_args.extend(["--json".into(), "--newest".into(), NEWEST_CALLS.to_string()]);
            let digest_ans = self.notary.answer(&home, &digest_args, true, None);
            let digest_val = digest_ans
                .lines
                .first()
                .and_then(|l| serde_json::from_str::<Value>(l).ok())
                .unwrap_or_else(|| serde_json::json!({"line": digest_ans.lines.join("\n")}));
            let (box_name, begins) = genesis_meta(Path::new(&log_path), &seat);
            rows.push(serde_json::json!({
                "seat": seat,
                "box": box_name,
                "begins": begins,
                "rc": status_ans.rc,
                "status": status_val,
                "digest": digest_val,
            }));
        }
        serde_json::json!({
            "state": "ok",
            "proxied": proxied,
            "read_at": now_epoch(),
            "rows": rows,
        })
    }

    /// Read a single signed entry `SEAT:SEQ` for `/signing?entry=SEAT:SEQ#record`, bounded by `notary.prefix_hash_bytes`.
    pub fn signing_entry_doc(&self, seat: &str, seq: u64) -> Value {
        let id = format!("{seat}:{seq}");
        let status_cmd = format!("fleet notary status {seat}");
        let seats_dir = self.global.join("seats");
        let log_path = match resolve_seat_log(&seats_dir, seat) {
            Ok(Some(found)) => found.into_path().to_string_lossy().into_owned(),
            Ok(None) => {
                return serde_json::json!({
                    "kind": "entry",
                    "id": id,
                    "state": "missing",
                    "why": "notary is off on this seat's proxy (notary.enabled)",
                    "command": status_cmd,
                });
            }
            Err(err) => {
                return serde_json::json!({
                    "kind": "entry",
                    "id": id,
                    "state": "UNKNOWN",
                    "why": seat_log_entry_error_why(err),
                    "command": status_cmd,
                });
            }
        };
        let Ok(seq_i64) = i64::try_from(seq) else {
            return serde_json::json!({
                "kind": "entry",
                "id": id,
                "state": "missing",
                "why": format!("entry number {seq} out of range"),
                "command": status_cmd,
            });
        };
        let home = self.home();
        let limits = Limits::read(&*home.setting, &home.fleet_home);
        let mut target = match Snapshot::open(Path::new(&log_path), Some(limits.prefix_budget)) {
            Ok(t) => t,
            Err(e) => {
                let why = chain::unknown(&e)
                    .map_or_else(|| format!("{}: {e}", error_type(&e)), |rep| report_words(&rep).0);
                return serde_json::json!({
                    "kind": "entry",
                    "id": id,
                    "state": "UNKNOWN",
                    "why": why,
                    "command": status_cmd,
                });
            }
        };
        match target.find_entry(seq_i64, limits.read_chunk) {
            Ok(Some(entry)) => {
                let (values, masked) = entry_shown(serde_json::json!(entry));
                serde_json::json!({
                    "kind": "entry",
                    "id": id,
                    "state": "ok",
                    "values": values,
                    "masked": masked,
                    "command": format!("fleet notary digest {seat}"),
                })
            }
            Ok(None) => serde_json::json!({
                "kind": "entry",
                "id": id,
                "state": "missing",
                "why": format!("no entry {seq} in this seat's notary log"),
                "command": status_cmd,
            }),
            Err(e) => {
                let why = chain::unknown(&e)
                    .map_or_else(|| format!("{}: {e}", error_type(&e)), |rep| report_words(&rep).0);
                serde_json::json!({
                    "kind": "entry",
                    "id": id,
                    "state": "UNKNOWN",
                    "why": why,
                    "command": status_cmd,
                })
            }
        }
    }
}

fn genesis_meta(log_path: &Path, fallback_box: &str) -> (String, Value) {
    use std::io::{BufRead, BufReader, Read};
    let Ok(file) = fleetd_infra::fs::open_no_follow(log_path, std::fs::OpenOptions::new().read(true), false) else { // fail-open-allow: genesis_meta only supplies display box/begins; status_check surfaces any unreadable log error
        return (fallback_box.to_owned(), Value::Null);
    };
    let mut line = String::new();
    let _ = BufReader::new(file.take(64 << 10)).read_line(&mut line);
    let Some(doc) = serde_json::from_str::<Value>(line.trim()).ok().filter(|d| d.get("k").and_then(Value::as_str) == Some("g")) else {
        return (fallback_box.to_owned(), Value::Null);
    };
    let box_name = doc
        .get("box")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_box)
        .to_owned();
    let begins = doc.get("t").cloned().unwrap_or(Value::Null);
    (box_name, begins)
}

/// Only a digest asked for unmasked writes: its own use.
fn writes_its_use(request: &Map<String, Value>) -> bool {
    fleetd_infra::duty::words(request).is_some_and(|words| words.iter().any(|w| w == UNMASKED))
}

impl Duty for NotaryDuty {
    fn number(&self) -> u8 {
        1
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &["notary"]
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let words = call.words();
        let args = &words[1.min(words.len())..];
        if args.iter().take_while(|w| *w != "--").any(|w| w == "--help" || w == "-h") {
            return Ok(CliAnswer::out(0, vec![format!("{USAGE}\n{}", receipt::USAGE), DISCLAIMER.into()]).to_value());
        }
        if args.first().is_some_and(|w| receipt::is_sha(w)) {
            let (_, fab_home) = fleetd_gates::land::duty::homes(&self.global);
            let cwd = call.request.get("cwd").and_then(Value::as_str);
            return Ok(receipt::serve(args, cwd, &fab_home).to_value());
        }
        let home = self.home();
        let asker = call.seat().map_or_else(|| "a caller that proved no seat".into(), |seat| format!("seat {seat}"));
        Ok(self.notary.answer_to(&home, args, true, None, &asker).to_value())
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(writes_its_use as Writes)
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        self.notary.census()
    }
}

pub fn cold_main(args: &[String]) -> i32 {
    if matches!(args.first().map(String::as_str), Some("witness-put" | "witness_put")) {
        use std::io::Read;
        let cap = fleetd_infra::frame::MAX_FRAME_BYTES as u64 + 1;
        let mut buf = Vec::new();
        if let Err(e) = std::io::stdin().take(cap).read_to_end(&mut buf) {
            eprintln!("notary witness-put: read stdin: {e}");
            return 1;
        }
        let (rc, stdout, stderr) = witness::witness_put_cli(&args[1..], &buf);
        if !stdout.is_empty() {
            print!("{stdout}");
        }
        if !stderr.is_empty() {
            eprint!("{stderr}");
        }
        return rc;
    }
    if matches!(args.first().map(String::as_str), Some("witness-seat" | "witness_seat")) {
        let (rc, stdout, stderr) = witness::witness_seat_cli(&args[1..]);
        if !stdout.is_empty() {
            print!("{stdout}");
        }
        if !stderr.is_empty() {
            eprint!("{stderr}");
        }
        return rc;
    }
    let mut args = args.to_vec();
    let url = std::env::var("NOTARY_EMBEDDER_URL").ok().filter(|u| !u.is_empty() && !args.iter().any(|a| a == "--embedder"));
    let env_seats = std::env::var("NOTARY_SEATS_DIR").ok().filter(|s| !s.is_empty()).map(PathBuf::from);
    let env_witness_root = std::env::var("NOTARY_WITNESS_CLIENT_ROOT").ok().filter(|s| !s.is_empty()).map(PathBuf::from);
    let log_arg = args.windows(2).find(|w| w[0] == "--log").map(|w| PathBuf::from(&w[1]));
    let mut hints: Vec<&Path> = Vec::new();
    if let Some(p) = env_seats.as_deref() {
        hints.push(p);
    }
    if let Some(p) = env_witness_root.as_deref() {
        hints.push(p);
    }
    let global = cold_global(&hints, log_arg.as_deref());
    let fleet_home = global
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(|| env_seats.as_deref().and_then(Path::parent).and_then(Path::parent).map(Path::to_path_buf))
        .or_else(|| std::env::var("FLEET_HOME").ok().filter(|s| !s.is_empty()).map(PathBuf::from))
        .or_else(|| std::env::var("HOME").ok().filter(|s| !s.is_empty()).map(|h| PathBuf::from(h).join(".fleet")))
        .unwrap_or_default();
    let seats_dir = env_seats
        .or_else(|| global.as_deref().map(|g| g.join("seats")))
        .unwrap_or_default();
    let home = Home {
        setting: env_lookup(global.as_deref()),
        fleet_home,
        seats_dir,
        checkpoint_dir: None,
    };
    let out = Notary::default().answer_to(&home, &std::mem::take(&mut args), false, url, &format!("user {} at a shell", fleetd_infra::fs::current_uid()));
    println!("{}", out.lines.join("\n"));
    out.rc
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn config_log_rejects_path_traversal_and_symlink_escape() {
        let base = std::env::temp_dir().join(format!("g5notarytrav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let seats = base.join("seats");
        let good = seats.join("alpha");
        let outside = base.join("outside");
        for d in [&good, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let cfg = "notary:\n  enabled: true\n  log: /tmp/synthetic-notary.log\n";
        std::fs::write(good.join("config.yaml"), cfg).unwrap();
        std::fs::write(outside.join("config.yaml"), cfg).unwrap();
        symlink(&outside, seats.join("sym")).unwrap();

        assert_eq!(
            resolve_seat_log(&seats, "alpha").ok().flatten().map(|s| s.into_path()),
            Some(PathBuf::from("/tmp/synthetic-notary.log")),
            "positive control: valid seat config reads"
        );
        assert!(
            matches!(resolve_seat_log(&seats, "../outside"), Ok(None)),
            "relative traversal in seat name must be refused"
        );
        assert!(
            matches!(resolve_seat_log(&seats, outside.to_str().unwrap()), Ok(None)),
            "absolute path in seat name must be refused"
        );
        assert!(
            matches!(resolve_seat_log(&seats, "sym"), Err(SeatLogError::NotaryLog(_))),
            "symlinked seat directory must be refused"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_corrupt_proxy_config_names_the_read_failure_not_notary_off() {
        let base = std::env::temp_dir().join(format!("g5notarycfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let seats = base.join("seats");
        let seat_dir = seats.join("broken");
        std::fs::create_dir_all(&seat_dir).unwrap();
        std::fs::write(seat_dir.join("config.yaml"), [0xff, 0xfe, 0xfd, b'\n']).unwrap();
        assert!(
            matches!(resolve_seat_log(&seats, "broken"), Err(SeatLogError::ProxyConfig(_))),
            "a config that is not UTF-8 is a read failure, never 'off'"
        );
        let lookup = |_: &str| None;
        let home = Home { setting: Arc::new(lookup), seats_dir: seats, fleet_home: base.clone(), checkpoint_dir: None };
        let out = Notary::default().answer(&home, &["status".to_string(), "broken".to_string()], true, None);
        assert_eq!(out.rc, 3);
        assert!(out.lines.iter().any(|l| l.contains("could not be read")), "{:?}", out.lines);
        assert!(!out.lines.iter().any(|l| l.contains("notary off")), "{:?}", out.lines);
        let _ = std::fs::remove_dir_all(&base);
    }

    // danger: release: prevents unnamed notary Window/Checker/Witnesses caches and retained Vec slack from blowing box_fleetd_mb
    #[test]
    fn notary_duty_census_names_caches_and_window_shrinks_after_retain() {
        let base = std::env::temp_dir().join(format!("g5notarymem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let duty = NotaryDuty::new(&base, &base);
        for want in [
            "front.notary.windows",
            "front.notary.checkers",
            "front.notary.lru_items",
            "front.notary.checker_wrows",
            "front.notary.witnesses",
        ] {
            let r = crate::census_row::of(want, || Duty::census(&duty));
            if want != "front.notary.witnesses" {
                assert!(r.bound_bytes.is_some(), "{want} must declare bound_bytes: {r:?}");
            }
            if matches!(want, "front.notary.lru_items" | "front.notary.checker_wrows") {
                assert!(r.bytes.is_none(), "{want} must not double-count parent cache bytes: {r:?}");
            }
        }

        // Window that grew to 4096 entries and then slid forward to 8 entries must shrink its Vec capacity.
        let log = base.join("notary.jsonl");
        let mut text = format!("{}\n", serde_json::json!({"k": "g", "seq": 0, "log": "l1", "pk": "00", "t": 10.0}));
        for i in 1..=4096u64 {
            let input = serde_json::json!({"file_path": format!("f{i}")}).to_string();
            text.push_str(&format!(
                "{}\n",
                serde_json::json!({"k": "e", "seq": i, "t": i as f64, "body": {"tool": "Read", "call": format!("c{i}"), "input": input}})
            ));
        }
        std::fs::write(&log, text).unwrap();
        let limits = Limits::read(&|_| None, &base);
        let mut w = Window::new(None);
        assert!(w.read(&log, Some(1.0), &limits).unwrap());
        assert_eq!(w.entries.len(), 4096);
        assert!(w.read(&log, Some(4089.0), &limits).unwrap());
        assert_eq!(w.entries.len(), 8);
        assert!(
            w.entries.capacity() <= 512,
            "slid notary Window must shrink Vec capacity after retain (cap={})",
            w.entries.capacity()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // danger: lost-data: a standing witness refusal must stand on the seat's own row, not only on the resident's journal.
    #[test]
    fn a_rotated_segment_that_does_not_chain_from_the_held_head_stands_on_the_seat_row() {
        let base = std::env::temp_dir().join(format!("g5notarygap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let log = base.join("notary.jsonl");
        let genesis = |prev: &str| serde_json::json!({"k": "g", "seq": 0, "log": "feedfacecafebeef", "box": "box-test", "param": "128s", "pk": "00", "t": 1764805043.25, "prev": prev}).to_string();
        let entry = |seq: i64, prev: &str| {
            serde_json::json!({"k": "e", "seq": seq, "t": 1764805043.25, "prev": prev, "body": {"tool": "Read"}}).to_string()
        };
        // The witness holds entry 1 (its fingerprint aa), and the rotated segment reaches entry 2 through a
        // continuation genesis (its own fingerprint bb), so entry 2's prev is not the held head's.
        std::fs::write(&log, format!("{}\n{}\n", genesis(""), entry(1, "aa"))).unwrap();
        std::fs::write(base.join("notary.jsonl.2-5"), format!("{}\n{}\n{}\n", genesis("aa"), entry(2, "bb"), entry(3, "cc"))).unwrap();

        let standing = standing_gap(&log, 1, "aa").unwrap_or_default();
        assert!(standing.contains("the witness cannot keep past entry 1"), "{standing}");
        assert!(standing.contains("entry 2 of notary.jsonl.2-5"), "{standing}");
        assert!(standing.contains("continuation genesis"), "{standing}");
        // Positive control: the same record with the head the witness holds is the fingerprint entry 2 chains from.
        assert_eq!(standing_gap(&log, 1, "bb"), None, "a segment that chains from the held head stands as no gap");
        let _ = std::fs::remove_dir_all(&base);
    }
}
