//! `fleet notary status|digest SEAT`: what a seat's agents asked to run, from the notary log its model proxy keeps, and how
//! far that record holds. Ports gen3 `fleetd/notaryread.py` (fleetd-rebuild 7e2b6155, 1127 lines) and the check its notary
//! core ran in Python (`~/.fleet/_global/notary/core/notary.py` `check`/`Checker`), which now runs here, in Rust, on
//! signatures verified by fleetd-infra's SLH-DSA (owner 11-25: the log check is CPU-heavy over large files).
//!
//! - `status`: one line. Entries recorded, the last head the witness kept and when, and the check's result in plain
//!   words: unaltered since witnessed, self-signed only (from entry N), or ALTERED at entry N (chain.rs).
//! - `digest`: what the agents did in a period, the record and a sorter's opinion shown apart (opinion.rs).
//!
//! Status holds a proved check per log, with bounded reads of a fixed target (chain.rs). Digest holds each period
//! separately. Every limit is a setting: gen3's catalog keys (`notary.*` in fleetd-store's shipped catalog) and
//! gen5's own beside them (settings.json here).

pub mod chain;
pub mod opinion;
pub mod receipt;
pub mod witness;

use chain::{report_words, Checker, Snapshot};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::pyjson::{self, PyJson};
use opinion::{digest, digest_lines, Embedder, Window};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use witness::Witnesses;

pub const USAGE: &str = "usage: fleet notary status SEAT [--log PATH] [--audit] [--json]
       fleet notary digest SEAT [--log PATH] [--since ISO] [--until ISO] [--embedder URL] [--json]
What a seat's agents asked to run through its model proxy, from the proxy's notary log: `status` is one line (entries recorded, the last head fabd's witness kept, and whether the log is unaltered since witnessed, self-signed only or ALTERED at entry N); `digest` sorts a period's calls for a person, the record and the sorter's opinion shown apart. SEAT's log is the `notary.log` in its proxy config, or --log. `status` checks the log against the witness's FIRST and LATEST kept heads: an endpoint check, which does not look at the heads kept between them. `status --audit` is the whole check: it reads every head the witness keeps and verifies the log from its first byte against each one, exits 3 when any page of them did not arrive, and runs outside the resident (fleet notary answers with the line to run), since it takes longer than a resident call may.";
/// gen3 fleetd/notary.py's disclaimer, which `fleet notary --help` prints beside this verb's usage and the land receipt's
/// (receipt::USAGE), and a receipt's line ends with.
const DISCLAIMER: &str = "Notary receipt shows the record unaltered, its origin, and what that executor saw; not that the work is right.";
/// The smallest byte budget a cache setting may name (gen3 fleetd/bytelru.py MIN_BUDGET).
const MIN_BUDGET: i64 = 1 << 20;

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

/// A setting by key: gen3's catalog with gen5's notary keys beside it, read through the fleet's overrides.
pub type Lookup = dyn Fn(&str) -> Option<PyJson> + Send + Sync;

/// The catalog the notary reads: gen3's shipped one, with gen5's notary keys (settings.json) beside it.
pub fn catalog() -> &'static fleetd_store::settings::catalog::Catalog {
    static CAT: OnceLock<fleetd_store::settings::catalog::Catalog> = OnceLock::new();
    CAT.get_or_init(|| {
        use fleetd_store::settings::catalog::Catalog;
        let mut cat = Catalog::shipped_fleet();
        let own = Catalog::from_json_str(include_str!("settings.json")).expect("the notary settings load");
        cat.keys.extend(own.keys);
        cat
    })
}

/// The fleet's settings over `global`, as gen3's `home.setting` reads them.
pub fn fleet_lookup(global: &Path) -> Arc<Lookup> {
    let product = fleetd_store::settings::products::Product::fleet(global, None, catalog().clone());
    Arc::new(move |key: &str| product.lookup(key, None).map(|(v, _)| v))
}

/// Defaults only, with gen3's `__main__` environment (NOTARY_WITNESS_CLIENT_ROOT, NOTARY_DIGEST_LOOK) over them: the
/// audit's cold run outside the resident.
pub fn env_lookup() -> Arc<Lookup> {
    Arc::new(|key: &str| {
        let env = |name: &str| std::env::var(name).ok();
        match key {
            "notary.witness_client_root" => Some(PyJson::str(&env("NOTARY_WITNESS_CLIENT_ROOT").unwrap_or_default())),
            "notary.digest_look" => Some(env("NOTARY_DIGEST_LOOK").and_then(|v| v.parse().ok()).map_or(PyJson::int(5), PyJson::int)),
            _ => catalog().default_of(key).cloned(),
        }
    })
}

