use super::*;

pub(super) const RECORD_CACHE_CAP: usize = 1024;
const RECORD_RACY_S: f64 = 2.0;
type RecordStamp = (u64, u64, u64, u32, i128, i128);
type CachedRecord = (RecordStamp, u64, Arc<Map<String, Value>>);

/// Bounded, stat-keyed cache of settled `<records>/<seat>.json` documents held by [`SeatsDuty`],
/// pruned to the live seat register on every `wall_turns` pass.
#[derive(Default)]
pub(super) struct SeatRecordCache {
    entries: BTreeMap<PathBuf, CachedRecord>,
}

impl SeatRecordCache {
    pub(super) fn retain_names(&mut self, register: &Register, names: &BTreeSet<String>) {
        let keep: BTreeSet<PathBuf> = names.iter().map(|s| register.own_path(s)).collect();
        self.entries.retain(|path, _| keep.contains(path));
    }

    pub(super) fn invalidate(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    pub(super) fn fill_reading(&self, reading: fleetd_infra::heap::Reading) -> fleetd_infra::heap::Reading {
        let bytes: u64 = self.entries.iter()
            .map(|(p, (_, file_len, _))| p.as_os_str().len() as u64 + *file_len + 128)
            .sum();
        reading.entries(self.entries.len()).bytes(bytes).estimate()
    }
}

fn record_stat_at(path: &Path, now: f64) -> Option<(RecordStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
        .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    let settled = now - changed >= RECORD_RACY_S;
    Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), settled))
}

/// The wall memory keeps only the seats the register still names (12-07 heap census: one told wall and one owed turn per
/// seat ever walled, never dropped). A seat the register no longer names has no turn the pass could take.
pub(super) fn forget_gone_seats(walls: &mut (crate::health::WallWatcher, crate::wallturn::Owing), names: &BTreeSet<String>) {
    walls.0.notified.retain(|seat, _| names.contains(seat));
    walls.1.owed.retain(|seat, _| names.contains(seat));
}

impl<'a> ParkSeams<'a> {
    pub(crate) fn new(duty: &'a SeatsDuty, register: &'a Register, fleet_held: Option<&'a dyn Fn() -> Option<bool>>, waker: Option<DutyWaker<'a>>, pager: Option<&'a crate::wallturn::Pager<'a>>, now: f64) -> Self {
        ParkSeams { duty, register, fleet_held, waker, pager, now }
    }

    /// The freezer's spec for one seat: the wall-hold front's own shape over this duty's home (`<home>/_global`).
    fn freeze_spec(&self, seat: &str) -> Result<crate::wallfront::FrontSpec, String> {
        let global = &self.duty.global_dir;
        let home = global.parent().filter(|_| global.file_name().is_some_and(|n| n == "_global")).ok_or_else(|| format!("the fleet global {} is not <home>/_global, so no freeze record can be placed", global.display()))?;
        let settings = read_settings_map(global).map(|m| m.into_iter().collect()).unwrap_or_default();
        Ok(crate::wallfront::FrontSpec { seat: seat.to_owned(), upstream_port: 0, port: 0, route: PathBuf::new(), fleet_home: home.to_path_buf(), state_root: self.duty.state_root.clone(), chat_dir: self.duty.chat_dir.clone().unwrap_or_default(), settings })
    }

    fn birth(&self, pid: i64) -> Option<u64> {
        let pid = i32::try_from(pid).ok()?;
        crate::wake::rebind::proc_birth_identity(&self.duty.proc_root, pid)?.strip_prefix("proc:")?.parse().ok()
    }
}

/// The caller `fleet seat relaunch` sees when the wall worker relaunches a seat (gen3 `wallpark.worker_caller`).
struct WorkerRoster;

impl fleetd_infra::duty::Roster for WorkerRoster {
    fn known(&self, _: &str) -> Option<bool> { None }
}

