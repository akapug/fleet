//! WHAT TRIGGERS. Within 90s of the proxy's answers on a model route (`MODEL_ROUTES`): at least
//! 10 failures and successes at most 20% of all answers. A failure is a
//! 'failed in transit' answer on a held connection, or a local 'unavailable' refusal such a failure caused. Never a 429,
//! a rate-limit or cooling-down refusal, a dial or DNS failure (no connection was held), a client cancel or another route.
//!
//! THE ACT. The seat's first active `proxyaddr.units` instance is restarted through the address watcher's own act and
//! recorded in its record, at most `proxyanswers.restarts_per_hour` per seat per hour, never while the piece is off. After
//! `proxyanswers.reprobe_s` the answers since the restart are judged; otherwise the seat's lead is told ONCE per episode.
//!
//! COST. An event follower, not a scan: one inotify descriptor (`fleetd_infra::wait::Waiter`) on the seats directory and
//! each seat directory; a write to a seat's log marks it dirty, and dirty seats are read from byte cursors at most once
//! per `proxyanswers.batch_s` (the descriptor leaves the poll set until then), each read bounded by
//! `proxyanswers.read_max_bytes`. A cursor starts at the file's end. At rest (no proxy writing) it wakes for nothing. It rides
//! the address watcher's thread and adds none.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleetd_infra::wait::{Signal, Waiter};
use serde_json::{json, Value};

use crate::proxyaddr::{int, num, words, Setting};

/// Sliding window (seconds) over which proxy answers are judged.
const WINDOW_S: f64 = 90.0;
/// Maximum success share of answers inside the window that still counts as a dead upstream.
const MAX_SUCCESS_SHARE: f64 = 0.2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Ok,
    Transit,
    Refused,
}

pub const PROXY_PREFIX: &[u8] = b"[fleet proxy: ";
pub const LEGACY_PROXY_PREFIX: &[u8] = b"[fleet proxy: ";
pub const PROXY_PREFIXES: [&[u8]; 2] = [PROXY_PREFIX, LEGACY_PROXY_PREFIX];
pub const MODEL_ROUTES: [&str; 3] = ["/v1/messages", "/v1/chat/completions", "/v1/responses"];
/// A transit failure that never reached the upstream: no held connection, so a restart dials the same path.
const NOT_HELD: [&[u8]; 2] = [b"dial tcp", b"lookup "];
const RATE: [&[u8]; 3] = [b"rate limit", b"cooling down", b"rate_limit"];
pub const KEEP_EPISODES: usize = 20;
/// How often a follower that looks by time asks for a turn.
const LOOK_S: f64 = 0.25;

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

/// Whether one access-log line carries a model route as its quoted path.
pub fn model_request(line: &[u8]) -> bool {
    MODEL_ROUTES.iter().any(|r| contains(line, &[b"\"", r.as_bytes()].concat()))
}

fn final_status(line: &[u8]) -> Option<&[u8]> {
    let mut at = 0;
    let bracket = |at: &mut usize| -> Option<()> {
        if line.get(*at) != Some(&b'[') {
            return None;
        }
        let close = line[*at + 1..].iter().position(|b| *b == b']')?;
        *at += close + 2;
        (line.get(*at) == Some(&b' ')).then(|| *at += 1)
    };
    for _ in 0..3 {
        bracket(&mut at)?;
    }
    let rest = line.get(at..)?.strip_prefix(b"[gin_logger.go:")?;
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    let rest = rest[digits..].strip_prefix(b"] ").filter(|_| digits > 0)?;
    let status = rest.get(..3).filter(|s| s.iter().all(u8::is_ascii_digit))?;
    let mut rest = rest[3..].strip_prefix(b" |")?;
    for _ in 0..2 {
        let bar = rest.iter().position(|b| *b == b'|')?;
        rest = &rest[bar + 1..];
    }
    let rest = rest.strip_prefix(b" ")?;
    let word = rest.iter().take_while(|b| b.is_ascii_alphanumeric() || **b == b'_').count();
    let rest = &rest[word..];
    let space = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
    (word > 0 && space > 0 && rest.get(space) == Some(&b'"')).then_some(status)
}