impl Limits {
    /// The limits as `setting` reads them, a key it does not answer at the catalog's default.
    pub fn read(setting: &Lookup, home: &Path) -> Limits {
        let get = |k: &str| setting(k).or_else(|| catalog().default_of(k).cloned());
        let int = |k: &str, d: i64| get(k).and_then(|v| fleetd_store::settings::val::as_i64(&v)).unwrap_or(d);
        let secs = |k: &str, d: f64| {
            get(k)
                .and_then(|v| fleetd_store::settings::val::as_f64(&v))
                .filter(|v| v.is_finite())
                .and_then(|v| Duration::try_from_secs_f64(v.max(0.0)).ok())
                .unwrap_or_else(|| fleetd_infra::time::safe_duration_secs(d))
        };
        let text = |k: &str, d: &str| get(k).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_else(|| d.to_owned());
        let budget = |k: &str, d: i64| u64::try_from(int(k, d)).ok().filter(|b| *b as i64 >= MIN_BUDGET).unwrap_or(d as u64);
        Limits {
            param: text("notary.param", "128s"),
            threads: int("notary.check_threads", 4).max(1) as usize,
            witness_root: expand(&text("notary.witness_client_root", ""), home),
            look: int("notary.digest_look", 5).max(0) as usize,
            pages: int("notary.witness_pages", 4).max(1) as usize,
            witness_budget: secs("notary.witness_seconds", 4.0),
            witness_call: secs("notary.witness_call_timeout_s", 120.0),
            read_chunk: int("notary.read_chunk_bytes", 8 << 20).max(1) as usize,
            scan_bytes: int("notary.entry_scan_bytes", 64 << 10).max(1) as u64,
            text_keep: int("notary.text_keep", 2000).max(160) as usize,
            save_every: secs("notary.window_save_every_s", 1800.0),
            embedder_timeout: secs("notary.embedder_timeout_s", 30.0),
            tail_bytes: int("notary.cursor_tail_bytes", 64 << 10).max(1) as u64,
            prefix_budget: int("notary.prefix_hash_bytes", 256 << 20).max(1) as u64,
            window_bytes: budget("notary.window_cache_max_bytes", 256 << 20),
            checker_bytes: budget("notary.checker_cache_max_bytes", 512 << 20),
        }
    }
}

/// gen3 `expand`: a notary path setting as a path, `{fleet_home}` the fleet home and `~` the user's home.
pub fn expand(value: &str, home: &Path) -> String {
    let text = value.replace("{fleet_home}", &home.to_string_lossy());
    match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => std::env::var("HOME").map_or(text.clone(), |h| format!("{h}{rest}")),
        _ => text,
    }
}

/// Least recently used out past a byte budget; a value over the whole budget is not kept, and the key just used is
/// never another's victim (gen3 fleetd/bytelru.py).
struct Lru<T> {
    items: HashMap<PathBuf, (Arc<Mutex<T>>, u64, u64)>,
    tick: u64,
    limit: u64,
}