impl crate::wallpark::Seams for ParkSeams<'_> {
    fn register(&self) -> &Register { self.register }
    fn chat_dir(&self) -> Option<&Path> { self.duty.chat_dir.as_deref() }
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        use crate::recipe::Settings;
        DutyRecipeSettings { global: &self.duty.global_dir }.setting(key)
    }

    /// gen3 `_lease_free`: a live grant held by the seat in the custody book (`fleetd_infra::claimsbook`), then
    /// `desired-down.json` beside an imported seat. A book or a grant that does not read is None, and the caller parks nothing.
    fn lease_free(&self, seat: &str, _record: &Map<String, Value>) -> Option<bool> {
        let root = &self.duty.global_dir;
        let settings = read_settings_cached(root).ok()?;
        let path = fleetd_infra::claimsbook::path_in(root, &settings).ok()?;
        let book = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => { let Value::Object(book) = fleetd_infra::json::decode_strict(&bytes).ok()? else { return None }; book }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(_) => return None,
        };
        for (_, grant) in book.iter().filter(|(k, _)| k.as_str() != "_fence") {
            let row = grant.as_object()?;
            if row.get("exp_wall").is_some_and(|w| w.as_f64().is_none_or(|f| !f.is_finite())) { return None; }
            if row.get("holder").and_then(Value::as_str) == Some(seat) && fleetd_infra::claimsbook::live(grant, self.now) { return Some(false); }
        }
        if let Some((_, dir)) = self.register.try_index().ok()?.get(seat) {
            match fleetd_infra::fs::read_regular(&Path::new(dir).join("desired-down.json")) {
                Ok(bytes) => return match fleetd_infra::json::decode_strict(&bytes) { Ok(Value::Object(_)) => Some(false), _ => None },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        Some(true)
    }

    fn fleet_held(&self) -> Option<bool> {
        match self.fleet_held {
            Some(read) => read(),
            None => crate::admission::fleet_held(self.duty.global()),
        }
    }

    fn rest_holds(&self, seat: &str, now: f64) -> Result<bool, String> {
        match crate::wake::read::rest_record(&self.duty.global_dir, seat) {
            crate::wake::Reader::Unknown(why) => Err(why.to_string()),
            crate::wake::Reader::Read(rest) => Ok(!crate::wake::rest::over(&rest, now)),
            crate::wake::Reader::Absent => Ok(false),
        }
    }

    fn facts(&self, seat: &str, _now: f64) -> crate::wallpark::Facts {
        let Ok((_, f)) = self.duty.verdict_with(seat, &self.duty.walk_census(), &self.duty.proc_root) else { return crate::wallpark::Facts::default() };
        let word = |fact: &crate::Fact| fact.as_word().map(str::to_owned);
        let flag = |fact: &crate::Fact| match fact { crate::Fact::Bool(b) => Some(*b), _ => None };
        crate::wallpark::Facts { program: word(&f.program), line: word(&f.line), turn: word(&f.turn), retired: flag(&f.retired), paused: flag(&f.paused), frozen: flag(&f.frozen), saved: flag(&f.saved), settings: word(&f.settings) }
    }

    fn census(&self, seat: &str) -> Result<Vec<crate::wallpark::Row>, String> {
        let census = self.duty.walk_census();
        if !census.complete() {
            return Err("the process census did not read complete".into());
        }
        let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
        Ok(census.rows.iter().filter(|r| pids.contains(&r.pid)).map(|r| crate::wallpark::Row {
            pid: i64::from(r.pid), session: r.session.clone(), home: r.home.clone(), comm: r.comm.clone(), child: r.child, headless: r.headless, pane: r.pane.clone(), leader: r.leader.map(i64::from),
        }).collect())
    }

    fn starttime(&self, pid: i64) -> Option<u64> { self.birth(pid) }

    fn panes(&self, _host: Option<&str>) -> Result<Vec<crate::wallpark::Pane>, String> {
        Ok(self.duty.read_panes()?.into_iter().map(|p| crate::wallpark::Pane { handle: p.handle, alive: p.alive, leader: p.leader.map(i64::from) }).collect())
    }

    /// gen3 `seats.pane_wall`: the wall's dated reset read off the seat's pane tail (gen5's wall reader, [`crate::wallfront::wall_of`]).
    fn pane_wall(&self, _seat: &str, record: &Map<String, Value>, now: f64) -> Option<crate::wallpark::Reset> {
        let tail = self.duty.pane_tail(record, 200, now, true).0?;
        crate::wallfront::wall_of(&tail, now).map(|w| crate::wallpark::Reset { at: w.at, zone: None })
    }

    /// The cgroup freeze of the seat's `agents-<seat>.slice` (gen3 `freezeverb` through `interrupts.freeze`). A seat with
    /// no slice (a vendor CLI's pane scope: gen3 `freezeverb._pid_targets` is not ported) refuses, and the park falls
    /// back to the stop or the watch.
    fn freeze(&self, seat: &str, until: f64, because: &str, now: f64, _record: &Map<String, Value>, _process: crate::wallpark::Birth) -> Result<(), String> {
        use crate::wallfront::Freezer;
        match crate::wallfront::NativeFreezer.freeze(&self.freeze_spec(seat)?, until, because, now)? {
            Some(_) => Ok(()),
            None => Err(format!("no agents slice holds {seat}'s tree on this box")),
        }
    }

    fn freeze_retained(&self, seat: &str) -> Result<bool, String> {
        use crate::wallfront::Freezer;
        let spec = self.freeze_spec(seat)?;
        crate::wallfront::NativeFreezer.read(&spec.global_dir(), &spec.freeze_record_dir(), seat).map(|rec| rec.is_some())
    }

    fn thaw(&self, seat: &str) -> (Option<bool>, Option<String>) {
        use crate::wallfront::Freezer;
        match self.freeze_spec(seat).and_then(|spec| crate::wallfront::NativeFreezer.thaw(&spec, self.now)) {
            Ok(done) => (Some(done), None),
            Err(why) => (Some(false), Some(why)),
        }
    }

    /// gen3 `verbs._stop_pane`: the stop set is [`crate::lifecycle::stop_plan`]'s (ONE window, a census that did not read
    /// refuses); the pane closes on its host and every pid of the window is waited out for `lifecycle::EXIT_WAIT_S`.
    fn stop_pane(&self, seat: &str, record: &Map<String, Value>) -> Result<(), String> {
        let rec = crate::SeatRecord::from_bytes(&serde_json::to_vec(record).map_err(|e| e.to_string())?).map_err(|e| format!("{seat}'s record does not read: {e}"))?;
        let census = self.duty.walk_census();
        let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
        let view = crate::lifecycle::ProcessView {
            rows: census.rows.iter().filter(|r| pids.contains(&r.pid)).map(crate::gather::process_row).collect(),
            complete: census.complete(),
            unreadable: census.unreadable().first().map(|(source, why)| format!("{source:?}: {why}")),
        };
        let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty());
        let live = match handle { Some(h) => self.duty.read_panes().map_err(|e| format!("{seat}'s pane inventory is UNKNOWN: {e}"))?.iter().any(|p| p.alive && p.handle == h), None => false };
        let plan = crate::lifecycle::stop_plan(&rec, &view, live)?;
        if !plan.had {
            return Ok(());
        }
        if let (true, Some(handle)) = (live, handle) {
            resolve_host(self.duty, record.get("pane_host").and_then(Value::as_str), "park")?.stop(handle).map_err(|e| format!("{seat}'s pane {handle} did not stop: {e}"))?;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(crate::lifecycle::EXIT_WAIT_S);
        loop {
            let left: Vec<i64> = plan.pids.iter().copied().filter(|pid| self.birth(*pid).is_some()).collect();
            if left.is_empty() {
                self.duty.invalidate_census_cache();
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("{seat}'s window did not end: pid {} still runs", left.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")));
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }

    /// The wake's relaunch is `fleet seat relaunch SEAT` as the wall worker: a gone seat starts on its own session (a
    /// vendor CLI on its recorded recipe), under every refusal that verb makes.
    fn relaunch(&self, seat: &str) -> Result<(), String> {
        let caller = json!({"name": crate::wallturn::SENDER, "capabilities": ["seats.manage"]});
        let request = Map::from_iter([("words".to_owned(), json!(["seat", "relaunch", seat]))]);
        let call = Call { op: WORDS_OP, request: &request, caller: Some(&caller), roster: &WorkerRoster, deadline: std::time::Instant::now() + std::time::Duration::from_secs(120) };
        let answer = relaunch_seat(self.duty, &call, &[seat.to_owned()], RelaunchAnswer::AtEnd);
        self.duty.invalidate_census_cache();
        if answer.rc == 0 { Ok(()) } else { Err(answer.lines.into_iter().chain(answer.notes).collect::<Vec<_>>().join(" ")) }
    }

    fn look(&self, seat: &str, line: &str, key: &str, stated: f64) -> (String, String) {
        let knobs = crate::wallturn::Knobs::read(&DutyRecipeSettings { global: &self.duty.global_dir });
        // The wake's typed turn goes through the waker BOUND to the episode now due (main 9a7bedcbbd): its holds read
        // this seat's own wake_due park as the custody it carries, never as a wall that refuses the turn, and recheck
        // the wake policy at the send. An episode that does not read is a waker with no binding, which then refuses.
        let id = self.register.get_map(seat).ok().flatten()
            .and_then(|r| crate::lifecycle::episode(&Value::Object(r)).ok().flatten()).map(|e| e.id);
        let fleet_held = || crate::wallpark::Seams::fleet_held(self);
        let waking = id.as_deref().map(|id| WatchWake { seat, id, now: self.now, fleet_held: Some(&fleet_held) });
        let bound = self.waker.map(|w| DutyWaker { waking: waking.as_ref(), ..w });
        crate::wallturn::type_continue(bound.as_ref().map(|w| w as &dyn crate::wallturn::Waker), seat, line, key, stated, knobs.tolerance_s)
    }

    fn page(&self, record: &Map<String, Value>, seat: &str, stated: f64, misses: i64, status: &str, detail: &str, key: &str) -> Option<String> {
        crate::wallturn::page_missed_turn(self.pager, record, seat, stated, misses, status, detail, key)
    }

    fn progress(&self, seat: &str, record: &Map<String, Value>, since: f64) -> Option<(f64, String)> {
        self.duty.seat_progress(seat, record, since)
    }
}

/// The pane lines the agy switch reads for its quota banner (`SeatsDuty::pane_wall`; gen3 Seats.pane_wall's tail).
const PANE_WALL_LINES: usize = 200;

impl DutyWaker<'_> {
    fn ledger_path(&self, seat: &str) -> Option<PathBuf> {
        self.duty.chat_dir.as_deref().map(|chat| crate::wake::panewake::ledger_path(chat, seat))
    }
}

impl crate::wallturn::Waker for DutyWaker<'_> {
    fn typed_rows(&self, seat: &str) -> BTreeMap<String, Value> {
        self.ledger_path(seat).map(|p| crate::wake::panewake::Ledger::lenient(crate::wake::read::read_regular(&p)).rows).unwrap_or_default()
    }

    fn resume(&self, seat: &str, line: &str, key: &str) -> Result<Option<(String, String)>, String> {
        let Some(record) = self.register.get_map(seat).map_err(|e| e.to_string())? else { return Ok(None) };
        let Some(handle) = record.get("handle").and_then(Value::as_str) else { return Ok(None) };
        let path = self.ledger_path(seat);
        let mut ledger = path.as_ref().map(|p| crate::wake::panewake::Ledger::lenient(crate::wake::read::read_regular(p))).unwrap_or_default();
        let census = self.duty.walk_census();
        let turn = |record: &Map<String, Value>| {
            // A vendor CLI with no hook session has no hook/transcript sensor: its turn sensor IS its screen (the idle marker
            // the fact pass reads), so its wall wake reads that, never "unknown" (12-13: a Devin seat's wake read busy on
            // "the seat record names no session" and its continue turn was never typed). A Devin seat reads its screen whatever
            // its record names: the session there is its lock's (crate::devinstore::locked_session), and a hook record gone
            // quiet behind a wall reads unknown, the same silence.
            let unhooked_vendor = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI)
                && (record.get("session").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty())
                    || crate::recipe::family_of(record).is_some_and(|f| f.name == "devin"));
            if self.waking.is_some() && !unhooked_vendor {
                // verdict_with's lightweight facts do not read turn counters. Use the seat's
                // hook/transcript sensor, not the fact that its pane or process exists.
                use crate::gather::{keys, session_hook_turn};
                let current = UtcTimestamp::now().ok_or("current wall clock did not read")?.as_unix_f64();
                let settings = read_settings_map(&self.duty.global_dir)?;
                let number = |key: &str| match settings.get(key) {
                    Some(v) => v.as_f64().filter(|v| v.is_finite() && *v >= 0.0).ok_or_else(|| format!("setting {key} did not read")),
                    None => match key {
                        keys::TRANSCRIPT_TAIL_BYTES => Ok(262_144.0),
                        keys::IDLE_OWING_S => Ok(600.0),
                        keys::HOOK_RECENT_S => Ok(300.0),
                        crate::working::WORKING_WRITE_S => Ok(crate::working::WORKING_WRITE_DEFAULT_S),
                        _ => Err(format!("setting {key} is missing")),
                    },
                };
                let (word, why) = match record.get("session").and_then(Value::as_str) {
                    Some(session) => session_hook_turn(&self.duty.global_dir, session, current, record,
                        number(keys::IDLE_OWING_S)?, number(keys::HOOK_RECENT_S)?, number(keys::TRANSCRIPT_TAIL_BYTES)? as u64,
                        number(crate::working::WORKING_WRITE_S)?),
                    None => (None, "the seat record names no session".to_owned()),
                };
                let turn = match word {
                    Some("IDLE") => crate::state::TURN_BETWEEN,
                    Some("ERRORED") => crate::state::TURN_ERRORED,
                    Some("BUSY") => crate::state::TURN_MID,
                    Some(w) if w == crate::working::WORKING => crate::state::TURN_MID,
                    _ => "unknown",
                };
                return Ok((turn.to_owned(), why));
            }
            let (_, facts) = self.duty.verdict_with(seat, &census, &self.duty.proc_root)?;
            if facts.program != crate::Fact::word(crate::state::RUNNING) {
                let why = facts.details.get("program").cloned().filter(|w| !w.is_empty())
                    .unwrap_or_else(|| "no live CLI process of this seat".to_owned());
                return Ok(("not-running".to_owned(), why));
            }
            Ok((facts.turn.as_word().unwrap_or("unknown").to_owned(), facts.details.get("turn").cloned().unwrap_or_default()))
        };
        let clock = std::cell::Cell::new(self.now);
        let holds = DutyHolds { duty: self.duty, register: self.register, waking: self.waking };
        let before = ledger.rows.clone();
        let out = crate::wake::panewake::continue_pane(
            seat, &record, &|| self.register.get_map(seat).ok().flatten(), self.host_name, handle,
            &|r| {
                if crate::census::remote_node(&Value::Object(r.clone())).is_some() { return None; }
                let bound_host = r.get("pane_host").and_then(Value::as_str);
                if bound_host.is_some_and(|h| h != self.host_name) { return None; }
                if self.waking.is_some() && bound_host != Some(self.host_name) { return None; }
                r.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).map(|h| (self.host_name.to_owned(), h.to_owned()))
            },
            &turn, Some(&holds), self.host, self.settings, &mut ledger, line, key,
            &mut || clock.get(), &mut |dt| { clock.set(clock.get() + dt); std::thread::sleep(fleetd_infra::time::safe_duration_secs(dt)); },
        );
        if matches!(out.status, "sent" | "noticed" | "stuck") || ledger.rows != before {
            if let (Some(p), Ok(bytes)) = (path, ledger.to_bytes()) {
                let _ = p.parent().map(std::fs::create_dir_all);
                let _ = fleetd_infra::fs::replace_atomic(&p, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
            }
        }
        Ok(Some((out.status.to_owned(), out.why)))
    }
}

