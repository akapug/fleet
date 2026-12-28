//! Built on `fleetd-infra` with `#![forbid(unsafe_code)]`, zero hand-rolled JSON, and zero
//! hand-rolled crypto.

#![forbid(unsafe_code)]

// The one wait for an event (rust/testsupport/wait.rs).
#[cfg(test)]
#[path = "../../../testsupport/wait.rs"]
pub(crate) mod wait;

pub mod changes;
pub mod config_read;
pub mod doctor;
pub mod doctor_estate;
pub mod doctor_store;
mod devin_clean;
pub mod devin_stores;
pub mod disk_fill;
pub mod gc_disk;
pub mod gc_loop;
pub mod gc_packs;
pub mod gc_keep;
pub mod gc_plan;
pub mod gc_retain;
pub mod gc_rooms;
pub mod gc_trash;
mod gc_witness;
pub mod gc_work;
pub mod his_asks;
pub mod incidents;
pub mod member_rights;
pub mod incidents_dark;
pub mod incidents_probes;
pub mod leftovers;
pub mod memory_gc;
pub mod proxywatch;
pub mod proxywatch_read;
pub mod proxyaddr;
pub mod proxyanswers;
pub mod proxyfork;
pub mod prune;
pub mod resident_growth;
pub mod seat_archive;
pub mod seat_health;
pub mod settings;
pub mod settings_lapse;
pub mod shared_ff;
pub mod tierguard;
pub mod tmp_quota;
pub mod upgrade_engine;
pub mod upgrades;
pub mod upstream_watch;
pub mod vitals;
pub mod writes;

use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::fs::{replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::path::{Path, PathBuf};

/// The duty this crate owns, as PLAN.md names it (the front's typed refusals and route ledger say it).
pub const DUTY: &str = "gc, health, housekeeping";

/// The `cli.run` verbs this duty answers (their CLI ledger rows name duty 13).
pub const VERBS: [&str; 16] = [
    "doctor",
    "gc",
    "incidents",
    "incidents dark",
    "memory",
    "proxywatch",
    "proxywatch addr",
    "proxywatch proof",
    "prune",
    "seat doctor",
    "session doctor",
    "store doctor",
    "tmp-quota",
    "upgrades",
    "upstream-watch",
    "vitals",
];

/// Current Unix epoch timestamp in seconds.
pub fn unix_now_s() -> i64 {
    UtcTimestamp::now().map_or(0, |t| t.unix_parts().0)
}

pub use fleetd_infra::time::now_epoch as unix_now_f64;

/// Atomically write bytes to `path` via a sibling temporary file + `sync_all` + `rename`.
pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    replace_atomic(path, data, ReplaceOptions { mode: 0o600 }).map_err(|e| match e {
        ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err,
    })
}

pub(crate) fn py_g(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e16 {
        return format!("{}", x as i64);
    }
    let digits = 6i32;
    let exp = x.abs().log10().floor() as i32;
    if exp < -4 || exp >= digits {
        let s = format!("{:.*e}", (digits - 1) as usize, x);
        let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
        let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
        let e: i32 = e.parse().unwrap_or(0);
        return format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    let s = format!("{:.*}", (digits - 1 - exp).max(0) as usize, x);
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

/// The exception class Python names an OS error with (`type(exc).__name__`).
pub(crate) fn py_exc_name(e: &std::io::Error) -> String {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::NotFound => "FileNotFoundError",
        K::PermissionDenied => "PermissionError",
        K::AlreadyExists => "FileExistsError",
        K::NotADirectory => "NotADirectoryError",
        K::IsADirectory => "IsADirectoryError",
        K::WouldBlock => "BlockingIOError",
        K::Interrupted => "InterruptedError",
        K::TimedOut => "TimeoutError",
        _ if e.raw_os_error() == Some(3) => "ProcessLookupError",
        _ => "OSError",
    }
    .to_string()
}

pub(crate) fn py_os_error(e: &std::io::Error, path: Option<&str>) -> String {
    let raw = e.to_string();
    let text = raw.split(" (os error").next().unwrap_or(&raw);
    match (e.raw_os_error(), path) {
        (Some(n), Some(p)) => format!("[Errno {n}] {text}: '{p}'"),
        (Some(n), None) => format!("[Errno {n}] {text}"),
        (None, _) => text.to_string(),
    }
}


/// CLI dispatch result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandOutput {
    pub rc: i32,
    pub stdout: String,
    pub stderr: String,
    pub payload: Value,
}

impl CommandOutput {
    pub fn ok(stdout: impl Into<String>, payload: Value) -> Self {
        Self {
            rc: 0,
            stdout: stdout.into(),
            stderr: String::new(),
            payload,
        }
    }