impl<T> Lru<T> {
    fn new() -> Lru<T> {
        Lru { items: HashMap::new(), tick: 0, limit: u64::MAX }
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
        Notary { windows: Mutex::new(Lru::new()), checkers: Mutex::new(Lru::new()), witnesses: Witnesses::default() }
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

/// gen3 `_config_log`: the notary log a seat's proxy config names, when its `notary` block is enabled. Only that block is
/// read (fleetd/seats/proxyconfig.py renders it: top-level `notary:`, its members one indent in, strings JSON-quoted).
fn config_log(seats_dir: &Path, seat: &str) -> Option<String> {
    if seat.is_empty() || seat == "." || seat == ".." || seat.contains(['/', '\\', '\0']) {
        return None;
    }
    let seat_dir = seats_dir.join(seat);
    if !std::fs::symlink_metadata(&seat_dir).is_ok_and(|m| m.file_type().is_dir()) {
        return None;
    }
    let bytes = fleetd_infra::fs::read_no_follow(&seat_dir.join("config.yaml"), 16 << 20, false).ok()?.0;
    let text = String::from_utf8(bytes).ok()?;
    let (mut inside, mut indent, mut enabled, mut log) = (false, None, false, None);
    for raw in text.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')) {
        let pad = raw.len() - raw.trim_start().len();
        if pad == 0 {
            inside = raw.trim_end() == "notary:";
            continue;
        }
        if !inside || *indent.get_or_insert(pad) != pad {
            continue;
        }
        let Some((key, value)) = raw.trim().split_once(':') else { continue };
        let value = value.trim();
        let scalar = if value.starts_with('"') { serde_json::from_str::<String>(value).ok() } else { Some(value.trim_matches('\'').to_string()) };
        match key.trim() {
            "enabled" => enabled = value == "true",
            "log" => log = scalar.filter(|s| !s.is_empty()),
            _ => {}
        }
    }
    log.filter(|_| enabled)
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
    /// gen3 `answer`: (lines, rc). `resident`: inside fleetd, where an audit is not run.
    pub fn answer(&self, home: &Home, args: &[String], resident: bool, embedder_url: Option<String>) -> CliAnswer {
        let mut args = args.to_vec();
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
        if args.len() != 2 || !matches!(args[0].as_str(), "status" | "digest") {
            return usage();
        }
        let (verb, seat) = (args[0].as_str(), args[1].as_str());
        let limits = Limits::read(&*home.setting, &home.fleet_home);
        let Some(log) = log.or_else(|| config_log(&home.seats_dir, seat)) else {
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
                std::env::current_exe().map_or("fleetd".into(), |p| p.display().to_string())
            )], 2);
        }
        if verb == "status" {
            return self.status(seat, &path, as_json, audit, &limits);
        }
        self.digest(seat, &path, since, until, embedder_url, as_json, home, &limits)
    }

    #[allow(clippy::too_many_arguments)]
    fn digest(&self, seat: &str, path: &Path, since: Option<f64>, until: Option<f64>, url: Option<String>, as_json: bool, home: &Home, limits: &Limits) -> CliAnswer {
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
        let round = |x: f64| (x * 1000.0).round() / 1000.0;
        d.push(("cost_s".into(), PyJson::Float(round(started.elapsed().as_secs_f64()))));
        d.push(("embedder_calls".into(), PyJson::int(embedder.as_ref().map_or(0, |e| e.calls as i64))));
        d.push(("embedder_s".into(), PyJson::Float(embedder.as_ref().map_or(0.0, |e| round(e.seconds)))));
        if as_json {
            let shown = PyJson::Object(d.into_iter().filter(|(k, _)| k != "calls_sorted").collect());
            return answer(vec![pyjson::dumps_spaced(&shown)], 0);
        }
        answer(digest_lines(seat, &d), 0)
    }

    fn status_check(&self, seat: &str, path: &Path, audit: bool, limits: &Limits) -> Result<StatusCheck, CliAnswer> {
        let mut target = match Snapshot::open(path, (!audit).then_some(limits.prefix_budget)) {
            Ok(target) => target,
            Err(e) => return status_read_error(seat, e),
        };
        let first = match target.first_line() {
            Ok(line) => line,
            Err(e) => return status_read_error(seat, e),
        };
        let genesis = if first.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            Some(chain::row(&first).map_err(|e| unreadable(seat, &e))?)
        };
        let log_id = genesis.as_ref().filter(|g| chain::text(g, "k") == Some("g")).and_then(|g| chain::text(g, "log")).filter(|l| !l.is_empty());
        let (Some(genesis), Some(log_id)) = (genesis.as_ref(), log_id) else {
            return Err(answer(vec![format!("{seat}: the notary log does not open with its genesis row: ALTERED at entry 0")], 1));
        };
        let budget = if audit { limits.witness_call } else { limits.witness_budget };
        let read = self.witnesses.rows(&limits.witness_root, log_id, audit, limits.pages, budget);
        let (witnessed, pk, witness_id, how) = match read {
            Ok(r) => (Some(witness::py(&r.rows)), r.pk, r.id, Some(r.read)),
            Err(why) => (None, None, why, None),
        };
        let bad_value = || answer(vec![format!("{seat}: the notary log could not be read: ValueError")], 3);
        let param = fleetd_infra::slhdsa::param(&limits.param).ok_or_else(bad_value)?;
        let box_hex = witnessed.iter().flatten().find_map(|w| chain::text(w, "box_pk").filter(|k| !k.is_empty())).or_else(|| chain::text(genesis, "pk")).unwrap_or("");
        let (box_pk, witness_pk) = fleetd_infra::crypto::hex_decode_lower(box_hex).zip(pk.as_deref().map_or(Some(None), |p| fleetd_infra::crypto::hex_decode_lower(p).map(Some))).ok_or_else(bad_value)?;
        let (words, at, entries, cold) = if audit && witnessed.is_none() {
            match target.count_entries(limits.read_chunk) {
                Ok(n) => (format!("no audit: {witness_id}"), None, Some(n), None),
                Err(e) => return status_read_error(seat, e),
            }
        } else {
            let checker = if audit {
                Arc::new(Mutex::new(Checker::new(path, param, limits.threads)))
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

    fn status(&self, seat: &str, path: &Path, as_json: bool, audit: bool, limits: &Limits) -> CliAnswer {
        let StatusCheck { words, at, entries, cold, witnessed, witness_id, how } = match self.status_check(seat, path, audit, limits) {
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
            let doc = PyJson::Object(vec![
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
                ("witness_rows".into(), PyJson::int(if any { witnessed.as_ref().map_or(0, Vec::len) as i64 } else { 0 })),
                ("cold_checks".into(), cold.map_or(PyJson::Null, |c| PyJson::int(c as i64))),
            ]);
            return answer(vec![pyjson::dumps_spaced(&doc)], rc);
        }
        let count = entries.map_or_else(|| "entry count unknown".to_owned(), |n| format!("{n} entries recorded"));
        answer(vec![format!("{seat} notary: {count}; {head}; check: {words}{against}{counters}")], rc)
    }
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

/// gen3 `read_status`: the proxy's `<log>.status.json`, or None.
pub fn read_status(path: &Path) -> Option<PyJson> {
    let mut name = path.as_os_str().to_owned();
    name.push(".status.json");
    let (bytes, _) = fleetd_infra::fs::read_no_follow(Path::new(&name), 1 << 20, false).ok()?;
    std::str::from_utf8(&bytes).ok().and_then(|t| pyjson::loads(t.trim()))
}

/// `fleet notary`: duty 1's verb (gen3 fleetd/seats/ops.py `notary`), answered from what this resident holds.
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
}

fn never_writes(_request: &Map<String, Value>) -> bool {
    false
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
        // gen3 ops.py `notary`: a lexically full SHA first selects a land's receipt (fleetd/notary.py), read in the caller's
        // checkout (or --repo) under this front's fab home, where the push rung's MAC key lives.
        if args.first().is_some_and(|w| receipt::is_sha(w)) {
            let (_, fab_home) = fleetd_gates::land::duty::homes(&self.global);
            let cwd = call.request.get("cwd").and_then(Value::as_str);
            return Ok(receipt::serve(args, cwd, &fab_home).to_value());
        }
        let home = Home {
            setting: Arc::clone(&self.setting),
            seats_dir: self.global.join("seats"),
            fleet_home: self.global.parent().unwrap_or(&self.global).to_path_buf(),
            checkpoint_dir: Some(self.state_root.join("folds")),
        };
        Ok(self.notary.answer(&home, args, true, None).to_value())
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(never_writes as Writes)
    }
}