/// The status of one FINAL answer on a model route, or None.
fn final_answer(line: &[u8]) -> Option<&[u8]> {
    final_status(line).filter(|_| model_request(line))
}

pub fn has_proxy_prefix(line: &[u8]) -> bool {
    PROXY_PREFIXES.iter().any(|p| contains(line, p))
}

/// OK, TRANSIT, REFUSED or None for one raw proxy log line.
pub fn classify(line: &[u8]) -> Option<Kind> {
    if !contains(line, b"gin_logger") {
        return None;
    }
    let status = final_answer(line)?;
    if status == b"200" {
        return Some(Kind::Ok);
    }
    if status == b"429" {
        return None;
    }
    let lower = line.to_ascii_lowercase();
    if RATE.iter().any(|w| contains(&lower, w)) || !has_proxy_prefix(line) {
        return None;
    }
    if contains(line, b"failed in transit") {
        return (!NOT_HELD.iter().any(|w| contains(line, w))).then_some(Kind::Transit);
    }
    (status == b"503" && contains(line, b"local refusal") && contains(line, b"unavailable")).then_some(Kind::Refused)
}

/// `H:MM:SSam PT` of an epoch, or `HH:MM:SSZ` with no tz database.
pub fn pacific(epoch: f64) -> String {
    if !epoch.is_finite() {
        return "00:00:00Z".to_owned();
    }
    // Keep `t` well away from i64::MIN/MAX so `Zone::offset_at` (`rule_day`) and `t + offset` never overflow.
    const MIN_TZ_EPOCH: f64 = -62_135_596_800.0;
    const MAX_TZ_EPOCH: f64 = 253_402_300_799.0;
    let t = epoch.floor() as i64;
    if !(MIN_TZ_EPOCH..=MAX_TZ_EPOCH).contains(&epoch) {
        let secs = t.rem_euclid(86400);
        return format!("{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60);
    }
    match fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles") {
        Ok(zone) => {
            let local = t.saturating_add(zone.offset_at(t));
            let secs = local.rem_euclid(86400);
            let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
            let h12 = if h % 12 == 0 { 12 } else { h % 12 };
            format!("{h12}:{m:02}:{s:02}{} PT", if h < 12 { "am" } else { "pm" })
        }
        Err(_) => {
            let secs = t.rem_euclid(86400);
            format!("{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
        }
    }
}

/// One seat's sliding window of answers and its episode: fire, restarted, probe due, told.
#[derive(Default, Debug)]
pub struct Judge {
    pub answers: VecDeque<(f64, Kind)>,
    pub restarts: VecDeque<f64>,
    pub restarted_at: Option<f64>,
    pub since: BTreeMap<Kind, u64>,
    pub told: bool,
    pub tried: Vec<String>,
}

impl Judge {
    pub fn add(&mut self, at: f64, kind: Kind, window: f64) {
        self.answers.push_back((at, kind));
        if self.restarted_at.is_some() {
            *self.since.entry(kind).or_default() += 1;
        }
        self.prune(at, window);
    }

    pub fn prune(&mut self, at: f64, window: f64) {
        while self.answers.front().is_some_and(|(t, _)| *t < at - window) {
            self.answers.pop_front();
        }
    }

    /// (ok, transit, refused) in the window.
    pub fn counts(&self) -> (u64, u64, u64) {
        let n = |k: Kind| self.answers.iter().filter(|(_, x)| *x == k).count() as u64;
        (n(Kind::Ok), n(Kind::Transit), n(Kind::Refused))
    }

    /// Whether the window holds a dead upstream: enough failures and almost no successes.
    pub fn due(&self, min_failures: i64, max_share: f64) -> bool {
        if !max_share.is_finite() {
            return false;
        }
        let (ok, transit, refused) = self.counts();
        let failures = transit + refused;
        failures > 0 && failures as i64 >= min_failures && ok as f64 <= max_share * (ok + failures) as f64
    }
}

/// The address watcher's half the follower acts through: its restart, its record and its piece switch.
pub trait Host {
    fn restart(&mut self, unit: &str) -> (i32, String);
    fn record(&mut self, row: Value);
    fn piece_off(&mut self) -> Option<String>;
}

#[derive(Clone, Debug, Default)]
struct Cursor {
    ino: Option<u64>,
    offset: u64,
    partial: Vec<u8>,
}

pub type NotifyLead = Box<dyn FnMut(&str, &str) -> Result<(), String> + Send>;
pub type Active = Box<dyn FnMut(&str) -> (bool, Option<String>) + Send>;

/// The follower. `seats_dir` holds `<seat>/<proxyanswers.log_name>`; `notify(seat, text)` tells the seat's lead;
/// `active(unit)` asks the manager; `now` is the monotonic clock answers are judged on, `clock` the wall clock.
pub struct Answers {
    setting: Setting,
    seats_dir: PathBuf,
    notify: Option<NotifyLead>,
    pub active: Active,
    clock: Box<dyn Fn() -> f64 + Send>,
    waiter: Option<Waiter>,
    cursors: BTreeMap<String, Cursor>,
    pub judges: BTreeMap<String, Judge>,
    pub dirty: BTreeSet<String>,
    pub next_read: f64,
    pub error: Option<String>,
    pub fired: u64,
    episodes: Vec<Value>,
}

impl Answers {
    pub fn new(setting: Setting, seats_dir: &Path, notify: Option<NotifyLead>, active: Active, clock: Box<dyn Fn() -> f64 + Send>) -> Answers {
        Answers {
            setting,
            seats_dir: seats_dir.to_path_buf(),
            notify,
            active,
            clock,
            waiter: None,
            cursors: BTreeMap::new(),
            judges: BTreeMap::new(),
            dirty: BTreeSet::new(),
            next_read: 0.0,
            error: None,
            fired: 0,
            episodes: Vec::new(),
        }
    }

    fn log_name(&self) -> String {
        /// Proxy log filename inside each seat's directory.
        const PROXY_LOG_NAME: &str = "proxy.log";
        PROXY_LOG_NAME.to_owned()
    }

    fn valid_log_name(name: &str) -> bool {
        !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
    }

    pub fn log_path(&self, seat: &str) -> PathBuf {
        self.seats_dir.join(seat).join(self.log_name())
    }

    // -- the event source

    /// Open the descriptor and watch the seats directory and each seat's. False (nothing held) where it cannot.
    pub fn start(&mut self) -> bool {
        let mut waiter = match Waiter::new(64 * 1024) {
            Ok(w) => w,
            Err(e) => {
                self.error = Some(format!("inotify_init1 failed ({e}); proxy answers are not followed"));
                return false;
            }
        };
        if waiter.watch_dir(&self.seats_dir).is_err() {
            self.error = Some(format!("the seats directory {} does not watch; proxy answers are not followed", self.seats_dir.display()));
            return false;
        }
        self.waiter = Some(waiter);
        let mut names: Vec<String> = std::fs::read_dir(&self.seats_dir).map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default();
        names.sort();
        for seat in names {
            self.follow(&seat);
        }
        true
    }

    /// Follow one seat directory from its log's current end: history is never read.
    fn follow(&mut self, seat: &str) {
        if !fleetd_infra::seat_name::valid_registered_name(seat) || self.cursors.contains_key(seat) {
            return;
        }
        let dir = self.seats_dir.join(seat);
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_dir()) {
            return;
        }
        let Some(waiter) = self.waiter.as_mut() else { return };
        if waiter.watch_dir(&dir).is_err() {
            return;
        }
        let log = self.log_name();
        let cursor = if Self::valid_log_name(&log) {
            match std::fs::symlink_metadata(dir.join(log)) {
                Ok(st) if st.file_type().is_file() => Cursor { ino: Some(st.ino()), offset: st.len(), partial: Vec::new() },
                _ => Cursor::default(),
            }
        } else {
            Cursor::default()
        };
        self.cursors.insert(seat.to_owned(), cursor);
    }

    pub fn raw_fd(&self) -> Option<RawFd> {
        self.waiter.as_ref().map(AsRawFd::as_raw_fd).filter(|fd| *fd >= 0)
    }

    /// True when the watch budget is spent and the waiter looks by time: no descriptor ever wakes the owner's poll.
    fn by_time(&self) -> bool {
        self.waiter.is_some() && self.raw_fd().is_none()
    }

    /// The descriptor joins the poll set only once the batch interval has passed: a busy log wakes once per batch.
    pub fn wants_fd(&self, now: f64) -> bool {
        self.waiter.is_some() && now >= self.next_read
    }

    /// The earliest instant this follower needs a turn: the end of a batch interval, or a re-probe. None: only an event.
    pub fn deadline(&self, now: f64) -> Option<f64> {
        let mut due: Vec<f64> = Vec::new();
        if !self.dirty.is_empty() || self.next_read > now {
            due.push(self.next_read);
        }
        let reprobe = num(&self.setting, "proxyanswers.reprobe_s");
        if self.by_time() {
            due.push(now + LOOK_S);
        }
        due.extend(self.judges.values().filter_map(|j| j.restarted_at.map(|at| at + reprobe)));
        due.into_iter().reduce(f64::min)
    }

    /// Drain the descriptor's queued events into the dirty set; never reads a log here.
    pub fn readable(&mut self) {
        let Some(waiter) = self.waiter.as_mut() else { return };
        let signals = match waiter.wait(Some(Duration::ZERO)) {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(format!("the inotify descriptor does not read ({e})"));
                return;
            }
        };
        let name = self.log_name();
        for signal in signals {
            match signal {
                Signal::Overflow => self.dirty.extend(self.cursors.keys().cloned()),
                Signal::Dir { dir, name: entry, .. } if dir == self.seats_dir => {
                    if let Some(seat) = entry.and_then(|e| e.into_string().ok()) {
                        self.follow(&seat);
                    }
                }
                Signal::Dir { dir, name: entry, .. } => {
                    let Some(seat) = dir.file_name().and_then(|s| s.to_str()).map(str::to_owned) else { continue };
                    match entry {
                        None if !self.waiter.as_ref().is_some_and(|w| w.watching(&dir)) => {
                            self.cursors.remove(&seat);
                        }
                        Some(e) if e.to_str() == Some(name.as_str()) && self.cursors.contains_key(&seat) => {
                            self.dirty.insert(seat);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    // -- the read and the judgement

    /// One turn: read the dirty seats' new lines once the batch interval allows, and run any due re-probe.
    pub fn tick(&mut self, now: f64, host: &mut dyn Host) {
        if self.by_time() {
            self.readable();
        }
        if !self.dirty.is_empty() && now >= self.next_read {
            let seats = std::mem::take(&mut self.dirty);
            self.next_read = now + num(&self.setting, "proxyanswers.batch_s");
            for seat in seats {
                if self.drain(&seat, now, host) {
                    self.dirty.insert(seat);
                }
            }
        }
        let reprobe = num(&self.setting, "proxyanswers.reprobe_s");
        let due: Vec<String> = self.judges.iter().filter(|(_, j)| j.restarted_at.is_some_and(|at| now >= at + reprobe)).map(|(s, _)| s.clone()).collect();
        for seat in due {
            self.reprobe(&seat, host);
        }
    }

    /// Feed the seat's new whole lines to its judge. -> whether bytes remain past this read's bound.
    fn drain(&mut self, seat: &str, now: f64, host: &mut dyn Host) -> bool {
        if !fleetd_infra::seat_name::valid_registered_name(seat) || !Self::valid_log_name(&self.log_name()) {
            return false;
        }
        let Some(mut cursor) = self.cursors.get(seat).cloned() else { return false };
        let limit = int(&self.setting, "proxyanswers.read_max_bytes").max(0) as u64;
        if limit == 0 {
            return false;
        }
        let path = self.log_path(seat);
        let read = (|| -> std::io::Result<(Vec<u8>, u64)> {
            // fail-open-allow: an unreadable log feeds no answer, and only answers can act; it is read again at its next write.
            let mut fh = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true)?;
            let st = fh.metadata()?;
            if !st.file_type().is_file() {
                return Err(std::io::Error::other("not a regular file"));
            }
            if cursor.ino != Some(st.ino()) || st.len() < cursor.offset {
                // A new or truncated file was written since: it is read from its start.
                cursor = Cursor { ino: Some(st.ino()), offset: 0, partial: Vec::new() };
            }
            fh.seek(SeekFrom::Start(cursor.offset))?;
            let mut data = Vec::new();
            (&mut fh).take(limit.saturating_add(1)).read_to_end(&mut data)?;
            Ok((data, st.len()))
        })();
        let Ok((mut data, size)) = read else { return false };
        let hit_cap = data.len() as u64 > limit;
        if hit_cap {
            data.truncate(limit as usize);
        }
        cursor.offset = cursor.offset.saturating_add(data.len() as u64);
        let mut joined = std::mem::take(&mut cursor.partial);
        joined.extend_from_slice(&data);
        let mut lines: Vec<&[u8]> = joined.split(|b| *b == b'\n').collect();
        let tail = lines.pop().unwrap_or_default();
        // A line longer than one read's bound keeps only its last bytes: it is no answer either way.
        cursor.partial = tail[tail.len().saturating_sub(limit as usize)..].to_vec();
        let more = hit_cap || cursor.offset < size;
        self.cursors.insert(seat.to_owned(), cursor);
        for line in lines {
            if let Some(kind) = classify(line) {
                self.feed(seat, now, kind, host);
            }
        }
        more
    }

    /// One answer at `at` (monotonic seconds); fires the act when the window holds a dead upstream.
    pub fn feed(&mut self, seat: &str, at: f64, kind: Kind, host: &mut dyn Host) {
        let window = WINDOW_S;
        let judge = self.judges.entry(seat.to_owned()).or_default();
        judge.add(at, kind, window);
        if judge.restarted_at.is_some() {
            return; // inside a re-probe: the restart's result is judged at its due time, never re-fired
        }
        const MIN_FAILURES: i64 = 10;
        if judge.due(MIN_FAILURES, MAX_SUCCESS_SHARE) {
            self.act(seat, at, host);
        }
    }

    fn valid_unit_name(unit: &str) -> bool {
        !unit.is_empty()
            && !unit.starts_with('-')
            && !unit.contains('/')
            && !unit.contains("..")
            && !unit.bytes().any(|b| b <= 0x20 || b == 0x7f)
    }

    fn unit(&mut self, seat: &str) -> (Option<String>, Option<String>) {
        if !fleetd_infra::seat_name::valid_registered_name(seat) {
            return (None, None);
        }
        let mut err = None;
        for template in words(&self.setting, "proxyaddr.units") {
            if template.matches("%s").count() == 1 && template.ends_with(".service") {
                let unit = template.replacen("%s", seat, 1);
                if !Self::valid_unit_name(&unit) {
                    continue;
                }
                let (active, read_err) = (self.active)(&unit);
                if active {
                    return (Some(unit), None);
                }
                if read_err.is_some() {
                    err = read_err;
                }
            }
        }
        (None, err)
    }

    fn act(&mut self, seat: &str, at: f64, host: &mut dyn Host) {
        let window = WINDOW_S;
        let limit = int(&self.setting, "proxyanswers.restarts_per_hour");
        let units = words(&self.setting, "proxyaddr.units");
        let (ok, transit, refused) = self.judges.get(seat).map(Judge::counts).unwrap_or_default();
        let said = format!("{transit} transit failures and {refused} local refusals against {ok} successes in {}s", window as i64);
        self.fired += 1;
        let stamp = (self.clock)();
        let off = host.piece_off();
        let (unit, unit_err) = if off.is_some() { (None, None) } else { self.unit(seat) };
        let Some(judge) = self.judges.get_mut(seat) else { return };
        judge.answers.clear();
        while judge.restarts.front().is_some_and(|t| *t < at - 3600.0) {
            judge.restarts.pop_front();
        }
        let mut row = json!({"at": (stamp * 1000.0).round() / 1000.0, "address": format!("upstream answers: {said}"), "family": "answers", "seats": [seat], "rows": []});
        let mut rows: Vec<Value> = Vec::new();
        if let Some(off) = off {
            row["why"] = json!(off);
            judge.tried.push(format!("{}: {said}; no restart ({off})", pacific(stamp)));
        } else if judge.restarts.len() as i64 >= limit {
            row["why"] = json!(format!("proxyanswers.restarts_per_hour ({limit}) already spent; nothing restarts"));
            judge.tried.push(format!("{}: {said}; no restart, {} already this hour", pacific(stamp), judge.restarts.len()));
        } else if let Some(unit) = unit {
            let (rc, err) = host.restart(&unit);
            let mut result = json!({"seat": seat, "unit": unit, "pids": [], "rc": rc, "action": if rc == 0 { "restarted" } else { "unrestartable" }});
            if rc != 0 {
                result["err"] = json!(err);
            }
            rows.push(result);
            judge.restarts.push_back(at);
            judge.tried.push(format!("{}: {said}; restarted {unit}{}", pacific(stamp), if rc == 0 { String::new() } else { format!(" and it refused ({err})") }));
            if rc == 0 {
                judge.restarted_at = Some(at);
                judge.since.clear();
            }
        } else {
            rows.push(json!({"seat": seat, "unit": null, "pids": [], "rc": 1, "action": "unrestartable",
                "err": unit_err.unwrap_or_else(|| format!("no active unit among {}", units.join(", ")))}));
            judge.tried.push(format!("{}: {said}; no active proxy unit to restart", pacific(stamp)));
        }
        let restarted = judge.restarted_at.is_some();
        let told = judge.told;
        let acted = !rows.is_empty();
        row["rows"] = Value::Array(rows);
        if acted || !told {
            // A refusal already told in this episode is counted, not re-recorded: the record is the act's, not a heartbeat's.
            host.record(row.clone());
            row["seat"] = json!(seat);
            self.episodes.push(row);
            let cut = self.episodes.len().saturating_sub(KEEP_EPISODES);
            self.episodes.drain(..cut);
        }
        if !restarted {
            self.tell(seat);
        }
    }

    fn reprobe(&mut self, seat: &str, host: &mut dyn Host) {
        let reprobe = num(&self.setting, "proxyanswers.reprobe_s");
        let stamp = (self.clock)();
        let Some(judge) = self.judges.get_mut(seat) else { return };
        let ok = judge.since.get(&Kind::Ok).copied().unwrap_or(0);
        let failures = judge.since.get(&Kind::Transit).copied().unwrap_or(0) + judge.since.get(&Kind::Refused).copied().unwrap_or(0);
        judge.restarted_at = None;
        if ok > 0 && ok > failures {
            judge.tried.push(format!("re-probe: {ok} successes, {failures} failures in {}s after the restart; it held", reprobe as i64));
            judge.told = false;
            judge.tried.clear();
            host.record(json!({"at": (stamp * 1000.0).round() / 1000.0, "address": format!("upstream answers: re-probe held ({ok} ok, {failures} failed)"),
                "family": "answers", "seats": [], "rows": [], "why": format!("{seat} recovered")}));
            return;
        }
        judge.tried.push(format!("re-probe: {ok} successes, {failures} failures in {}s after the restart; it did not hold", reprobe as i64));
        host.record(json!({"at": (stamp * 1000.0).round() / 1000.0, "address": format!("upstream answers: re-probe did not hold ({ok} ok, {failures} failed)"),
            "family": "answers", "seats": [], "rows": [], "why": format!("{seat} still failing")}));
        self.tell(seat);
    }

    /// The lead hears once per episode, with every step tried; an episode ends only on a re-probe that held.
    fn tell(&mut self, seat: &str) {
        let Some(judge) = self.judges.get_mut(seat) else { return };
        if judge.told || self.notify.is_none() {
            return;
        }
        judge.told = true;
        let tried = judge.tried[judge.tried.len().saturating_sub(4)..].join(" | ");
        let text = format!(
            "PROXY ANSWERS: {seat}'s proxy keeps failing upstream in transit. Tried: {tried}. A restart drops held connections and local benches; when it does not hold, the upstream path is the suspect (read: fleet proxywatch addr)."
        );
        if let Some(notify) = self.notify.as_mut() {
            if let Err(why) = notify(seat, &text) {
                self.error = Some(format!("proxy answers notice failed: {why}"));
            }
        }
    }

    pub fn status(&self) -> Value {
        json!({"following": self.waiter.is_some(), "seats": self.cursors.len(), "fired": self.fired, "error": self.error, "episodes": self.episodes})
    }

    pub fn close(&mut self) {
        self.waiter = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct RecHost {
        restarts: Vec<String>,
    }

    impl Host for RecHost {
        fn restart(&mut self, unit: &str) -> (i32, String) {
            self.restarts.push(unit.to_owned());
            (0, String::new())
        }
        fn record(&mut self, _row: Value) {}
        fn piece_off(&mut self) -> Option<String> {
            None
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nonce = fleetd_infra::crypto::hex_encode(
                &fleetd_infra::crypto::random_bytes::<6>().unwrap(),
            );
            let dir = std::env::temp_dir().join(format!(
                "proxyanswers-audit-{tag}-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // danger: stuck: with the watch budget spent no descriptor wakes the poll, and a dead upstream is never restarted.
    #[test]
    fn a_follower_that_looks_by_time_still_reads_its_logs() {
        let tmp = TempDir::new("by-time");
        let seat_dir = tmp.0.join("lead-seat");
        std::fs::create_dir_all(&seat_dir).unwrap();
        let log = seat_dir.join("proxy.log");
        std::fs::write(&log, b"").unwrap();
        let setting = crate::proxyaddr::defaults(&[("proxyanswers.batch_s", json!(0.0))]);
        let mut answers = Answers::new(setting, &tmp.0, None, Box::new(|_| (false, None)), Box::new(|| 1_762_899_720.0));
        {
            // Spend the process's watch budget only while the follower opens its waiter.
            let mut held = Vec::new();
            while held.len() < 4096 {
                let w = Waiter::new(64).unwrap();
                let by_time = w.as_raw_fd() < 0;
                held.push(w);
                if by_time {
                    break;
                }
            }
            assert!(answers.start());
        }
        assert_eq!(answers.raw_fd(), None, "a waiter that looks by time has no descriptor to poll");
        assert!(answers.deadline(0.0).is_some_and(|due| due <= 1.0), "it must ask for its own turn");
        std::fs::write(&log, b"[2026-11-11 14:00:00] [masked00] [info ] [gin_logger.go:177] 200 |   5.1s |   127.0.0.1 | POST    \"/v1/messages?beta=true\"\n").unwrap();
        let mut host = RecHost { restarts: Vec::new() };
        for i in 0..40 {
            // The owner's turn: poll until the follower's own deadline, then tick.
            let now = 10.0 + f64::from(i);
            let due = answers.deadline(now).expect("a follower that looks by time has a deadline");
            fleetd_infra::wait::readable(&[], Some(Duration::from_secs_f64((due - now).max(0.0)))).unwrap();
            answers.tick(now, &mut host);
            if answers.judges.contains_key("lead-seat") {
                break;
            }
        }
        assert_eq!(answers.judges.get("lead-seat").map_or(0, |j| j.answers.len()), 1, "the new line was never read");
    }

    #[test]
    fn unit_rejects_option_injection_control_chars_and_invalid_seat() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_a = Arc::clone(&seen);
        let setting = crate::proxyaddr::defaults(&[(
            "proxyaddr.units",
            json!([
                "--host=evil:%s.service",
                "-bad-%s.service",
                "bad\n%s.service",
                "bad/%s.service",
                "../%s.service"
            ]),
        )]);
        let mut answers = Answers::new(
            setting,
            Path::new("/nonexistent"),
            None,
            Box::new(move |u: &str| {
                seen_a.lock().unwrap().push(u.to_owned());
                (true, None)
            }),
            Box::new(|| 1_762_899_720.0),
        );
        let mut host = RecHost { restarts: Vec::new() };
        for i in 0..10 {
            answers.feed("lead-seat", 100.0 + f64::from(i), Kind::Transit, &mut host);
        }
        let got = seen.lock().unwrap();
        assert!(got.is_empty(), "malicious template reached active: {got:?}");
        assert!(host.restarts.is_empty(), "malicious template reached restart: {:?}", host.restarts);

        let seen_b = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_b2 = Arc::clone(&seen_b);
        let setting_b = crate::proxyaddr::defaults(&[("proxyaddr.units", json!(["%s.service"]))]);
        let mut answers_b = Answers::new(
            setting_b,
            Path::new("/nonexistent"),
            None,
            Box::new(move |u: &str| {
                seen_b2.lock().unwrap().push(u.to_owned());
                (true, None)
            }),
            Box::new(|| 1_762_899_720.0),
        );
        let mut host_b = RecHost { restarts: Vec::new() };
        for i in 0..10 {
            answers_b.feed("--evil", 100.0 + f64::from(i), Kind::Transit, &mut host_b);
        }
        let got_b = seen_b.lock().unwrap();
        assert!(got_b.is_empty(), "invalid seat reached active: {got_b:?}");
        assert!(host_b.restarts.is_empty(), "invalid seat reached restart: {:?}", host_b.restarts);
    }

    #[test]
    fn drain_enforces_read_max_bytes_strictly_and_handles_zero_cap() {
        let ok_line: &[u8] = br#"[2026-11-11 14:00:00] [masked00] [info ] [gin_logger.go:177] 200 |   5.1s |   127.0.0.1 | POST    "/v1/messages?beta=true""#;
        let limit = ok_line.len() as i64;
        let payload = [ok_line, b"\n"].concat();

        let tmp = TempDir::new("cap");
        let seat_dir = tmp.0.join("lead-seat");
        std::fs::create_dir_all(&seat_dir).unwrap();
        let log = seat_dir.join("proxy.log");
        std::fs::write(&log, b"").unwrap();

        let setting = crate::proxyaddr::defaults(&[
            ("proxyanswers.batch_s", json!(0.0)),
            ("proxyanswers.read_max_bytes", json!(limit)),
        ]);
        let mut answers = Answers::new(
            setting,
            &tmp.0,
            None,
            Box::new(|_| (false, None)),
            Box::new(|| 1_762_899_720.0),
        );
        assert!(answers.start());

        std::fs::write(&log, &payload).unwrap();
        answers.dirty.insert("lead-seat".to_owned());
        let mut host = RecHost { restarts: Vec::new() };
        answers.tick(10.0, &mut host);
        assert_eq!(
            answers.judges.get("lead-seat").map_or(0, |j| j.answers.len()),
            0,
            "first batch exceeded read_max_bytes by consuming the trailing newline"
        );
        assert!(
            answers.dirty.contains("lead-seat"),
            "seat must remain dirty when bytes remain past read_max_bytes"
        );

        answers.tick(20.0, &mut host);
        assert_eq!(answers.judges["lead-seat"].answers.len(), 1);
        assert!(!answers.dirty.contains("lead-seat"));

        let tmp0 = TempDir::new("cap0");
        let seat_dir0 = tmp0.0.join("lead-seat");
        std::fs::create_dir_all(&seat_dir0).unwrap();
        let log0 = seat_dir0.join("proxy.log");
        std::fs::write(&log0, b"").unwrap();
        let setting0 = crate::proxyaddr::defaults(&[
            ("proxyanswers.batch_s", json!(0.0)),
            ("proxyanswers.read_max_bytes", json!(0)),
        ]);
        let mut answers0 = Answers::new(
            setting0,
            &tmp0.0,
            None,
            Box::new(|_| (false, None)),
            Box::new(|| 1_762_899_720.0),
        );
        assert!(answers0.start());
        std::fs::write(&log0, &payload).unwrap();
        answers0.dirty.insert("lead-seat".to_owned());
        answers0.tick(10.0, &mut host);
        assert!(
            !answers0.dirty.contains("lead-seat"),
            "zero read_max_bytes must not read 1 byte and spin dirty"
        );
        assert!(!answers0.judges.contains_key("lead-seat"));
    }
}