    pub fn err(rc: i32, stderr: impl Into<String>, payload: Value) -> Self {
        Self {
            rc,
            stdout: String::new(),
            stderr: stderr.into(),
            payload,
        }
    }
}


/// One machine row from `sender` into `room` through duty 9's writer over its store (the chat dir under the front's state
/// root, where its machine key lives), signed when the resident has a machine key. -> the row's id.
pub fn post_machine(chat_dir: &Path, root: &Path, room: &str, sender: &str, text: &str, key: Option<&str>) -> Result<Option<String>, String> {
    let store = fleetd_chat::ChatStore::new(chat_dir, root);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    fleetd_chat::post::machine_row(&store, room, sender, text, seed.as_ref(), key).map(|row| row.id).map_err(|e| e.to_string())
}

/// Duty 13 on the front's shared `Duty` seam.
pub struct HousekeepingDuty {
    global: PathBuf,
    state_root: PathBuf,
    chat_dir: PathBuf,
    gc: gc_loop::GcCli,
    sources: Option<Sources>,
    owner_pager: Option<OwnerPager>,
    shared_checkout: Option<SharedCheckout>,
    incidents: incidents::SharedIncidentSnapshot,
    /// Persistent tierguard instance across `timer:pass:tierguard` ticks so `Guard::clean`,
    /// `Guard::moved`, `Guard::rounds`, and `Guard::started` survive instead of re-reading every
    /// scope's `/proc/<pid>/environ` every 5 seconds.
    tierguard: std::sync::Mutex<Option<tierguard::Guard>>,
}

pub type Sources = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
/// The shared checkout duty 1's shared-ff pass keeps (`shared_ff.checkout`, else the release manifest's home_repo).
pub type SharedCheckout = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;
/// The seat-exemption review as the doctor reads it once a call: every off-word, or why the review did not read.
type Exemptions = Result<fleetd_seats::exemptions::Reading, String>;
/// What every seat of one doctor call is checked against: the project registry, one seats duty (its pane list is read once
/// for all of them), and the process census once a seat needs it.
struct SeatEstate {
    projects: doctor::Projects,
    seats: fleetd_seats::SeatsDuty,
    census: std::cell::OnceCell<fleetd_seats::census::Census>,
}
/// Owner push callback for `fleet tmp-quota run` when a RED episode persists past `page_after_remedies`.
pub type OwnerPager = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Resolve `(fleet_global, fleet_home, fab_global)` from the `global` directory passed to Duty 13.
///
/// Under routed starts `global` is `<home>/.fleet/_global`; when `FLEETD_STATE_ROOT` is set to
/// `<home>/.fleet/_global/fleetd-front` (as in staging), `fleetd-front`'s `listen::roots` passes the
/// service directory as `global` too (matching `listen::home_from_global`). Strip the trailing
/// `fleetd-front` only when its parent is `_global`, leaving arbitrary test directories untouched.
pub(crate) fn estate_roots(global: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let fleet_global = if global.file_name().and_then(|n| n.to_str()) == Some("fleetd-front")
        && global
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            == Some("_global")
    {
        global.parent().unwrap_or(global).to_path_buf()
    } else {
        global.to_path_buf()
    };
    let fleet_home = fleet_global.parent().unwrap_or(&fleet_global).to_path_buf();
    let fab_global = fleet_home
        .parent()
        .map(|p| p.join(".fab").join("_global"))
        .unwrap_or_default();
    (fleet_global, fleet_home, fab_global)
}

/// The `record` check for a seat nothing records: n/a when the name is a FORMER name of a renamed seat, whose
/// record lives under its current name, UNKNOWN when whether it is one did not read, and the FAULT it was when the
/// name is simply unknown.
pub fn record_check(seat: &str, seats: &fleetd_seats::SeatsDuty) -> doctor::Check {
    let absent = doctor::Check::new(
        "record",
        doctor::FAULT,
        format!("no seat record names {seat}"),
        format!("`fleet seat add {seat} --harness ...` records one"),
        None,
    );
    match seats.current_name_of()(seat) {
        Some(Ok(now)) => doctor::Check::say(
            "record",
            doctor::NA,
            format!("a former name of {now}: the rename keeps its record under that name"),
        ),
        Some(Err((now, why))) => doctor::Check::unknown("record", format!("{seat} is a former name of {now}, but {why}")),
        None => absent,
    }
}