impl SeatsDuty {
    /// The quota banner on `seat`'s own pane by its wall pattern (gen3 `Seats.pane_wall` as agyswitch `walled` reads
    /// it): `Some(banner)` when the newest turn shows the wall, None when it shows none, Err when the pane or the pattern
    /// did not read.
    pub fn pane_wall(&self, seat: &str, now: f64) -> Result<Option<String>, String> {
        let record = self.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?.ok_or("no seat record")?;
        let (tail, why) = self.pane_tail(&record, PANE_WALL_LINES, now, true);
        let tail = tail.ok_or_else(|| why.unwrap_or_else(|| "its pane did not read".to_owned()))?;
        match crate::health::pane_line_state(&record, &DutyRecipeSettings { global: &self.global_dir }, &tail, now) {
            (crate::state::LINE_REFUSING, banner) => Ok(Some(banner)),
            (crate::state::LINE_CLEAR, _) => Ok(None),
            (_, why) => Err(why),
        }
    }

    /// The reset a seat's family meter states for its timeless quota wall's `window` (gen3 wallhold.py `_devin_accounts` +
    /// `_devin_quota_reset`; the reading `fleet creds` shows): the money readers' snapshot (`planner.money_record` under the
    /// fleet global, the devin-user-status reader) for the account whose credential the seat's data home holds. That home is
    /// its launch line's `XDG_DATA_HOME`, else `<seats>/<seat>/devin-cli`; the `<seats>` entry holding it is the credential's
    /// seat, whose family the reading names. None when any step does not read (or the window has no meter): the wall is
    /// then UNKNOWN, never dated by gen3's fallback 08:00 UTC boundary.
    pub(crate) fn meter_reset(&self, seat: &str, record: &Map<String, Value>, window: &str, now: f64) -> Option<f64> {
        let label = match window { "daily" => "1d", "weekly" => "7d", _ => return None };
        if crate::recipe::family_of(record).map(|f| f.name) != Some("devin") { return None; }
        let seats_root = self.global_dir.join("seats");
        let data_home = record.get("agent_cmd").and_then(Value::as_str)
            .and_then(|cmd| crate::recipe::launch_env(cmd).into_iter().rev().find(|(name, _)| name == "XDG_DATA_HOME").map(|(_, v)| v))
            .filter(|home| home.starts_with('/')).map(PathBuf::from)
            .unwrap_or_else(|| seats_root.join(seat).join("devin-cli"));
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let entry = canon(&data_home).strip_prefix(canon(&seats_root)).ok()?.components().next()?.as_os_str().to_str()?.to_owned();
        let family = self.register().get_map(&entry).ok().flatten()
            .and_then(|r| r.get("family").and_then(Value::as_str).filter(|f| !f.is_empty()).map(str::to_owned))
            .unwrap_or(entry);
        use crate::recipe::Settings;
        let snapshot = match (DutyRecipeSettings { global: &self.global_dir }).setting("planner.money_record") {
            crate::recipe::Lookup::Value(Value::String(rel)) if !rel.trim().is_empty() => rel,
            _ => ".state/money-readers.json".to_owned(),
        };
        let snap: Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&self.global_dir.join(snapshot)).ok()?).ok()?;
        snap.get("readings")?.as_array()?.iter()
            .filter(|r| r["reader"] == "devin-user-status" && r["status"] == "ok")
            .filter(|r| r["families"].as_array().is_some_and(|f| f.iter().any(|name| name.as_str() == Some(family.as_str()))))
            .flat_map(|r| r["windows"].as_array().into_iter().flatten())
            .filter(|w| w["label"] == label)
            .filter_map(|w| w["reset_at"].as_f64())
            .filter(|at| at.is_finite() && *at > now)
            .reduce(f64::max)
    }

    pub(crate) fn wall_turn_typed_rows(&self, seat: &str) -> BTreeMap<String, Value> {
        self.chat_dir.as_deref()
            .map(|chat| crate::wake::panewake::Ledger::lenient(crate::wake::read::read_regular(&crate::wake::panewake::ledger_path(chat, seat))).rows)
            .unwrap_or_default()
    }

    pub(crate) fn resume_wall_turn(&self, seat: &str, line: &str, key: &str, now: f64) -> Result<Option<(String, String)>, String> {
        let rsettings = DutyRecipeSettings { global: &self.global_dir };
        let Some((name, host)) = crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).map_err(|e| e.to_string())? else {
            return Ok(Some(("unbound".into(), "no pane host is bound here".into())));
        };
        let register = self.register();
        let waker = DutyWaker { duty: self, register: &register, host_name: &name, host: host.as_ref(), settings: &rsettings, now, waking: None };
        crate::wallturn::Waker::resume(&waker, seat, line, key)
    }

    /// Read a single seat's record through the bounded stat-stamped record cache (zero full-register walk).
    pub fn seat_record(&self, seat: &str) -> Result<Option<Map<String, Value>>, crate::Error> {
        self.cached_seat_record(&self.register(), seat)
            .map(|opt| opt.map(|arc| (*arc).clone()))
    }

    pub(crate) fn cached_seat_record(&self, register: &Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        self.cached_seat_record_at(register, seat, now)
    }

    pub(super) fn cached_seat_record_at(&self, register: &Register, seat: &str, now: f64) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        let own_path = register.own_path(seat);
        let before = record_stat_at(&own_path, now);
        if let Some((stamp, true)) = before {
            if let Ok(cache) = self.seat_records.lock() {
                if let Some((cached_stamp, _, doc)) = cache.entries.get(&own_path) {
                    if *cached_stamp == stamp {
                        return Ok(Some(Arc::clone(doc)));
                    }
                }
            }
        }
        match register.get_map(seat) {
            Ok(Some(map)) => {
                let doc = Arc::new(map);
                if let Ok(mut cache) = self.seat_records.lock() {
                    if let Some((stamp, true)) = before {
                        if record_stat_at(&own_path, now).is_some_and(|(after, settled)| settled && after == stamp) {
                            while cache.entries.len() >= RECORD_CACHE_CAP && !cache.entries.contains_key(&own_path) {
                                if let Some(first) = cache.entries.keys().next().cloned() {
                                    cache.entries.remove(&first);
                                } else {
                                    break;
                                }
                            }
                            cache.entries.insert(own_path, (stamp, stamp.2, Arc::clone(&doc)));
                        } else {
                            cache.entries.remove(&own_path);
                        }
                    } else {
                        cache.entries.remove(&own_path);
                    }
                }
                Ok(Some(doc))
            }
            Ok(None) => {
                if let Ok(mut cache) = self.seat_records.lock() {
                    cache.entries.remove(&own_path);
                }
                Ok(None)
            }
            Err(err) => {
                if let Ok(mut cache) = self.seat_records.lock() {
                    cache.entries.remove(&own_path);
                }
                Err(err)
            }
        }
    }

    /// One wall-turn pass (gen3 `wallhold.mount_devin_continue`'s tick and the wall park's wake over a `watch`; see
    /// [`crate::wallturn`]). Per seat, in gen3's order: a stated wall's owed turn first, then a `watch` park whose absolute
    /// deadline passed, then a vendor seat's pane read for a newly stated wall, which owes its turn at its reset. The
    /// pane host this tree's settings name is the waker; none bound is `unbound` and closes a turn without a page.
    /// `pager` resolves the seat's lead and delivers a missed turn's page; `fleet_held` replaces the drain custody's
    /// whole-fleet hold read (`crate::admission::fleet_held`, the default) for a caller that must observe it. -> one line per act, for the mount's log.
    pub fn wall_turns(&self, now: f64, pager: Option<&crate::wallturn::Pager<'_>>, fleet_held: Option<&dyn Fn() -> Option<bool>>) -> Vec<String> {
        use crate::wallturn::{Knobs, Owing, Waker};
        if self.walls.is_poisoned() { return vec!["wall turns: the wall memory is poisoned".into()]; }
        let rsettings = DutyRecipeSettings { global: &self.global_dir };
        let knobs = Knobs::read(&rsettings);
        let register = self.register();
        let names = match register.names() {
            Ok(names) => names,
            Err(err) => return vec![format!("wall turns: the seat register did not read: {err}")],
        };
        match self.walls.lock() {
            Ok(mut walls) => forget_gone_seats(&mut walls, &names),
            Err(_) => return vec!["wall turns: the wall memory is poisoned".into()],
        }
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.retain_names(&register, &names);
        }
        // Detect the pane host and list alive panes lazily ONLY when a seat actually needs them (due owed turn,
        // active `wall_park`, or an active `vendor-cli` seat with a handle): avoids unconditional Orca IPC,
        // daemon.log reads, and /proc reads every 5s when zero active vendor-cli seats exist.
        let mut host_slot: Option<Option<crate::host::DetectedHost>> = None;
        let mut alive_slot: Option<BTreeSet<String>> = None;
        let mut max_age_slot: Option<f64> = None;
        let mut lines = Vec::new();
        for seat in names {
            let Ok(Some(record)) = self.cached_seat_record(&register, &seat) else { continue };
            let due_owed = match self.walls.lock() {
                Ok(mut w) => w.1.owed.get(&seat).is_some_and(|o| !o.done && now >= o.next_at).then(|| w.1.owed.remove(&seat)).flatten(),
                Err(_) => return vec!["wall turns: the wall memory is poisoned".into()],
            };
            if let Some(entry) = due_owed {
                let host = host_slot.get_or_insert_with(|| {
                    crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten()
                });
                let duty_waker = host.as_ref().map(|(name, host)| DutyWaker { duty: self, register: &register, host_name: name, host: host.as_ref(), settings: &rsettings, now, waking: None });
                let waker = duty_waker.as_ref().map(|w| w as &dyn Waker);
                let mut one = Owing { owed: BTreeMap::from([(seat.clone(), entry)]) };
                if let Some((status, detail, lead)) = one.continue_owed(&seat, &record, now, &knobs, waker, pager) {
                    lines.push(format!("{seat}: wall-continue {status} - {detail}{}", lead.map(|l| format!(" (paged {l})")).unwrap_or_default()));
                }
                if let (Some(updated), Ok(mut w)) = (one.owed.remove(&seat), self.walls.lock()) { w.1.owed.entry(seat.clone()).or_insert(updated); }
            }
            let record = if record.contains_key(crate::lifecycle::PARK_FIELD) {
                let host = host_slot.get_or_insert_with(|| {
                    crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten()
                });
                let duty_waker = host.as_ref().map(|(name, host)| DutyWaker { duty: self, register: &register, host_name: name, host: host.as_ref(), settings: &rsettings, now, waking: None });
                let seams = ParkSeams::new(self, &register, fleet_held, duty_waker, pager, now);
                match self.wall_park_due(&seams, &seat, &record, now).or_else(|| self.wall_park_ran_past(&seams, &seat, &record, now)) {
                    Some(line) => {
                        lines.push(line);
                        if let Ok(mut cache) = self.seat_records.lock() {
                            cache.invalidate(&register.own_path(&seat));
                        }
                        let Ok(Some(fresh)) = register.get_map(&seat) else { continue };
                        Arc::new(fresh)
                    }
                    None => record,
                }
            } else {
                record
            };
            let vendor = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI);
            let gone = ["error", "retired", "archived"].iter().any(|k| record.get(*k).is_some_and(|v| !v.is_null() && v != &json!(false)));
            let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty());
            let (Some(handle), true, false) = (handle, vendor, gone) else { continue };
            let host = host_slot.get_or_insert_with(|| {
                crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten()
            });
            let max_age = *max_age_slot.get_or_insert_with(|| self.pane_list_max_age_s());
            // The live host's list is the pane cache's own (one list serves the Tick's reads too); a test's bound panes stand in.
            let alive = alive_slot.get_or_insert_with(|| match (&self.panes_fn, host.as_ref()) {
                (None, Some((name, host))) => self.pane_tails.lock().ok()
                    .and_then(|mut t| t.list(name, host.as_ref(), now, max_age).ok())
                    .unwrap_or_default().into_iter().filter(|p| p.alive).map(|p| p.handle).collect(),
                _ => self.read_panes().unwrap_or_default().into_iter().filter(|p| p.alive).map(|p| p.handle).collect(),
            });
            let (true, Some((hname, host))) = (alive.contains(handle), host.as_ref()) else { continue };
            // A vendor pane is read again only when it wrote since its last read: a pane at its wall is quiet. A test's
            // bound pane list stands in for the host's (as `alive` above), so its pane is read straight from the host.
            let screen = match (&self.panes_fn, self.pane_tails.lock()) {
                (Some(_), _) => host.tail(handle, 200).map_err(|e| e.to_string()),
                (None, Ok(mut t)) => t.tail(hname, host.as_ref(), handle, 200, now, max_age, false),
                (None, Err(_)) => continue,
            };
            let Ok(screen) = screen else { continue };
            let observed = match self.walls.lock() {
                Ok(mut w) => {
                    let (watcher, owing) = &mut *w;
                    let meter = |window: &str| self.meter_reset(&seat, &record, window, now);
                    watcher.observe(&seat, &record, &rsettings, &screen, now, Some(&meter)).and_then(|reset| {
                        let (at, banner) = (reset.at?, reset.banner?);
                        let digest = &fleetd_infra::crypto::sha256_hex(banner.as_bytes())[..16];
                        owing.owe(&seat, &format!("wall|{}|{digest}", at as i64), at, knobs.tolerance_s, now, &knobs);
                        Some(at)
                    })
                }
                Err(_) => return vec!["wall turns: the wall memory is poisoned".into()],
            };
            if let Some(at) = observed {
                lines.push(format!("{seat}: a stated wall owes its turn at {}", crate::health::clock_hm(at)));
                if let Ok(mut cache) = self.seat_records.lock() {
                    cache.invalidate(&register.own_path(&seat));
                }
                let Ok(Some(fresh)) = register.get_map(&seat) else { continue };
                let duty_waker = host_slot.as_ref().and_then(|h| h.as_ref()).map(|(name, host)| DutyWaker { duty: self, register: &register, host_name: name, host: host.as_ref(), settings: &rsettings, now, waking: None });
                let seams = ParkSeams::new(self, &register, fleet_held, duty_waker, pager, now);
                lines.extend(self.wall_park_observe(&seams, &seat, &fresh, at, now));
            }
        }
        lines
    }

    /// gen3 `walldoor.mount`'s cadence: seconds between the wall door's looks, `bones.seathealth.look_s` (gen3
    /// `pk.setting_or(..., 60)`); a value that is not a positive finite number reads 60.
    pub fn wall_door_look_s(&self) -> f64 {
        use crate::recipe::{Lookup, Settings};
        match (DutyRecipeSettings { global: &self.global_dir }).setting(crate::walldoor::LOOK_KEY) {
            Lookup::Value(Value::Number(n)) => n.as_f64().filter(|s| s.is_finite() && *s > 0.0).unwrap_or(60.0),
            _ => 60.0,
        }
    }

    /// gen3 `seathealth.mount`'s continue remedy for a wall the error dates (0f15854706): the wall door's pass. Its tick
    /// resumes each held seat whose wall passed, then each registered seat's newest API-error ending (`ended(record)`,
    /// the harness's own word) is read through the errored-turn arm ([`crate::health::turn_reading`]); a continue whose
    /// wall is dated at least `bones.seathealth.wall_door_min_s` ahead opens the door, behind `bones.seathealth.wall_door`.
    /// A seat at rest reads no episode. `seams` carries the doors the front binds; the pane waker is this duty's own.
    /// `meter` reads a pool's own reset (duty 10's, bound by the front): asked for the one window the page names, for a
    /// seat whose login is this host's ([`Self::host_login`]).
    pub fn wall_door_turn(&self, door: &crate::walldoor::Door, seams: &crate::walldoor::Seams<'_>, ended: &dyn Fn(&Map<String, Value>) -> Option<Value>, meter: &crate::walldoor::MeterFn<'_>, now: f64) -> Vec<String> {
        use crate::health::{ledger_reading, turn_reading, ApiSettings, ApiState, LedgerInput, MainBinding};
        use crate::recipe::{Lookup, Settings};
        let rsettings = DutyRecipeSettings { global: &self.global_dir };
        let num = |key: &str, fallback: f64| match rsettings.setting(key) {
            Lookup::Value(Value::Number(n)) => n.as_f64().unwrap_or(fallback),
            _ => fallback,
        };
        let enabled = !matches!(rsettings.setting(crate::walldoor::ENABLED_KEY), Lookup::Value(Value::Bool(false)));
        let mut api = ApiSettings::default();
        api.errored_min = num("bones.seathealth.errored_min", api.errored_min);
        api.transient_resume_after_s = num("seat.transient_error_resume_after_s", api.transient_resume_after_s);
        api.dated_wait_grace_s = num("bones.seathealth.dated_wait_grace_s", api.dated_wait_grace_s);
        if let Lookup::Value(Value::Array(words)) = rsettings.setting("seats.vendor_reset_zone") {
            api.vendor_reset_zone = words.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        }
        let min_s = num(crate::walldoor::MIN_KEY, 1800.0);
        let register = self.register();
        let host = crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten();
        let waker = host.as_ref().map(|(name, host)| DutyWaker { duty: self, register: &register, host_name: name, host: host.as_ref(), settings: &rsettings, now, waking: None });
        let seams = crate::walldoor::Seams {
            waker: waker.as_ref().map(|w| w as &dyn crate::wallturn::Waker).or(seams.waker),
            ..*seams
        };
        let mut lines = door.tick(&seams, now);
        if !enabled {
            return lines;
        }
        let names = match register.names() {
            Ok(names) => names,
            Err(err) => {
                lines.push(format!("wall door: the seat register did not read: {err}"));
                return lines;
            }
        };
        for seat in names {
            let Ok(Some(record)) = register.get_map(&seat) else { continue };
            if ["retired", "archived"].iter().any(|k| record.get(*k).is_some_and(|v| !v.is_null() && v != &json!(false))) { continue; }
            let resting = match crate::wake::read::rest_record(&self.global_dir, &seat) {
                crate::wake::Reader::Read(r) if !crate::wake::rest::over(&r, now) => Some(crate::wake::rest::phrase(&r)),
                crate::wake::Reader::Unknown(why) => Some(format!("its rest record does not read ({why})")),
                _ => None,
            };
            let Some(ending) = ended(&record) else { continue };
            let state = ApiState::new(1800.0);
            let provider = record.get("provider").and_then(Value::as_str).map(str::to_owned);
            let input = LedgerInput { state: &state, why: None, main: MainBinding::Unbound, settings: &api, provider_from_record: provider, posted_epoch: None };
            let got = ledger_reading(&seat, now, input);
            let reading = turn_reading(now, got, Some(&ending), resting.as_deref(), None, None, &api, None);
            if let Some(until) = crate::walldoor::opens(enabled, min_s, &reading, now) {
                let by_meter = || {
                    let cli = self.host_login(&seat, &record)?;
                    let window = crate::health::named_window(ending.get("text").and_then(Value::as_str).unwrap_or(""))
                        .ok_or("its page names no one window")?;
                    meter(cli, window, now).map(|reset| reset + api.dated_wait_grace_s)
                };
                let wall = crate::walldoor::Wall { until, reading: &reading.text, since: reading.since.unwrap_or(now), meter: &by_meter };
                let said = door.enter(&seams, &seat, &wall, now);
                lines.push(format!("{seat}: {said}"));
            }
        }
        lines
    }

    /// The CLI whose one login on this host `seat` spends, or why that is not proven. A pane host's reading of a CLI names no
    /// account: it is the login under this host's own home. A seat on another node, one with a credential home of its own,
    /// and one whose launch line moves the home or carries a key spend another login.
    fn host_login(&self, seat: &str, record: &Map<String, Value>) -> Result<&'static str, String> {
        if crate::census::remote_node(&Value::Object(record.clone())).is_some() { return Err("its login is on another node".into()); }
        let cli = crate::recipe::family_of(record).and_then(|family| family.cli).ok_or("its harness is no vendor CLI with a login on this host")?;
        let launched = catalog_record(self, seat, record, None).map_err(|why| format!("its launch line did not read ({why})"))?;
        if launched.get("cred_home").and_then(Value::as_str).is_some_and(|home| !home.is_empty()) { return Err("it runs on a login of its own (cred_home)".into()); }
        let moves = |name: &str| name == "HOME" || name.starts_with("XDG_") || ["_HOME", "_CONFIG_DIR", "_API_KEY", "_TOKEN"].iter().any(|end| name.ends_with(end));
        let line = launched.get("agent_cmd").and_then(Value::as_str).unwrap_or("");
        match line.split_whitespace().filter_map(|word| word.split_once('=')).filter_map(|(name, _)| name.rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()).find(|name| moves(name)) {
            Some(name) => Err(format!("its launch line sets {name}, so it may run on a login of its own")),
            None => Ok(cli),
        }
    }

    /// gen3 bones `wallpark.Work`'s deadline and worker over ONE seat's live park whose absolute reset passed: the
    /// kernel's write first (`defer_wake`: `wake_due` is durable before any effect), then the wake itself
    /// ([`crate::wallpark::Lifecycle::wake`]), as the worker's own `wall-wake` caller. A thawed or watched seat that
    /// lives is typed its turn; a stopped one is relaunched; any refusal leaves the episode readable and says why.
    pub(super) fn wall_park_due(&self, seams: &ParkSeams<'_>, seat: &str, record: &Map<String, Value>, now: f64) -> Option<String> {
        use crate::lifecycle::{episode, PARK_FIELD};
        let held = match episode(&Value::Object(record.clone())) {
            Ok(Some(held)) => held,
            Ok(None) => return None,
            Err(why) => return Some(format!("{seat}: {why}")),
        };
        let due = record.get(PARK_FIELD).and_then(|p| p.get("reset_at")).and_then(Value::as_f64).is_some_and(|at| now >= at);
        if !matches!(held.phase.as_str(), "parked" | "wake_due") || !due {
            return None;
        }
        let clock = move || now;
        let life = crate::wallpark::Lifecycle::new(seams, &clock);
        let caller = crate::wallpark::Caller::worker();
        let woke = life.defer_wake(&caller, seat, &held.id).and_then(|_| life.wake(&caller, seat, &held.id, None));
        Some(match woke {
            Ok(next) => format!("{seat}: wall park {} -> {} ({}: {})", held.id, next.get("phase").and_then(Value::as_str).unwrap_or("?"), next.get("continued").and_then(Value::as_str).unwrap_or(next.get("hold").and_then(Value::as_str).unwrap_or("?")), next.get("continue_why").and_then(Value::as_str).unwrap_or("")),
            Err(why) => format!("{seat}: wall park {} refused: {why}", held.id),
        })
    }

    /// A live park whose reset is still ahead, over a seat that shows progress after it ([`crate::wallpark::Lifecycle::ran_past`]),
    /// closed as the worker's `wall-wake` caller -> the line it leaves in the mount's log (the episode's tombstone,
    /// `lifted` and `ran_past_at`, is the durable record). A seat with no proof after its park is left as it stands, silently.
    fn wall_park_ran_past(&self, seams: &ParkSeams<'_>, seat: &str, record: &Map<String, Value>, now: f64) -> Option<String> {
        use crate::lifecycle::{episode, PARK_FIELD};
        let held = episode(&Value::Object(record.clone())).ok().flatten()?;
        let ahead = record.get(PARK_FIELD).and_then(|p| p.get("reset_at")).and_then(Value::as_f64).is_some_and(|at| now < at);
        if !matches!(held.phase.as_str(), "parked" | "wake_due") || !ahead {
            return None;
        }
        let clock = move || now;
        let life = crate::wallpark::Lifecycle::new(seams, &clock);
        match life.ran_past(&crate::wallpark::Caller::worker(), seat, &held.id) {
            Ok(next) => Some(format!("{seat}: wall park {} lifted: {}", held.id, next.get("lifted").and_then(Value::as_str).unwrap_or("?"))),
            Err(crate::wallpark::Refused::Unchanged { .. }) => None,
            Err(why) => Some(format!("{seat}: wall park {} ran-past release refused: {why}", held.id)),
        }
    }

    /// gen3 bones `wallpark.Work.observe` over a newly told wall (the vendor pane watcher's dated reset): a seat whose
    /// live park reads an EARLIER reset takes the longer one (`defer_reset`); a seat with no live park is parked on
    /// the observed reset (`park`). Every policy refusal is the actuator's own.
    fn wall_park_observe(&self, seams: &ParkSeams<'_>, seat: &str, record: &Map<String, Value>, at: f64, now: f64) -> Option<String> {
        use crate::lifecycle::{episode, park_binding, PARK_TERMINAL};
        let reset = crate::wallpark::Reset { at, zone: None };
        let clock = move || now;
        let life = crate::wallpark::Lifecycle::new(seams, &clock);
        let caller = crate::wallpark::Caller::worker();
        let got = match episode(&Value::Object(record.clone())) {
            Err(_) => return None,
            Ok(Some(held)) if matches!(held.phase.as_str(), "parked" | "wake_due") => {
                let earlier = record.get(crate::lifecycle::PARK_FIELD).and_then(|p| p.get("reset_at")).and_then(Value::as_f64).is_some_and(|was| was < at);
                if !earlier { return None; }
                life.defer_reset(&caller, seat, &held.id, &reset, now)
            }
            Ok(Some(held)) if !PARK_TERMINAL.contains(&held.phase.as_str()) => return None,
            Ok(_) => {
                let offer = crate::wallpark::Candidate { expected: Some(park_binding(&Value::Object(record.clone()))), reset: Some(reset), observed_at: Some(now), expected_process: None };
                life.park(&caller, seat, offer, false)
            }
        };
        Some(match got {
            Ok(held) => format!("{seat}: wall park {} {} until {}", held.get("id").and_then(Value::as_str).unwrap_or("?"), held.get("phase").and_then(Value::as_str).unwrap_or("?"), crate::health::clock_hm(at)),
            Err(why) => format!("{seat}: wall park refused: {why}"),
        })
    }

    /// gen3 `Lifecycle._policy` + `_wake_policy` for an automated wake: the policy switch, the integrator and self, the
    /// whole-fleet hold (unbound or unread refuses), desired-down, an owner rest, retirement and a freeze the park did not make.
    pub(super) fn wall_wake_policy(&self, seat: &str, record: &Map<String, Value>, now: f64, fleet_held: Option<&dyn Fn() -> Option<bool>>) -> Result<(), String> {
        let settings = read_settings_map(&self.global_dir)?;
        if settings.get("seats.wall_park_enabled") != Some(&json!(true)) {
            return Err("wall lifecycle policy is disabled".into());
        }
        let operator = settings.get("seats.integrator_seat").and_then(Value::as_str).unwrap_or("");
        if operator.is_empty() || seat == operator || seat == crate::wallturn::SENDER {
            return Err("integrator/self custody refuses automated seat lifecycle".into());
        }
        match fleet_held.map(|read| read()) {
            Some(Some(false)) => {}
            Some(Some(true)) => return Err(format!("fleet hold a REAL hold for seat {seat}: automated seat lifecycle stays closed")),
            _ => return Err(format!("fleet hold the reader FAILED or was INCONCLUSIVE for seat {seat}: automated seat lifecycle stays closed")),
        }
        if record.get("desired_down").is_some_and(|v| !v.is_null()) {
            return Err("desired-down holds this seat".into());
        }
        match crate::wake::read::rest_record(&self.global_dir, seat) {
            crate::wake::Reader::Unknown(why) => return Err(format!("owner rest the reader FAILED: {why}")),
            crate::wake::Reader::Read(rest) if !crate::wake::rest::over(&rest, now) => return Err("owner rest a REAL hold".into()),
            _ => {}
        }
        if record.get("retired").is_some_and(|v| v != &json!(false) && !v.is_null()) {
            return Err("retirement/pause held/UNKNOWN".into());
        }
        if let Some(why) = pane_freeze_hold(&self.global_dir, &settings, seat, record, now) {
            return Err(why);
        }
        Ok(())
    }

    /// `fleet seat park SEAT | unpark SEAT --episode ID` (gen3 `Lifecycle.serve`, routed from `verbs.py` `park`/`unpark`):
    /// the caller's own authority (seats.manage) is the guard's first refusal; no whole-fleet hold reader is bound in
    /// a verb call, so the policy refuses as gen3's UNKNOWN fleet hold does until one is.
    pub(super) fn seat_park(&self, call: &Call<'_>, which: &str, rest: &[String]) -> CliAnswer {
        let target = rest.iter().find(|w| !w.starts_with("--")).map(String::as_str);
        let denied = require_manage(self, call, which, target).err().map(|ans| ans.lines.join(" "));
        let caller = crate::wallpark::Caller { name: call.caller_text("name").unwrap_or("caller").to_owned(), denied };
        let register = self.register();
        let seams = ParkSeams::new(self, &register, None, None, None, crate::record::now_epoch());
        let clock = crate::record::now_epoch;
        let args: Vec<String> = std::iter::once(which.to_owned()).chain(rest.iter().cloned()).collect();
        let (rc, lines) = crate::wallpark::Lifecycle::new(&seams, &clock).serve(&caller, &args);
        if rc == 0 { CliAnswer::out(0, lines) } else { CliAnswer::refuse(rc, lines.join("\n")) }
    }

    /// gen3 `autoswitch.lift_parks`' act: the wall the episode waits out is gone (the fleet home moved off the walled
    /// account), so its park is lifted ([`crate::wallpark::Lifecycle::lift`]) as the worker's caller.
    pub fn wall_lift(&self, seat: &str, episode: &str, why: &str) -> Result<String, String> {
        let register = self.register();
        let now = crate::record::now_epoch();
        let seams = ParkSeams::new(self, &register, None, None, None, now);
        let clock = crate::record::now_epoch;
        let held = crate::wallpark::Lifecycle::new(&seams, &clock).lift(&crate::wallpark::Caller::worker(), seat, episode, why).map_err(|e| e.to_string())?;
        Ok(format!("episode {} {}", held.get("id").and_then(Value::as_str).unwrap_or(episode), held.get("phase").and_then(Value::as_str).unwrap_or("?")))
    }
}