/// `fleetd notary status SEAT --log PATH --audit` and the other forms, run as their own process (gen3 `python -m
/// fleetd.notaryread`): settings from the environment as gen3's `__main__` reads them. -> the exit code.
pub fn cold_main(args: &[String]) -> i32 {
    let mut args = args.to_vec();
    let url = std::env::var("NOTARY_EMBEDDER_URL").ok().filter(|u| !u.is_empty() && !args.iter().any(|a| a == "--embedder"));
    let seats = std::env::var("NOTARY_SEATS_DIR").map(PathBuf::from).unwrap_or_default();
    let home = Home {
        setting: env_lookup(),
        fleet_home: seats.parent().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_default(),
        seats_dir: seats,
        checkpoint_dir: None,
    };
    let out = Notary::default().answer(&home, &std::mem::take(&mut args), false, url);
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
            config_log(&seats, "alpha").as_deref(),
            Some("/tmp/synthetic-notary.log"),
            "positive control: valid seat config reads"
        );
        assert!(
            config_log(&seats, "../outside").is_none(),
            "relative traversal in seat name must be refused"
        );
        assert!(
            config_log(&seats, outside.to_str().unwrap()).is_none(),
            "absolute path in seat name must be refused"
        );
        assert!(
            config_log(&seats, "sym").is_none(),
            "symlinked seat directory must be refused"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn limits_read_does_not_panic_on_overflow_or_infinite_seconds() {
        let lookup = |k: &str| match k {
            "notary.witness_seconds" => Some(PyJson::Float(1e30)),
            "notary.embedder_timeout_s" => Some(PyJson::Float(f64::INFINITY)),
            _ => None,
        };
        let limits = Limits::read(&lookup, Path::new("/tmp"));
        assert_eq!(limits.witness_budget, Duration::from_secs(4));
        assert_eq!(limits.embedder_timeout, Duration::from_secs(30));
    }
}