impl HousekeepingDuty {
    pub fn new(global: &Path, state_root: &Path, chat_dir: &Path) -> Self {
        let (fleet_global, _, _) = estate_roots(global);
        Self {
            global: fleet_global.clone(),
            state_root: state_root.to_path_buf(),
            chat_dir: chat_dir.to_path_buf(),
            gc: gc_loop::GcCli::new({
                let mut home = gc_loop::GcHome::under(&fleet_global, chat_dir, state_root);
                let (chat, root) = (chat_dir.to_path_buf(), state_root.to_path_buf());
                home.post = Some(std::sync::Arc::new(move |room: &str, text: &str| {
                    post_machine(&chat, &root, room, "worktree-gc", text, None).map(|_| ())
                }));
                home
            }),
            sources: None,
            owner_pager: None,
            shared_checkout: None,
            incidents: Arc::default(),
            tierguard: std::sync::Mutex::new(None),
        }
    }

    pub fn store_doctor(&self, rest: &[&str]) -> (String, String, u8) {
        let out = self.store_doctor_output(rest);
        let end = |s: String| if s.is_empty() || s.ends_with('\n') { s } else { s + "\n" };
        (end(out.stdout), end(out.stderr), u8::try_from(out.rc).unwrap_or(1))
    }

    fn store_doctor_output(&self, rest: &[&str]) -> CommandOutput {
        doctor_store::serve_store_doctor(rest, &doctor_store::store_dirs(&self.global), &self.global)
    }

    /// Bind the kernel's source census (duty 5's `fleet q sources`), which the estate's "resident sources" check reads.
    pub fn with_sources(mut self, sources: Sources) -> Self {
        self.sources = Some(sources);
        self
    }

    /// Bind the owner push callback used by `fleet tmp-quota run` (duty 14's `owner_push`).
    pub fn with_owner_pager(mut self, pager: OwnerPager) -> Self {
        self.owner_pager = Some(pager);
        self
    }

    /// Bind what the gc loop's his-asks and devin-stores steps are handed: the front's reader and its notifier.
    pub fn with_gc_doors(mut self, ask: std::sync::Arc<his_asks::AskRouteFn>, push: devin_stores::OwnerPushDoor, said: std::sync::Arc<his_asks::AnsweredFn>) -> Self {
        self.gc.home.ask_route = Some(ask);
        self.gc.home.answered = Some(said);
        self.gc.home.owner_push = Some(push);
        self
    }

    /// Bind the checkout whose `index.lock` the estate doctor reads: the one the shared-ff pass heals.
    pub fn with_shared_checkout(mut self, checkout: SharedCheckout) -> Self {
        self.shared_checkout = Some(checkout);
        self
    }

    /// Shared live incident snapshot published by `timer:pass:incidents` and read by `fleet incidents status`.
    pub fn incidents_snapshot(&self) -> incidents::SharedIncidentSnapshot {
        Arc::clone(&self.incidents)
    }

    /// The resolved fleet global directory (`<fleet_home>/_global`).
    pub fn global_dir(&self) -> &Path {
        &self.global
    }

    pub fn gc_first_delay(&self, now: f64) -> std::time::Duration {
        let settings = self.gc.home.settings();
        fleetd_infra::time::safe_duration_secs(self.gc.home.first_delay(&settings, now))
    }

    /// Run Duty 13's `retire-rooms` step for Duty 9's `fleet chat retire-rooms` verb seam.
    pub fn serve_retire_rooms(&self, raw_args: &[&str]) -> CommandOutput {
        let settings = settings::Settings::load(&self.global);
        self.gc.serve_retire_rooms(raw_args, self.gc.home.is_mounted(&settings))
    }

    /// One non-blocking resident clock tick for `timer:pass:gc` (liveness check + due pass dispatch).
    pub fn gc_tick(&self, now: f64, started_at: f64, push: Option<&gc_loop::AlarmPush>) -> gc_loop::ResidentTick {
        self.gc.tick_resident(now, started_at, push)
    }

    pub fn tierguard_tick(&self, fold: &fleetd_store::SettingsDuty) -> Option<u32> {
        let manager = fleetd_bones::stack_pass::look::user_manager(&fleetd_bones::stack_pass::look::Roots::live())?;
        let proc_root = Path::new("/proc").to_path_buf();
        self.tierguard_tick_with(tierguard::Guard::from_fold(fold), manager, proc_root, &mut tierguard::run_argv)
    }

    pub(crate) fn tierguard_tick_with(
        &self,
        settings: tierguard::SettingsRef,
        manager: PathBuf,
        proc_root: PathBuf,
        run: &mut dyn FnMut(&[String]) -> (i32, String),
    ) -> Option<u32> {
        let mut slot = self.tierguard.lock().unwrap_or_else(|e| e.into_inner());
        let guard = match slot.as_mut() {
            Some(existing) if existing.matches_roots(&manager, &proc_root) => {
                existing.set_settings(settings);
                existing
            }
            _ => slot.insert(tierguard::Guard::new(settings, &self.global, manager, proc_root)),
        };
        guard.watched()?;
        let moved = guard.sweep(run);
        guard.save();
        Some(moved)
    }