#[cfg(test)]
mod seat_record_cache_tests {
    use super::*;

    fn thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .expect("/proc/thread-self/io")
            .lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar")
    }

    #[test]
    fn seat_records_cache_hits_when_settled_rereads_on_racy_or_modify_and_prunes_deleted() {
        let dir = std::env::temp_dir().join(format!("g5-duty-rec-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let state = dir.join("state");
        let seats_dir = state.join("seats");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&seats_dir).unwrap();

        let pad = "p".repeat(12_000);
        let write_seat = |name: &str, project: &str| {
            let doc = json!({"seat": name, "family": "claude", "project": project, "pad": pad});
            std::fs::write(seats_dir.join(format!("{name}.json")), doc.to_string()).unwrap();
        };
        write_seat("alpha", "proj-a");
        write_seat("beta", "proj-b");

        let duty = SeatsDuty::new(&global, &state, None);
        let reg = duty.register();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();

        // Within the 2 s racy window, reads are NOT cached.
        let r0 = duty.cached_seat_record_at(&reg, "alpha", now + 0.5).unwrap().unwrap();
        assert_eq!(r0["project"], "proj-a");
        assert!(duty.seat_records.lock().unwrap().entries.is_empty(), "racy-window file must not be cached");

        // Once settled (now + 10 s), first read populates cache and second read reads 0 bytes from disk.
        let settled_now = now + 10.0;
        let _ = duty.cached_seat_record_at(&reg, "alpha", settled_now).unwrap().unwrap();
        let _ = duty.cached_seat_record_at(&reg, "beta", settled_now).unwrap().unwrap();
        assert_eq!(duty.seat_records.lock().unwrap().entries.len(), 2);

        let b0 = thread_rchar();
        for _ in 0..5 {
            let hit = duty.cached_seat_record_at(&reg, "alpha", settled_now).unwrap().unwrap();
            assert_eq!(hit["project"], "proj-a");
        }
        let delta = thread_rchar().saturating_sub(b0);
        assert!(delta < 4_000, "5 settled cache hits should avoid re-reading 12 KiB file (got {delta} B)");

        // Modifying the file changes len/mtime/ctime and immediately re-reads the new content.
        write_seat("alpha", "proj-updated-longer");
        let fresh = duty.cached_seat_record_at(&reg, "alpha", settled_now).unwrap().unwrap();
        assert_eq!(fresh["project"], "proj-updated-longer");

        // Deleting a seat file drops it from both `records()` output and `seat_records` cache.
        std::fs::remove_file(seats_dir.join("beta.json")).unwrap();
        let all = duty.records().unwrap();
        assert!(all.contains_key("alpha") && !all.contains_key("beta"));
        assert!(!duty.seat_records.lock().unwrap().entries.contains_key(&reg.own_path("beta")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