    fn register(&self) -> fleetd_seats::record::Register {
        fleetd_seats::record::Register::new(self.state_root.join("seats"), self.global.join("seats"))
            .with_global_dir(self.global.clone())
            .with_chat(Some(self.chat_dir.clone()))
    }

    fn expected_seats(&self) -> (Vec<String>, bool) {
        let dir = self.global.join(".state").join(fleetd_seats::wake::live_set::LIVE_DIR);
        let boot = fleetd_infra::fs::read_regular(Path::new("/proc/sys/kernel/random/boot_id"))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .map(|b| b.trim().to_string())
            .unwrap_or_default();
        let mut unread = false;
        let mut records: Vec<(std::time::SystemTime, String)> = match std::fs::read_dir(&dir) {
            Ok(rd) => rd
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let at = e.metadata().and_then(|m| m.modified()).ok()?;
                    name.ends_with(".json").then_some((at, name))
                })
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(_) => {
                unread = true;
                Vec::new()
            }
        };
        records.sort_by(|a, b| b.cmp(a));
        let before = records.iter().map(|(_, n)| n[..n.len() - 5].to_string()).find(|n| *n != boot);
        let mut names = std::collections::BTreeSet::new();
        for id in [(!boot.is_empty()).then(|| boot.clone()), before].into_iter().flatten() {
            match fleetd_seats::wake::read::live_set(&self.global, &id) {
                Ok(Some(set)) => names.extend(set.seats.into_keys()),
                Ok(None) => {}
                Err(_) => unread = true,
            }
        }
        (names.into_iter().collect(), unread)
    }

    /// The registry a doctor call checks seats' projects against, read once a call.
    fn projects(&self) -> doctor::Projects {
        let (_, _, fab_global) = estate_roots(&self.global);
        let held = [self.global.join("registry.json"), fab_global.join("registry-authored.json")];
        if held.iter().all(|p| matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound)) {
            return Ok(None);
        }
        gc_work::projects(&self.global, &fab_global).map(Some)
    }

    fn seat_estate(&self) -> SeatEstate {
        SeatEstate {
            projects: self.projects(),
            seats: fleetd_seats::SeatsDuty::new(&self.global, &self.state_root, Some(self.chat_dir.clone())),
            census: Default::default(),
        }
    }

    fn seat_checks(&self, seat: &str, settings: &settings::Settings, exemptions: &Exemptions, estate: &SeatEstate, now_s: f64) -> Vec<doctor::Check> {
        let fleet_home = self.global.parent().unwrap_or(&self.global);
        let fab_global = fleet_home.parent().map(|p| p.join(".fab").join("_global"));
        let mut checks = match self.register().get_map(seat) {
            Ok(None) => vec![record_check(seat, &estate.seats)],
            Err(e) => vec![doctor::Check::unknown("record", format!("its record does not read: {e}"))],
            Ok(Some(record)) => {
                let proc_root = Path::new("/proc");
                let census = estate.census.get_or_init(|| {
                    let proc = fleetd_seats::census::RealProc { root: proc_root.to_path_buf() };
                    estate.seats.by_current_names(fleetd_seats::census::walk(&proc, &estate.seats.walk_options()))
                });
                let read = estate.seats.verdict_with(seat, census, proc_root);
                // An unread program is not proof that it runs.
                let runs = read.as_ref().is_ok_and(|(_, f)| f.program.as_word() == Some(fleetd_seats::state::RUNNING));
                let arm = fleetd_seats::wake::waiters::seat_arm_said(&self.global, Some(&record), seat);
                let mut checks = doctor::program_checks(seat, &read, &arm, Some(&record));
                checks.extend([
                    doctor::worktree_check(seat, record.get("worktree").and_then(Value::as_str)),
                    doctor::seat_skills_link_check(
                        &record,
                        settings,
                        fleet_home,
                        fab_global.as_deref(),
                        None,
                    ),
                    doctor::project_check(seat, &record, &|| runs, &estate.projects, &|tree| {
                        fleetd_store::ProjectLens::new(&self.global).project_for_cwd(tree)
                    }),
                    seat_health::seat_api_check(&self.global, &self.state_root, seat, &record, now_s),
                    doctor::effort_check(seat, &record, settings, &self.global, census, proc_root),
                    doctor::harness_keys_check(&record, &self.global, &self.state_root),
                ]);
                // Shown only when the seat holds an open walldoor entry or wall-door.json is unreadable.
                let door_check = doctor::wall_door_check(seat, &self.global, now_s);
                if door_check.verdict != doctor::NA {
                    checks.push(door_check);
                }
                let agy_check = doctor::agy_seat_config_check(
                    &record,
                    settings,
                    fleet_home,
                    fab_global.as_deref(),
                    None,
                );
                if agy_check.verdict != doctor::NA {
                    checks.push(agy_check);
                }
                checks
            }
        };
        // Shown only when they have something to say: a seat no off-word or near-ended word names keeps the card it had.
        let words = [doctor::exemption_check(seat, exemptions), doctor::timed_words_check(seat, exemptions)];
        checks.extend(words.into_iter().filter(|c| c.verdict != doctor::NA));
        doctor::guard_check_names(checks)
    }

    /// The seat-exemption review over this estate (fleetd_seats::exemptions): every per-seat off-word in the settings,
    /// each with the ledger row that wrote it, read RED when its seat, or what its reason rests on, is gone, or when it
    /// has no end and is past seats.exemption_review_days. `units` is the user manager's census, read only if a reason
    /// names a unit or a mechanism.
    fn exemptions(&self, settings: &settings::Settings, units: &dyn Fn() -> doctor_estate::Units, now_s: f64) -> Exemptions {
        let recorded = self.register().names().map_err(|e| format!("the seat register did not read ({e})"))?;
        let rules = fleetd_seats::exemptions::Review::read(&|key| settings.value(key));
        fleetd_seats::exemptions::read_estate(&self.global, recorded, &rules, units, now_s)
    }

    /// The doctor's seat set and every seat an off-word or a near-ended word names that the set lacks (a Gone seat's word
    /// shows on its own row).
    fn with_exempted(mut names: Vec<String>, exemptions: &Exemptions) -> Vec<String> {
        let seats = exemptions.iter().flat_map(|r| r.exemptions.iter().map(|e| &e.seat).chain(r.timed.iter().map(|t| &t.seat)));
        for seat in seats {
            if !names.iter().any(|n| n.eq_ignore_ascii_case(seat)) {
                names.push(seat.clone());
            }
        }
        names.sort();
        names
    }

    fn post_machine_row(&self, room: &str, sender: &str, text: &str, key: &str) -> Result<Option<String>, String> {
        post_machine(&self.chat_dir, &self.state_root, room, sender, text, Some(key))
    }

    fn dispatch_cli(&self, call: &Call<'_>, refs: &[&str]) -> CommandOutput {
        let Some((&head, rest)) = refs.split_first() else {
            return CommandOutput::err(
                2,
                "missing housekeeping verb",
                json!({ "error": "missing_verb" }),
            );
        };
        let now_s = unix_now_s();
        let settings = settings::Settings::load(&self.global);
        let cwd = call.request.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty());
        let environ: Option<BTreeMap<String, String>> = call.request.get("env").and_then(Value::as_object).map(|env| {
            env.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned()))).collect()
        });
        let fleet_home = self.global.parent().unwrap_or(&self.global).to_path_buf();
        let caller_name = call.caller_text("name").filter(|s| !s.is_empty());

        match head {
            "prune" => prune::serve_prune(rest),
            "gc" => {
                self.gc.serve(rest, self.gc.home.is_mounted(&settings))
            }
            "tmp-quota" => {
                let pager = |text: &str| self.owner_pager.as_ref().is_some_and(|p| p(text));
                // `run` deletes through the remedy on gc.protected_paths fences; a settings.json that
                // is present but unreadable dropped them to catalog defaults, so it refuses and says
                // why. `check` only probes and keeps reading defaults.
                if matches!(rest, ["run"]) {
                    if let Some(why) = settings.broken() {
                        let said = format!("fleet tmp-quota run: REFUSED settings.json {why}; nothing ran");
                        return CommandOutput::err(2, said.clone(), json!({ "error": "settings_unreadable", "said": said }));
                    }
                }
                tmp_quota::serve_tmp_quota(
                    rest,
                    &tmp_quota::TmpQuotaConfig::from_settings(&settings),
                    &self.global,
                    now_s as f64,
                    &pager,
                )
            }
            "incidents" if rest.first() == Some(&"dark") => {
                let dark_path = incidents_dark::dark_file_path(&self.global, Some(&settings.text("incidents.dark_file")));
                let by = caller_name.unwrap_or("");
                const INCIDENTS_DARK_MAX_S: i64 = 172_800;
                incidents_dark::serve_dark(&rest[1..], &dark_path, INCIDENTS_DARK_MAX_S, by, unix_now_f64())
            }
            "upgrades" => {
                let room = Some(settings.text("chat.alerts_room")).filter(|r| !r.is_empty());
                let (get, download) = (upstream_watch::curl_http_get, upgrade_engine::curl_download);
                upgrade_engine::serve(&self.global, &settings, rest, now_s, &get, &download, |text, key| match room.as_deref() {
                    Some(room) => self.post_machine_row(room, upstream_watch::SENDER, text, key),
                    None => Ok(None),
                })
            }
            "upstream-watch" => {
                let watch = upstream_watch::UpstreamWatchSettings::from_settings(&settings);
                upstream_watch::serve_cli(&self.global, &watch, rest, now_s, upstream_watch::curl_http_get, |text, key| {
                    match watch.alerts_room.as_deref() {
                        Some(room) => self.post_machine_row(room, upstream_watch::SENDER, text, key),
                        None => Ok(None),
                    }
                })
            }
            "vitals" => {
                let vs = vitals::VitalsSettings::from_settings(&settings);
                let fab_home = fleetd_infra::fabhome::beside(&fleet_home);
                vitals::serve_cli(&vs, &self.state_root, &fab_home, rest, now_s, |host| vitals::probe_box(&vs, host))
            }
            "proxywatch" if rest.first() == Some(&"addr") => {
                let pw_caller = caller_name.map(|name| {
                    let capabilities = call
                        .caller
                        .and_then(|v| v.get("capabilities"))
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    proxywatch::Caller {
                        name: name.to_string(),
                        capabilities,
                    }
                });
                let seats_dir = proxywatch::default_seats_dir(&self.global);
                proxywatch::serve_addr_cli(
                    &rest[1..],
                    &self.global,
                    &proxywatch::ProxyAddrSettings::from_settings(&settings),
                    Some(&seats_dir),
                    pw_caller.as_ref(),
                    proxywatch::systemctl_unit_loaded,
                    proxywatch::systemctl_restart_unit,
                )
            }
            "proxywatch" if rest.first() == Some(&"proof") => {
                proxywatch_read::serve_proof_cli(&rest[1..], &self.global, &settings)
            }
            "proxywatch" => proxywatch_read::serve_read_cli(rest, &self.global, &settings),
            "memory" => memory_gc::serve_cli(
                rest,
                &memory_gc::MemoryGcSettings::from_settings(&settings),
                unix_now_f64(),
                fleet_home.to_str(),
                cwd,
                environ.as_ref(),
            ),
            "doctor" if rest.iter().take_while(|w| **w != "--").any(|w| matches!(*w, "-h" | "--help")) => {
                CommandOutput::ok(doctor::ESTATE_USAGE, json!({ "usage": doctor::ESTATE_USAGE }))
            }
            "doctor" => {
                if rest.iter().any(|w| *w != "--json") {
                    return CommandOutput::err(2, doctor::ESTATE_USAGE, json!({ "usage": doctor::ESTATE_USAGE }));
                }
                let now_f = unix_now_f64();
                let mut ctx = doctor_estate::EstateContext::new(&self.global, &self.state_root, &self.chat_dir, &settings);
                ctx.sources_lines = self.sources.as_ref().map(|read| read());
                let mut checks = doctor_estate::check_estate(&ctx, now_f);
                checks.push(doctor_estate::check_ptrace_names(&doctor_estate::ptrace_protected_units(&self.global), &ctx.units, ctx.install_kind()));
                checks.push(doctor_estate::check_constitution(ctx.release_root.as_deref(), &self.global, now_f));
                let estate = self.seat_estate();
                checks.push(doctor::orca_projects_check(&estate.seats.host_projects(false)));
                let agy_homes = doctor::agy_account_homes_check(
                    &fleet_home,
                    &settings,
                    fleet_home.parent().map(|p| p.join(".fab").join("_global")).as_deref(),
                    None,
                );
                if agy_homes.verdict != doctor::NA {
                    checks.push(agy_homes);
                }
                let stale_lock_s = settings.int(shared_ff::STALE_LOCK_KEY).max(0) as f64;
                let shared_checkout = self.shared_checkout.as_ref().filter(|_| stale_lock_s > 0.0).and_then(|named| named());
                // A young lock is a git write under way, no fault.
                if let Some((shared_ff::Lock::Kept | shared_ff::Lock::Stale, evidence)) = shared_checkout
                    .and_then(|root| shared_ff::heal_stale_lock(&root, stale_lock_s, now_f, Path::new("/proc"), false))
                {
                    checks.push(doctor::Check::new("shared-ff-lock", doctor::FAULT, evidence, "fleet shared-ff --apply --unlock", None));
                }
                let (names, unread) = self.expected_seats();
                checks.extend(resident_growth::doctor_checks_live(&settings, &self.state_root, &[], now_f));
                let exemptions = self.exemptions(&settings, &|| ctx.units.clone(), now_f);
                let rows: Vec<(String, Vec<doctor::Check>)> = Self::with_exempted(names, &exemptions)
                    .into_iter()
                    .map(|seat| { let checks = self.seat_checks(&seat, &settings, &exemptions, &estate, now_f); (seat, checks) })
                    .collect();
                const RETIRED_MECHANISMS: &[&str] = &["autofold"];
                let retired: Vec<String> = RETIRED_MECHANISMS.iter().map(|s| (*s).to_owned()).collect();
                doctor::render_doctor(&rows, Some(&checks), &retired, unread, rest.contains(&"--json"))
            }
            "seat" if rest.first() == Some(&"doctor") => {
                let sub = &rest[1..];
                if sub.iter().take_while(|w| **w != "--").any(|w| matches!(*w, "-h" | "--help")) {
                    return CommandOutput::ok(doctor::SEAT_USAGE, json!({ "usage": doctor::SEAT_USAGE }));
                }
                let words: Vec<&str> = sub.iter().copied().filter(|w| *w != "--json").collect();
                if words.len() > 1 || words.iter().any(|w| w.starts_with('-')) {
                    return CommandOutput::err(2, doctor::SEAT_USAGE, json!({ "usage": doctor::SEAT_USAGE }));
                }
                let now_f = unix_now_f64();
                let exemptions = self.exemptions(&settings, &doctor_estate::user_units, now_f);
                let (names, unread) = match words.first() {
                    Some(seat) => (vec![seat.to_string()], false),
                    None => {
                        let (names, unread) = self.expected_seats();
                        (Self::with_exempted(names, &exemptions), unread)
                    }
                };
                let estate = self.seat_estate();
                let rows: Vec<(String, Vec<doctor::Check>)> = names
                    .into_iter()
                    .map(|seat| { let checks = self.seat_checks(&seat, &settings, &exemptions, &estate, now_f); (seat, checks) })
                    .collect();
                const RETIRED_MECHANISMS: &[&str] = &["autofold"];
                let retired: Vec<String> = RETIRED_MECHANISMS.iter().map(|s| (*s).to_owned()).collect();
                doctor::render_doctor(&rows, None, &retired, unread, sub.contains(&"--json"))
            }
            "session" if rest.first() == Some(&"doctor") => {
                let exe = match doctor::session_doctor_cv(&rest[1..], &settings.text("sessions.cv_exe")) {
                    Ok(exe) => exe,
                    Err(answer) => return answer,
                };
                let timeout_s = settings.number("sessions.cv_timeout_s");
                doctor::serve_session_doctor(&rest[1..], timeout_s, |args| {
                    doctor::run_cv(&exe, args, fleetd_infra::time::safe_duration_secs(timeout_s.max(0.0)))
                })
            }
            "store" if rest.first() == Some(&"doctor") => self.store_doctor_output(&rest[1..]),
            "incidents" => {
                let enabled = settings.value("incidents.enabled") == Value::Bool(true);
                let snap = self.incidents.lock().ok().and_then(|g| g.clone());
                incidents::serve_status(rest, enabled, snap.as_ref())
            }
            other => CommandOutput::err(2, format!("unknown housekeeping verb: {other}"), json!({ "unknown_verb": other })),
        }
    }
}

impl Duty for HousekeepingDuty {
    fn number(&self) -> u8 {
        13
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &VERBS
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.op != WORDS_OP {
            return Err(Refusal::new("unsupported_operation"));
        }
        let words = call.words();
        if words.is_empty() {
            return Err(Refusal::with(
                "invalid_request",
                "cli.run words must be a non-empty list of strings",
            ));
        }
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        let out = self.dispatch_cli(call, &refs);
        let answer = CliAnswer {
            lines: if out.stdout.is_empty() {
                Vec::new()
            } else {
                out.stdout.lines().map(str::to_owned).collect()
            },
            notes: if out.stderr.is_empty() {
                Vec::new()
            } else {
                out.stderr.lines().map(str::to_owned).collect()
            },
            rc: out.rc,
        };
        Ok(answer.to_value())
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(writes_request as Writes)
    }
}

fn writes_request(request: &Map<String, Value>) -> bool {
    writes::writes_request(request)
}

#[cfg(all(test, target_os = "linux"))]
mod tierguard_tick_tests {
    use super::*;
    use fleetd_store::settings::val::Value as SettingVal;

    fn test_settings() -> tierguard::SettingsRef {
        Arc::new(|key: &str| match key {
            "tierguard.from_slice" => Some(SettingVal::Str("app.slice".into())),
            "tierguard.to_slice" => Some(SettingVal::Str("agents.slice".into())),
            "tierguard.prefixes" => Some(SettingVal::Array(vec![SettingVal::Str("run-r".into())])),
            "tierguard.agent_env" => Some(SettingVal::Array(vec![SettingVal::Str("FLEET_AGENT".into())])),
            "tierguard.unit_prefix" => Some(SettingVal::Str("tg-".into())),
            "tierguard.sweep_s" => Some(SettingVal::Float(5.0)),
            _ => None,
        })
    }

    /// danger: stuck: tierguard_tick constructed a brand-new Guard on every 5s tick, discarding Guard::clean and re-reading /proc/<pid>/environ for every scope every 5s
    #[test]
    fn tierguard_tick_reuses_clean_cache_across_ticks_without_rereading_environ() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-tierguard-tick-rchar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let global = dir.join("global");
        let state = dir.join("state");
        let chat = dir.join("chat");
        let manager = dir.join("cgroup");
        let proc_root = dir.join("proc");
        let app_slice = manager.join("app.slice");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&app_slice).unwrap();
        std::fs::create_dir_all(&proc_root).unwrap();

        let big_env = format!("HOME=/mock\0PATH=/usr/bin\0PAD={}\0", "e".repeat(16 * 1024));
        for s in 0..20u32 {
            let scope = app_slice.join(format!("app-clean-{s}.scope"));
            std::fs::create_dir_all(&scope).unwrap();
            let mut pids = String::new();
            for p in 0..3u32 {
                let pid = 10_000 + s * 10 + p;
                pids.push_str(&format!("{pid}\n"));
                let pdir = proc_root.join(pid.to_string());
                std::fs::create_dir_all(&pdir).unwrap();
                std::fs::write(pdir.join("environ"), &big_env).unwrap();
            }
            std::fs::write(scope.join("cgroup.procs"), &pids).unwrap();
        }

        let duty = HousekeepingDuty::new(&global, &state, &chat);
        let settings = test_settings();
        let mut run = |_argv: &[String]| (0, String::new());

        // Cold tick populates Guard::clean.
        assert_eq!(
            duty.tierguard_tick_with(Arc::clone(&settings), manager.clone(), proc_root.clone(), &mut run),
            Some(0)
        );

        // 40 warm ticks over unchanged scopes must not re-read the 20 x 3 x 16 KiB environ files (~38 MB if uncached).
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..40 {
            assert_eq!(
                duty.tierguard_tick_with(Arc::clone(&settings), manager.clone(), proc_root.clone(), &mut run),
                Some(0)
            );
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        eprintln!("[METRIC tierguard_tick_40x_warm] warm_rchar={warm_rchar}");
        assert!(
            warm_rchar < 512 * 1024,
            "40 warm tierguard_tick calls read {warm_rchar} B (expected < 512 KiB via persistent Guard::clean)"
        );

        // Removing a scope must prune it from Guard::clean (no unbounded growth).
        assert_eq!(
            duty.tierguard.lock().unwrap().as_ref().map(|g| g.clean_len()),
            Some(20),
            "all 20 clean scopes should be cached"
        );
        std::fs::remove_dir_all(app_slice.join("app-clean-0.scope")).unwrap();
        assert_eq!(
            duty.tierguard_tick_with(Arc::clone(&settings), manager.clone(), proc_root.clone(), &mut run),
            Some(0)
        );
        assert_eq!(
            duty.tierguard.lock().unwrap().as_ref().map(|g| g.clean_len()),
            Some(19),
            "departed scope must be pruned from Guard::clean"
        );

        // A newly added scope carrying FLEET_AGENT must still be detected and adopted immediately.
        let agent_scope = app_slice.join("app-agent.scope");
        std::fs::create_dir_all(&agent_scope).unwrap();
        let agent_pid = 99_999u32;
        let agent_pdir = proc_root.join(agent_pid.to_string());
        std::fs::create_dir_all(&agent_pdir).unwrap();
        std::fs::write(agent_pdir.join("environ"), "FLEET_AGENT=1\0HOME=/mock\0").unwrap();
        std::fs::write(agent_scope.join("cgroup.procs"), format!("{agent_pid}\n")).unwrap();
        let mut calls = 0usize;
        let mut run_adopt = |_argv: &[String]| {
            calls += 1;
            let _ = std::fs::write(agent_scope.join("cgroup.procs"), "");
            (0, String::new())
        };
        assert_eq!(
            duty.tierguard_tick_with(Arc::clone(&settings), manager.clone(), proc_root.clone(), &mut run_adopt),
            Some(1)
        );
        assert_eq!(calls, 1, "new agent-marked scope must be adopted on the next tick");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

