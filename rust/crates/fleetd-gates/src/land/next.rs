//! The words of the new landing system as the front serves them: `fleet land enter`, `undo` and `heads` (fleetd-land).
//! Everything about a project comes from its row in land.next.projects; who may touch which repository from right.rs.

use super::boxes::Boxes;
use super::duty::LandDuty;
use super::stand::{self, Asks};
use super::{alone, git, github, handed_in, kept_main, shared_ff};
use super::lead::{land_told, leads};
use super::shared::{lane_holder, now};
use fleetd_infra::argv::asks_help;
use fleetd_infra::child::{bounded, Bounded};
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_infra::{fabhome, proc};
use fleetd_land::answered::{One, State};
use fleetd_land::choose::{FromLog, Rules};
use fleetd_land::engine::Named;
use fleetd_land::enter::{Door, Limits, Others, PROOF_AGAIN_MS, PROOF_RETIRE_MS, ROAD_AFTER};
use fleetd_land::kinds::{Answer, Because, Check, Commits, Entered, Fault, Oid, Place, Project, Proof, Readers, Request, TestsBehind};
use fleetd_land::log::{Entry, Rows};
use fleetd_land::right::To;
use fleetd_land::seams::{Ask, Enter, For, Run, Stands, Time};
use fleetd_land::unread::Said;
use fleetd_land::{desk, heads, log, pace, project, right, words};
use fleetd_store::settings::{catalog::Catalog, products::Product, val};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// One look at a folder's own repository.
const GIT_BOUND: Duration = Duration::from_secs(30);
/// Cooldown before retrying an unowned head or transient room post failure in `tell_new_dead_parts`.
const DEAD_PARTS_COOLDOWN: Duration = Duration::from_secs(60);

/// In-memory stamp & cooldown gate for `tell_new_dead_parts`: steady-state 5s `LandTold` ticks perform
/// zero file reads and zero git spawns while `dead-parts.json` and `dead-parts.prev.json` stay unchanged.
#[derive(Default)]
pub(super) struct DeadPartsGate {
    settled: Option<(fleetd_infra::filecache::FileStamp, fleetd_infra::filecache::FileStamp)>,
    cooldown: Option<(fleetd_infra::filecache::FileStamp, fleetd_infra::filecache::FileStamp, Instant)>,
}
/// So often a shared folder that did not follow is asked at every pass, and from then on once in FOLDER_AGAIN_S.
const FOLDER_EAGER: u32 = 3;
const FOLDER_AGAIN_S: f64 = 60.0;
/// So long main may fail to be fetched into a shared folder, or a git lock may stand there, before the project's room hears it.
const FOLDER_TOLD_AFTER_S: f64 = 300.0;
/// So many letters of a change's own commit messages go with its files to a check.
const OWN_WORDS: usize = 100_000;

/// Stat stamp of `repo`'s `.git/config` when `.git` is a direct directory (zero file reads on steady state).
fn direct_git_config_stamp(repo: &Path) -> Option<(fleetd_infra::filecache::FileStamp, bool)> {
    let dot_git = repo.join(".git");
    std::fs::symlink_metadata(&dot_git).ok().filter(|m| m.is_dir())?;
    fleetd_infra::filecache::settled_file(&dot_git.join("config"))
}

/// The stack's land reading: how changes of the project in folder `repo` land, from the landing system's log.
/// Caches the `registry.json` -> project name resolution against settled `FileStamp`s of `registry.json` (and
/// `repo/.git/config` when direct) so steady-state 60s `stack-fab` ticks never re-read and JSON-parse the
/// ~70 KiB registry file, while edits, atomic renames, symlink swaps, or deletions invalidate immediately.
pub fn stack_pace(fleet_home: PathBuf, repo: PathBuf) -> fleetd_bones::stack_pass::layers::Read<fleetd_bones::stack_pass::layers::LandPace> {
    type ProjectCache = Option<(fleetd_infra::filecache::FileStamp, Option<fleetd_infra::filecache::FileStamp>, String)>;
    let reader = std::sync::Mutex::new(pace::Reader::default());
    let project_cache: std::sync::Mutex<ProjectCache> = std::sync::Mutex::new(None);
    fleetd_bones::stack_pass::layers::source(move |_, now| {
        if repo.as_os_str().is_empty() { return Err(fleetd_bones::stack_pass::layers::NO_CHECKOUT_NAMED.into()); }
        let registry = fleet_home.join("_global/registry.json");
        let reg_before = fleetd_infra::filecache::settled_file(&registry);
        let cfg_before = direct_git_config_stamp(&repo);
        let cached = match (&reg_before, &cfg_before) {
            (Some((rs, true)), Some((cs, true))) => {
                project_cache.lock().unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .filter(|(crs, ccs, _)| crs == rs && ccs.as_ref() == Some(cs))
                    .map(|(_, _, name)| name.clone())
            }
            (Some((rs, true)), None) if !repo.join(".git").is_file() => {
                project_cache.lock().unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .filter(|(crs, ccs, _)| crs == rs && ccs.is_none())
                    .map(|(_, _, name)| name.clone())
            }
            _ => None,
        };
        let name = match cached {
            Some(name) => name,
            None => {
                let resolved = fleetd_infra::routeread::project_of(&repo, &registry)?
                    .ok_or_else(|| format!("no source: {} is no registered project's folder", repo.display()))?;
                if let Some((rs, true)) = reg_before {
                    let reg_after = fleetd_infra::filecache::settled_file(&registry);
                    let cfg_after = direct_git_config_stamp(&repo);
                    let cfg_ok = match (&cfg_before, &cfg_after) {
                        (Some((c1, true)), Some((c2, true))) if c1 == c2 => Some(Some(*c1)),
                        (None, None) if !repo.join(".git").is_file() => Some(None),
                        _ => None,
                    };
                    if let (Some((rs2, true)), Some(cfg_stamp)) = (reg_after, cfg_ok) {
                        if rs2 == rs {
                            *project_cache.lock().unwrap_or_else(PoisonError::into_inner) =
                                Some((rs, cfg_stamp, resolved.clone()));
                        }
                    }
                }
                resolved
            }
        };
        let log = desk::log_of(&fleet_home, &name);
        let now_ms = (now * 1000.0) as u64;
        let p = reader.lock().unwrap_or_else(std::sync::PoisonError::into_inner).read(&log, now_ms).map_err(|e| e.0)?;
        Ok(fleetd_bones::stack_pass::layers::LandPace {
            waiting: p.waiting,
            oldest_wait_s: p.oldest_asked_ms.map(|at| now_ms.saturating_sub(at) as f64 / 1000.0),
            landed_1h: p.landed_1h,
            pushed_1h: p.pushed_1h,
            half_min: p.half_ms.map(|ms| ms as f64 / 60_000.0),
            half_days: p.half_days.iter().filter_map(|(day, ms)| {
                let at = fleetd_infra::time::UtcTimestamp::from_unix_parts(i64::try_from(day * 86_400).ok()?, 0)?;
                Some((at.format_utc_seconds().get(..10)?.to_owned(), *ms as f64 / 60_000.0))
            }).collect(),
            source: log.display().to_string(),
        })
    })
}

pub(super) struct Clock;

impl Time for Clock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
    }
}

fn door_with(run: Arc<dyn Run>, beside: Option<Arc<dyn Run>>, project: &Project, store: &Path, log: Arc<Rows>, keeps: Arc<fleetd_land::enter_merge::Keeps>) -> Result<Arc<dyn Enter>, Fault> {
    let others = Others { run, beside, choose: Arc::new(FromLog::new(Rules::default(), log.clone())), log, time: Arc::new(Clock) };
    let limits = Limits { check_ms: DRY_WALL_MS, swaps: SWAPS, names: NAMES, checks_at_once: None, road_after: ROAD_AFTER, together: 0, proof_again_ms: PROOF_AGAIN_MS, proof_retire_ms: PROOF_RETIRE_MS, looks: Default::default(), red_flows: Default::default() };
    Ok(Arc::new(Door::open(project.clone(), store, limits, others)?.with_keeper(keeps).with_forge(github::of(project)?)?))
}

/// No to an asker who gives a reason to go past something.
pub(super) const ASKS_NO_BECAUSE: &str = "--because goes past another's no, and land.request_askers does not let anyone past one. Next: the request's author or the project's lead asks, or ask again without --because once a seat has read it";

/// So often may main move under one change, and so many later landings are asked for the one a conflict is with.
const SWAPS: u32 = 50;
const NAMES: usize = 200;

/// A setting that is a list of words, as it stands now.
pub(super) fn words_of(fleet: &Product, key: &str) -> Result<Vec<String>, Fault> {
    let value = fleet.lookup(key, None).map(|(v, _)| val::to_serde(&v)).unwrap_or_default();
    serde_json::from_value(value).map_err(|e| Fault(format!("the setting {key} does not read: {e}. Next: fleet settings get {key}")))
}

/// The setting seats.native_family, as right.rs asks for it.
pub(super) fn native_family(fleet: &Product) -> Option<String> {
    fleet.lookup("seats.native_family", None).and_then(|(v, _)| val::to_serde(&v).as_str().map(str::to_owned))
}

/// What is said of a project whose changes the engine does not take now, and None for one it takes.
pub(super) fn off(fleet: &Product, name: &str) -> Result<Option<String>, Fault> {
    Ok(project::off(name, &words_of(fleet, project::ON)?, || fleet.history_lines(Some(project::ON), None)))
}

/// The page of one project; it begins with the project being off, when it is one of the setting's.
pub(super) fn page(fleet: &Product, from: &Path) -> Result<Vec<String>, Fault> {
    let name = from.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let ours = project::named(name, &words_of(fleet, project::PROJECTS)?).is_ok();
    let mut lines: Vec<String> = if ours { off(fleet, name)?.map(|said| format!("OFF: {said}")).into_iter().collect() } else { Vec::new() };
    if let Some(home) = from.ancestors().nth(3).filter(|home| !super::keeper::stands(home, name)) {
        let on = words_of(fleet, project::ON)?.iter().any(|n| n.trim() == name);
        lines.extend(super::keeper::comes_back(home, name).filter(|_| on));
    }
    lines.extend(heads::say(from, Clock.now_ms())?);
    Ok(lines)
}

impl LandDuty {
    pub(super) fn next_settings(&self) -> Product {
        Product::fleet(&self.fleet_home().join("_global"), Some(self.fab_home()), Catalog::shipped_fleet_arc())
    }

    /// What a job of the in-process way in printed, for the words of a refusal.
    pub(super) fn job_words<'a>(&'a self, project: &'a Project) -> impl Fn(&Proof) -> Option<String> + 'a {
        move |proof| {
            if alone::is(project) || proof.job.starts_with('/') {
                return (!proof.job.is_empty()).then(|| std::fs::read_to_string(&proof.job).ok()).flatten(); // fail-open-allow: no words is an answer
            }
            let repo = desk::store_of(self.fleet_home(), &project.name);
            let jobs = ByFab { fab: self.fab_client().ok()?, repo, fleet_home: self.fleet_home().to_owned(), fab_home: self.fab_home().to_owned(), project: project::fixed(project.clone()), over: Arc::default(), lost: Arc::default(), places: Arc::default() }; // fail-open-allow: no words is an answer
            jobs.words(proof)
        }
    }

    /// The folder's project, if this caller may land in it or read it, with where a change goes held against the settings.
    pub(super) fn next_project(&self, to: To, folder: &Path, call: &Call<'_>, caller: &Value) -> Result<(right::Entry, Project), Fault> {
        let (entry, project) = self.goes_to(self.may_do(to, folder, call, caller).map_err(Fault)?)?;
        // Which project it is, and so whom it lets read, is known only now.
        if matches!(to, To::Read(_)) && project.readers != Readers::Fleet {
            self.may_do(To::Read(project.readers), folder, call, caller).map_err(Fault)?;
        }
        Ok((entry, project))
    }

    /// The right to land in the folder's project, else what its land.request_askers gives; true: that alone. Whoever has neither
    /// hears the words of the first.
    fn land_or_ask(&self, folder: &Path, call: &Call<'_>, caller: &Value) -> Result<(right::Entry, Project, bool), Fault> {
        match self.next_project(To::Land, folder, call, caller) {
            Ok((entry, project)) => Ok((entry, project, false)),
            Err(no) => self.next_project(To::Asks, folder, call, caller).map(|(entry, project)| (entry, project, true)).map_err(|_| no),
        }
    }

    fn goes_to(&self, entry: right::Entry) -> Result<(right::Entry, Project), Fault> {
        let Some(name) = &entry.project else {
            return Err(Fault(format!("{} is no registered project. Next: fleet projects add {} --apply", entry.root.display(), entry.root.display())));
        };
        let fleet = self.next_settings();
        let rows = words_of(&fleet, project::PROJECTS)?;
        if !rows.iter().filter_map(|row| row.split_once('=')).any(|(named, _)| named.trim() == name) {
            if words_of(&fleet, project::ON)?.iter().any(|n| n.trim() == name) {
                if stand::made(self.fleet_home(), name, &rows) {
                    let (project, _) = self.facts(|facts| alone::engine_project(name, &entry, self.fleet_home(), facts))?;
                    return Ok((entry, project));
                }
                return Err(Fault(format!(
                    "project {name} stands in {}, but has no entry in {}; refusing to fall back to landing alone. Next: add its row to {} or remove it from {}, or, if it has none: fleet projects add {} --name {name} --tests behind --apply",
                    project::ON,
                    project::PROJECTS,
                    project::PROJECTS,
                    project::ON,
                    fleetd_infra::shell::quote(&entry.root.display().to_string()),
                )));
            }
            let project = self.facts(|facts| alone::project(name, &entry, self.fleet_home(), facts))?;
            return Ok((entry, project));
        }
        let mut project = project::named(name, &rows)?;
        project::goes_where(&project, &entry)?;
        project.guard = project.guard.map(|g| entry.root.join(g));
        Ok((entry, project))
    }

    fn by_gate(&self, project: &Project, root: &Path, store: &Path) -> alone::ByGate {
        alone::ByGate { root: root.to_owned(), store: store.to_owned(), fleet_home: self.fleet_home().to_owned(), fab_home: self.fab_home().to_owned(), url: project.url.clone() }
    }

    /// What merges and checks a change of this project in this process.
    fn parts_in(&self, project: &Project, root: &Path) -> Arc<desk::Parts> {
        // All paths must recheck the same homes as the front, not infer them from the store or process environment.
        let (fleet_home, fab_home) = (self.fleet_home().to_owned(), self.fab_home().to_owned());
        let keeps = kept_main::asked(fleet_home.clone(), fab_home.clone(), project.name.clone());
        if alone::is(project) {
            let gate = Arc::new(self.by_gate(project, root, &desk::store_of(&fleet_home, &project.name)));
            return Arc::new(move |project, store, log| door_with(gate.clone(), None, project, store, log, keeps.clone()));
        }
        let client = self.fab_client().map_err(|e| e.0);
        Arc::new(move |project, store, log| {
            let fab = client.clone().map_err(Fault)?;
            let jobs = || ByFab { fab: fab.clone(), repo: store.to_owned(), fleet_home: fleet_home.clone(), fab_home: fab_home.clone(), project: project::fixed(project.clone()), over: Arc::default(), lost: Arc::default(), places: Arc::default() };
            let beside: Option<Arc<dyn Run>> = if project.tests.is_empty() { None } else { Some(Arc::new(Boxes::new(jobs(), Box::new(Vec::new), DRY_WALL_MS, usize::MAX, None))) };
            door_with(Arc::new(jobs()), beside, project, store, log, keeps.clone())
        })
    }

    pub(super) fn next_enter(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> CliAnswer {
        if asks_help(rest) {
            return CliAnswer::out(0, enter_usage().split('\n').map(String::from).collect());
        }
        let Ok(Words { dry, read_first, reader, folder, because, message, tested, request }) = parse_enter_args(rest, call) else {
            return CliAnswer::refuse(2, enter_usage());
        };
        if let Some(reason) = &because {
            if !reason.chars().any(char::is_alphanumeric) {
                return CliAnswer::refuse(2, "fleet land enter: --because needs a reason in words".into());
            }
        }
        // `--reader` is a name to go with `--read-first`: with it alone there is nothing to ask for.
        if reader.is_some() && !read_first {
            return CliAnswer::refuse(2, "fleet land enter: --reader names the seat that reads a change that waits --read-first. Next: fleet land enter --read-first --reader SEAT".into());
        }
        let reader = reader.filter(|s| !s.is_empty());
        let tested = tested.to_ascii_lowercase();
        answer_rc("enter", match request {
            Some(_) if dry || message.is_some() => Err(Fault("a request has its own words, and its checks run on its merge alone. Next: fleet land enter --request N, without --dry and --message".into())),
            Some(number) => self.enter_request(number, &folder, &tested, (because.as_deref(), read_first, reader.as_deref()), call, caller).map(done),
            None => self.enter_or_dry(&folder, &tested, (dry, read_first, reader.as_deref()), (because.as_deref(), message.as_deref()), call, caller),
        })
    }

    /// A pull request goes in as it stands now, when its author or the project's lead asks. Whose it is the claim of its branch
    /// says, else the login that opened it. One that land.request_askers names asks for exactly the commit it names in full, past
    /// nobody's no, and for no seat's lane.
    fn enter_request(&self, number: u64, folder: &Path, tested: &str, (because, read_first, reader): (Option<&str>, bool, Option<&str>), call: &Call<'_>, caller: &Value) -> Result<(bool, Vec<String>), Fault> {
        let (entry, project, only_asks) = self.land_or_ask(folder, call, caller)?;
        if entry.handed_row.is_some() {
            return Err(Fault(format!(
                "a handed-off row grants landing only its own lane in {}, not pull request {}{number}. Next: fleet land enter from the row's lane, without --request",
                project.name, words::REQUEST
            )));
        }
        self.main_is_free(&project.name)?;
        let forge = github::of(&project)?.ok_or_else(|| Fault(format!("{} takes no pull requests: its row has no \"requests\". Next: fleet land enter from the folder of the change", project.name)))?;
        if let Some(said) = off(&self.next_settings(), &project.name)? {
            return Err(Fault(said));
        }
        // GitHub can merge onto a main that moved after our last look. What is on main then is checked behind it, by an engine or by nobody.
        if !self.requests_here && !stand::takes_orders(self.fleet_home(), &project.name) {
            return Err(Fault(format!("no engine stands for {0}, and nobody would check what GitHub made main if it moved meanwhile, so no request is taken. Next: fleet projects add {1} --name {0} --tests behind --apply, or fleet land enter from the folder of the change", project.name, fleetd_infra::shell::quote(&entry.root.display().to_string()))));
        }
        let _leaves = alone::Leaves(&self.desk, &project);
        let now_is = forge.pull(number)?;
        if let Some(why) = now_is.unfit(&project.trunk).filter(|_| !matches!(now_is.stands, Stands::Merged(_))) {
            return Err(Fault(why));
        }
        if !now_is.head.as_str().starts_with(tested) {
            return Err(Fault(format!("{}{number} stands at {} and not at {tested}, so nothing is handed in. Next: read that commit and name it", words::REQUEST, now_is.head)));
        }
        let by = call.caller_text("name").unwrap_or("").to_owned();
        let home = self.fleet_home();
        let holder = lane_holder(&entry.root, &now_is.branch, self.claims_file()).map_err(Fault)?;
        let is_lane = holder.is_some();
        let author = holder.unwrap_or(now_is.author);
        // A login that has the asker's own name makes it no author.
        let asker = only_asks || !author.eq_ignore_ascii_case(&by) && !leads(home, self.fab_home(), &entry.root, &by);
        if asker {
            if is_lane || !only_asks && self.may_do(To::Asks, folder, call, caller).is_err() {
                return Err(Fault(format!("{}{number} is {author}'s, and it lands when its author or the lead of {} asks. Next: ask one of them for fleet land enter --request {number} {}", words::REQUEST, project.name, now_is.head)));
            }
            if tested != now_is.head.as_str() {
                return Err(Fault(format!("{by} may ask for {}{number} only at a commit it names in full. Next: read the request as it stands, then fleet land enter {} --request {number}", words::REQUEST, now_is.head)));
            }
            if because.is_some() {
                return Err(Fault(ASKS_NO_BECAUSE.into()));
            }
        }
        let lines = handed_in::ask_request(&home.join("_global"), &entry, &now_is.branch, because, self.tasks().map(Arc::as_ref))?;
        let author_family = self.family(&author, call, caller).unwrap_or_else(|| "unknown".into());
        let asked = desk::Asked { from: project.url.clone().into(), branch: now_is.branch, tip: now_is.head, base: forge.onto(number)?, author, author_family, message: None, because: because.map(str::to_owned), request: Some(Request { number, by }), read_first, reader: reader.map(str::to_owned) };
        self.goes(&entry, &project, (asked, asker), lines, call)
    }

    fn enter_or_dry(&self, folder: &Path, tested: &str, (dry, read_first, reader): (bool, bool, Option<&str>), (because, message): (Option<&str>, Option<&Path>), call: &Call<'_>, caller: &Value) -> Result<(i32, Vec<String>), Fault> {
        let (entry, project) = self.next_project(To::Land, folder, call, caller)?;
        // A dry run pushes nothing, and is the same everywhere.
        let kept = !dry && self.main_is_kept(&project.name)?;
        if kept && (message.is_some() || read_first) {
            return Err(Fault(format!("{} in {}: they read the change and choose its words when they merge it. Next: fleet land enter, without --message and --read-first", words::KEPT, project.name)));
        }
        let message = match message {
            Some(_) if project.commits != Commits::Squash => return Err(Fault(format!("a landing of {} is a merge, which has no words of the author's. Next: enter it without --message", project.name))),
            Some(file) => Some(std::fs::read_to_string(file).map_err(|e| Fault(format!("{}: {e}. Next: name the file of the words", file.display())))?), // fail-open-allow: the error goes out with its path
            None => None,
        };
        let _leaves = alone::Leaves(&self.desk, &project);
        let (branch, place, loose) = folder_head(&entry)?;
        // Another hand can have committed there since the one who asks tested it.
        if !place.commit.as_str().starts_with(tested) {
            return Err(Fault(format!("HEAD of {} is {} and not {tested}, so nothing is handed in. Next: test {} and enter it by that name, or enter {tested} from a folder that stands on it", entry.lane.display(), place.commit, place.commit)));
        }
        // Where no push of main comes of it, the project's hook is not asked for one: it is asked at the push of the branch.
        let hookless = kept.then(|| Project { guard: None, ..project.clone() });
        let mut lines = handed_in::ask(&self.fleet_home().join("_global"), &entry, hookless.as_ref().unwrap_or(&project), &branch, &place, because, self.tasks().map(Arc::as_ref))?;
        if dry {
            lines.extend(loose);
            let (proofs, said) = self.checked(&entry, &project, &entry.lane, &place, vec![Check::Secrets, Check::Types(Default::default())])?;
            lines.extend(said);
            return Ok(done((proofs.iter().all(|p| p.answer == Answer::Passed), lines)));
        }
        let author = entry
            .handed_row
            .is_none()
            .then(|| helpers_seat(&entry.lane, &branch, &place))
            .flatten()
            .unwrap_or_else(|| call.caller_text("name").unwrap_or("").to_owned());
        if let Ok(fab) = self.fab_client() {
            lines.extend(super::own_red::check(
                &fab,
                self.fleet_home(),
                &self.next_settings(),
                &entry.lane,
                (&project.name, &project.url),
                &branch,
                &author,
                &place,
                because,
            )?);
        }
        if kept {
            lines.extend(loose);
            return self.hand_to_people(&entry, &project, (&branch, &place.commit), &author, lines);
        }
        let asked = desk::Asked {
            from: entry.lane.clone(),
            branch,
            tip: place.commit,
            base: place.parent,
            author_family: self.family(&author, call, caller).unwrap_or_else(|| "unknown".into()),
            author,
            message,
            because: because.map(str::to_owned),
            request: None,
            read_first,
            reader: reader.map(str::to_owned),
        };
        // Last: who reads the answer looks for its verdict first.
        let named = |said| kept_main::names_the_way(&entry, &project.name, said);
        let (landed, mut lines) = self.goes(&entry, &project, (asked, false), lines, call).map_err(|why| Fault(named(why.0)))?;
        if !landed {
            lines = named(lines.join("\n")).split('\n').map(str::to_owned).collect();
        }
        lines.extend(loose);
        Ok(done((landed, lines)))
    }

    /// Runs those of these checks that this row has a command for, on one commit that `repo` holds: what each said, in lines too.
    pub(super) fn checked(&self, entry: &right::Entry, project: &Project, repo: &Path, place: &Place, checks: Vec<Check>) -> Result<(Vec<Proof>, Vec<String>), Fault> {
        let run: Box<dyn Run> = if alone::is(project) {
            Box::new(self.by_gate(project, &entry.root, &desk::store_of(self.fleet_home(), &project.name)))
        } else {
            Box::new(ByFab { fab: self.fab_client()?, repo: repo.to_owned(), fleet_home: self.fleet_home().to_owned(), fab_home: self.fab_home().to_owned(), project: project::fixed(project.clone()), over: Arc::default(), lost: Arc::default(), places: Arc::default() })
        };
        let asks = checks.into_iter().map(|check| Ask { check, place: place.clone(), why: For::Door, change: None, wall_ms: DRY_WALL_MS });
        let (asks, none): (Vec<Ask>, Vec<Ask>) = asks.partition(|a| project::command(project, &a.check, &a.place).is_some());
        let mut lines: Vec<String> = none.iter().map(|a| format!("{}: no command of the project for it here", check_word(&a.check))).collect();
        let proofs = run.run(&asks);
        lines.extend(proofs.iter().map(|p| format!("{}: {:?} ({} job {}, {} ms)", check_word(&p.check), p.answer, p.runner, p.job, p.ended_ms - p.started_ms)));
        Ok((proofs, lines))
    }

    /// Hands it to the process that stands for the project, else works on it in this one. `asker`: by land.request_askers alone.
    fn goes(&self, entry: &right::Entry, project: &Project, (asked, asker): (desk::Asked, bool), mut lines: Vec<String>, call: &Call<'_>) -> Result<(bool, Vec<String>), Fault> {
        if let Some(said) = if alone::is(project) { None } else { off(&self.next_settings(), &project.name)? } {
            return Err(Fault(said));
        }
        let helper = call.request.get("env").and_then(|e| e.get(fleetd_chat::delivery::HELPER_CALL).or_else(|| e.get(fleetd_chat::delivery::HELPER_AGENT_ENV)));
        stand::keep_helper(self.fleet_home(), &project.name, asked.tip.as_str(), helper.and_then(Value::as_str).filter(|h| fleetd_chat::delivery::valid_helper_id(h)));
        if let Some(said) = self.handed(project, call, || Asks::enter(project.name.clone(), asked.clone(), asker)) {
            let (landed, said) = said?;
            if landed {
                if let Some(sha) = landed_sha_in(&said) {
                    self.tell_handed_land(&project.name, &entry.root, &asked.branch, &asked.author, &sha, entry.handed_row.as_deref());
                }
            }
            let name = landed.then(|| landed_name_in(&said).map(str::to_owned)).flatten(); // fail-open-allow: one that came in through another change has no undo of its own
            lines.extend(said);
            if landed {
                self.tell_past(project, &entry.lane, &mut lines);
            }
            let room = landed.then(|| self.room(&entry.lane).ok()).flatten(); // fail-open-allow: the change has landed; without a room there is nothing to name
            lines.extend(behind_line(project, landed, room, name.as_deref()));
            lines.extend(cure_line(self.fleet_home(), &project.name, &asked.tip).filter(|_| !landed));
            return Ok((landed, lines));
        }
        let (change, entered) = self.desk.enter(project, asked, &*self.parts_in(project, &entry.root), &Clock)?;
        let also = self.desk.batch_reds(&change, &entered);
        let (landed, said) = words::say(project, &change, &entered, self.desk.took_ms(&change, Clock.now_ms())?, &self.job_words(project), &also);
        // No standing process answered this one, so its marker is written here for the same close of [ACT] rows.
        if let Entered::Landed(l) = &entered {
            let orders = self.fleet_home().join(desk::DIR).join(format!("{}.orders", project.name));
            drop(stand::note_landed(&orders, &change.id.0, l.place.commit.as_str(), &change.author, change.tip.as_str())); // fail-open-allow: the change has landed; the close is the room's to miss
            self.tell_handed_land(&project.name, &entry.root, &change.id.0, &change.author, l.place.commit.as_str(), entry.handed_row.as_deref());
            if l.unread && l.undoes.is_none() && !l.touched.dangers.is_empty() {
                self.ask_flagged_read(&entry.lane, project, l, (l.change == change.id && l.asked_at_ms == change.asked_at_ms).then_some(&change.tip));
            }
        }
        lines.extend(said);
        lines.extend(self.desk.guest(project, &change, &entered, &|| self.facts(|facts| alone::may_read(project, facts)), Clock.now_ms())?);
        lines.extend(self.desk.beside(&change, landed)?);
        if alone::is(project) {
            let trusted_paths = alone::has_trusted_paths(&entry.root, self.fleet_home(), self.fab_home());
            lines = alone::said(project, &entered, trusted_paths, lines);
            lines = self.own_words(project, &entry.root, &change, &entered, lines);
        }
        lines.extend(cure_line(self.fleet_home(), &project.name, &change.tip).filter(|_| !landed));
        if landed {
            self.tell_past(project, &entry.lane, &mut lines);
        }
        Ok((landed, lines))
    }

/// Whoever said a no that a change goes past hears of it in the project's room.
    fn tell_past(&self, project: &Project, from: &Path, lines: &mut Vec<String>) {
        let past: Vec<&str> = lines.iter().map(String::as_str).filter(|l| l.starts_with(words::PAST)).collect();
        if past.is_empty() {
            return;
        }
        let row = format!("fleet land enter, {}: {}", project.name, past.join(" "));
        if let Err(why) = self.tell_read(from, &row) {
            lines.push(format!("no room was told of the no: {why}"));
        }
    }

    fn tell_handed_land(&self, project: &str, root: &Path, lane: &str, author: &str, sha: &str, known_row: Option<&str>) {
        let author = desk::seat_of(author);
        let Some(row_id) = known_row.map(str::to_owned).or_else(|| super::lanetask::unique_task_for_branch(root, lane)) else {
            return;
        };
        let global = self.fleet_home().join("_global");
        let tasks = self.tasks().map(Arc::as_ref);
        let granter = match tasks.and_then(|t| t.row_handed_land_by(&global, &row_id, project, author)) {
            Some(found) => found,
            None => fleetd_tasks::Tasks::open(&global)
                .row_strict(&row_id)
                .ok()
                .flatten()
                .and_then(|row| fleetd_tasks::handoff::row_handed_land_by(&global, &row, project, author)),
        };
        let Some(granter) = granter else { return };
        let lead = fleetd_tasks::handoff::project_lead_for(&global, project)
            .or_else(|| land_told(self.fleet_home(), self.fab_home(), root))
            .unwrap_or(granter);
        let lane_short = lane.strip_prefix("lane/").unwrap_or(lane);
        let row_line = format!("landed {lane_short} on {project} at {sha} by {author}");
        if let Some(door) = tasks {
            let _ = door.comment(&row_id, &row_line); // fail-open-allow: the change has landed
        }
        if !lead.eq_ignore_ascii_case(author) {
            let dm_line = format!("@{lead} [FYI] {row_id} of {project} landed by {author} ({lane_short}) at {sha}");
            let dm_key = format!("land-handed/{project}/{row_id}/{sha}");
            let _ = self.tell_lane(&lead, &dm_line, &dm_key); // fail-open-allow: the change has landed
        }
    }
}

/// Extract the 40-hex landed commit SHA from `words::say` output (`landed <40-hex> on ...`).
fn landed_sha_in(lines: &[String]) -> Option<String> {
    lines.iter().find_map(|line| {
        let rest = line.strip_prefix("landed ")?;
        let tok = rest.split_whitespace().next()?;
        (tok.len() == 40 && tok.bytes().all(|b| b.is_ascii_hexdigit())).then(|| tok.to_owned())
    })
}

/// The name of the change that line says is on main: a lane's second landing is LANE~2, and an undo by the bare name may mean another.
fn landed_name_in(lines: &[String]) -> Option<&str> {
    lines.iter().find_map(|line| line.strip_prefix("landed ")?.split_once(" ms: ")?.1.split_once(" (").map(|(name, _)| name))
}

impl LandDuty {

    /// Ask another family in the project's room to read a flagged unread landing, first rank (deletions on top).
    fn ask_flagged_read(&self, from: &Path, project: &Project, landed: &fleetd_land::kinds::Landed, own: Option<&Oid>) {
        let author = desk::seat_of(&landed.author);
        let author_fam = self.facts(|facts| right::family_of(author, facts)).unwrap_or_else(|| project.family_of(author, fleetd_land::readers::UNKNOWN));
        let seats = self.facts(|facts| alone::may_read(project, facts)).unwrap_or_default();
        let fab = Product::fab(self.fab_home(), Some(&self.fleet_home().join("_global")), Catalog::shipped_fab());
        let pairs = words_of(&fab, "land.read.pairs").unwrap_or_default();
        let global = self.fleet_home().join("_global");
        let seat_role: &(dyn Fn(&str) -> Option<serde_json::Value> + Send + Sync) = &|seat| alone::seat_record(&global, seat);
        let trait_rows = stand::role_trait_rows(self.fleet_home());
        let log_path = desk::log_of(self.fleet_home(), &project.name);
        let claims = rows_holding_claims(&log_path);
        let pick = stand::Picker::new(self.fleet_home(), &trait_rows, seat_role).with_silent(&claims);
        let (turn, asked_tip) = stand::with_lifecycle(&log_path, false, |rows| {
            let mut tips = HashMap::new();
            let mut landings = 0usize;
            for row in rows {
                match &row.event {
                    fleetd_land::log::Event::Asked(c) if c.through.is_none() => {
                        tips.insert((c.id.clone(), c.asked_at_ms), c.tip.clone());
                    }
                    fleetd_land::log::Event::Landed(l) if l.undoes.is_none() && l.unread && !l.touched.dangers.is_empty() => landings += 1,
                    _ => {}
                }
            }
            (landings.saturating_sub(1), tips)
        })
        .unwrap_or((0, HashMap::new()));
        let dangers = landed.touched.human_labels();
        let urgent = if landed.touched.dangers.iter().any(|d| d.veto_rank() == 0) { "URGENT " } else { "" };
        let first_rank = landed.touched.dangers.iter().any(|d| d.veto_rank() <= 1);
        let picked = stand::pick_flagged_reader(author, &author_fam, &seats, &pairs, turn, first_rank, &pick);
        let who = picked.as_ref().map(|(s, _)| format!("@{s} ")).unwrap_or_default();
        let rule = picked.map_or_else(|| "pair".to_owned(), |(_, r)| r.word().to_owned());
        let asked = asked_tip.get(&(landed.change.clone(), landed.asked_at_ms)).or(own);
        let read_target = asked.or_else(|| (project.commits == Commits::Squash).then_some(&landed.place.commit));
        let row = format!(
            "[ACT] {who}{urgent}first-rank read ({rule}), {}: {} (lane tip {}, landed {}) by {author} landed flagged unread ({}) — {} — readers elsewhere: {}",
            project.name,
            landed.change.0,
            asked.map_or("unknown", Oid::as_str),
            landed.place.commit,
            dangers.join(", "),
            read_target.map_or_else(|| "lane tip missing: ask the author in the room, do not read the merge".to_owned(),
                |t| stand::look_of(self.fleet_home(), &project.name, &landed.place.parent, &landed.place.commit, t) + &stand::flagged_tail()),
            stand::readers_elsewhere(self.fleet_home(), &project.name, landed)
        ) + &read_target.map(|t| self.desk.put_back(&project.name, t)).unwrap_or_default()
            + &read_target.map(|t| format!(" — {}", stand::tests_on_commit(&self.fab_client().unwrap_or_else(|_| self.fleet_home().join("entry-points").join("fab")),
                &desk::store_of(self.fleet_home(), &project.name), &[t.as_str(), landed.place.commit.as_str()], fleetd_land::desk::branch_of(&landed.change)))).unwrap_or_default()
            + words::READ_HOW;
        let _ = self.tell_read(from, &row); // fail-open-allow: the change has landed; the room ask is best-effort
    }

    /// Hands in a commit that this machine made and no branch has, in the name of the seat whose change it carries, on a lane of its
    /// own: a cure of what did not compile. The author must still have the right to enter the lane.
    pub fn enter_made(&self, seat: &str, (folder, branch, tip): (&Path, &str, &str), wait: Duration) -> Result<HandedIn, Fault> {
        let who = right::Caller { name: seat, own: None, teams: true };
        let entry = match self.facts(|facts| right::may_enter(&who, folder, facts)) {
            Ok(entry) => entry,
            Err(why) => return Ok(HandedIn::Not(why)),
        };
        let (entry, project) = self.goes_to(entry)?;
        if let Some(said) = off(&self.next_settings(), &project.name)? {
            return Err(Fault(said));
        }
        // Whoever made the commit leaves it to its author, who hands it to the people of that project.
        if let Err(Fault(why)) = self.main_is_free(&project.name) {
            return Ok(HandedIn::Not(why));
        }
        let place = place_of(&entry, tip)?;
        let branch = branch.to_owned();
        let mut lines = match handed_in::ask(&self.fleet_home().join("_global"), &entry, &project, &branch, &place, None, self.tasks().map(Arc::as_ref)) {
            Ok(notes) => notes,
            Err(Fault(why)) => return Ok(HandedIn::Not(why)),
        };
        let home = self.fleet_home();
        if !stand::takes_orders(home, &project.name) {
            return Err(Fault(format!("no process stands for {}", project.name)));
        }
        let seal = self.seal.as_ref().ok_or_else(|| Fault("this front holds no key to sign an order with".into()))?;
        let family = self.facts(|facts| right::family_of(seat, facts)).unwrap_or_else(|| "unknown".into());
        let asked = desk::Asked { from: entry.lane, branch, tip: place.commit, base: place.parent, author: seat.to_owned(), author_family: family, message: None, because: None, request: None, read_first: false, reader: None };
        let name = project.name.clone();
        let log = desk::log_of(home, &name);
        // Keep the strict history check before sending a repair order.
        if !matches!(log.try_exists(), Ok(false)) {
            stand::with_lifecycle(&log, true, |_| ())?;
        }
        // From here on the order may lie there, whatever is said.
        Ok(match stand::hand_over(home, &name, Asks::enter(project.name, asked, false), &**seal, wait) {
            Ok((landed, said)) => {
                lines.extend(said);
                HandedIn::Answered(landed, lines)
            }
            Err(Fault(why)) => HandedIn::Sent(why),
        })
    }

    /// The answer of the process that stands for this project, to the order of the one whose key is proved here. None: no
    /// process of its own, and the change is worked on in this one.
    fn handed(&self, project: &Project, call: &Call<'_>, ask: impl FnOnce() -> Asks) -> Option<Result<(bool, Vec<String>), Fault>> {
        self.handed_wait(project, ask, waits(call), None)
    }

    /// [handed] waited `wait` at most; an order whose answer is not there by then is answered `taken` (done) when one is
    /// named: it stands, and its answer reaches the one who asked by itself ([stand::untaken]).
    fn handed_wait(&self, project: &Project, ask: impl FnOnce() -> Asks, wait: Duration, taken: Option<String>) -> Option<Result<(bool, Vec<String>), Fault>> {
        let home = self.fleet_home();
        // A project that lands alone by its own settings never goes to a standing engine.
        if !stand::takes_orders(home, &project.name) || alone::is(project) {
            return None;
        }
        let Some(seal) = &self.seal else {
            return Some(Err(Fault("this front holds no key to sign an order with".into())));
        };
        Some(match taken {
            Some(taken) => stand::hand_over_taken(home, &project.name, ask(), &**seal, wait, taken),
            None => stand::hand_over(home, &project.name, ask(), &**seal, wait),
        })
    }

    /// Tells the project's room each answer that nobody waits for any more.
    pub(super) fn tell_new_dead_parts(&self, home: &Path) -> Result<usize, String> {
        use super::deadparts;
        use fleetd_infra::filecache::settled_file;
        let estate = home.join("_global");
        let reading_path = estate.join("dead-parts.json");
        let prev_path = estate.join("dead-parts.prev.json");
        let (Some((new_stamp, new_settled)), Some((prev_stamp, prev_settled))) = (settled_file(&reading_path), settled_file(&prev_path)) else {
            return Ok(0);
        };
        {
            let gate = self.dead_parts_gate.lock().unwrap_or_else(PoisonError::into_inner);
            if new_settled && prev_settled && gate.settled == Some((new_stamp, prev_stamp)) {
                return Ok(0);
            }
            if gate.cooldown.is_some_and(|(ns, ps, until)| ns == new_stamp && ps == prev_stamp && Instant::now() < until) {
                return Ok(0);
            }
        }
        let cache_settled = || {
            if new_settled && prev_settled
                && settled_file(&reading_path) == Some((new_stamp, true))
                && settled_file(&prev_path) == Some((prev_stamp, true))
            {
                let mut gate = self.dead_parts_gate.lock().unwrap_or_else(PoisonError::into_inner);
                gate.settled = Some((new_stamp, prev_stamp));
                gate.cooldown = None;
            }
        };
        let arm_cooldown = || {
            let mut gate = self.dead_parts_gate.lock().unwrap_or_else(PoisonError::into_inner);
            gate.cooldown = Some((new_stamp, prev_stamp, Instant::now() + DEAD_PARTS_COOLDOWN));
        };
        let Some(new) = deadparts::reading(&reading_path) else { return Ok(0) };
        let marker = estate.join("dead-parts-named.json");
        // Check the tiny marker before reading dead-parts.prev.json or spawning git.
        // fail-open-allow: a missing or unreadable marker only lets the reading be named again, and the row key holds it once
        let named_head = std::fs::read(&marker)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get("head").and_then(serde_json::Value::as_str).map(str::to_owned));
        if named_head.as_deref() == Some(new.head.as_str()) {
            cache_settled();
            return Ok(0);
        }
        let Some(prev) = deadparts::reading(&prev_path) else { return Ok(0) };
        if new.head.is_empty() || new.head == prev.head {
            cache_settled();
            return Ok(0);
        }
        let mark = || {
            let bytes = format!("{}\n", serde_json::json!({"head": new.head}));
            let _ = super::shared::publish_state(&marker, bytes.as_bytes()); // fail-open-allow: the row key holds the reading once
        };
        let fresh = deadparts::newly_dead(&new, &prev);
        if fresh.is_empty() {
            mark();
            cache_settled();
            return Ok(0);
        }
        // The project whose land store holds the judged head is the one this reading is of.
        let names = crate::land::stand::projects_words(home).map(|rows| crate::land::stand::names_from(&rows)).unwrap_or_default();
        let Some((root, store)) = names.into_iter().find_map(|name| {
            let store = fleetd_land::desk::store_of(home, &name);
            if !deadparts::has_commit(&store, &new.head) {
                return None;
            }
            let root = self.facts(|facts| right::checkout(&name, facts)).ok()?;
            Some((root, store))
        }) else {
            arm_cooldown();
            return Ok(0);
        };
        let listed: Vec<_> = fresh
            .iter()
            .take(deadparts::NAMED)
            .map(|p| {
                let change = deadparts::change_of(&store, p, &prev.head, &new.head);
                let who = change.as_deref().and_then(|c| deadparts::author_of(&store, c));
                (p.clone(), change.map(|c| (c, who.as_ref().map(|(a, _)| a.clone()).unwrap_or_default(), who.as_ref().map(|(_, l)| l.clone()).unwrap_or_default())))
            })
            .collect();
        let text = deadparts::row_text(&prev.head, &new.head, &listed, fresh.len(), &reading_path);
        let key = format!("dead-parts-new/{}", new.head.chars().take(12).collect::<String>());
        match self.tell_room(&root, &text, &key) {
            Ok(_) => {
                mark();
                cache_settled();
                Ok(1)
            }
            Err(why) => {
                arm_cooldown();
                Err(format!("new dead parts: {why}"))
            }
        }
    }

    pub fn tell_untaken(&self) -> Result<usize, String> {
        let home = self.fleet_home();
        let (mut told, mut failed) = (0, None);
        for u in fleetd_bones::clock::note_spent("untaken_scan", || stand::untaken(home).into_iter().chain(stand::to_authors(home)).collect::<Vec<_>>()) {
            let receipt = u.receipt;
            if let (Some((seat, helper)), Some(door)) = (&u.helper, &self.room_post) {
                let late = u.files[0].metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > stand::HELPER_HEARS));
                let helper_key = u.helper_key();
                if receipt && !self.author_heard.lock().unwrap_or_else(PoisonError::into_inner).contains(&u.key) {
                    match self.tell_lane(&u.to.seat, &u.row, &u.key) {
                        Ok(_) => drop(self.author_heard.lock().unwrap_or_else(PoisonError::into_inner).insert(u.key.clone())),
                        Err(why) => failed = failed.or(Some(format!("{}: {why}", u.files[0].display()))),
                    }
                }
                // One that has heard is offered nothing: its line would be written anew, and it would hear it twice.
                let has_heard = self.helper_heard.lock().unwrap_or_else(PoisonError::into_inner).contains(&u.key);
                let line = (!late && !has_heard).then_some(u.row.strip_prefix("[ACT] ").unwrap_or(&u.row).trim_start_matches(&format!("@{seat} ")));
                let offered = door.helper_line(seat, helper, &helper_key, line);
                // helper_line takes the .heard file on the pass that returns true. Keep the hearing here until the files go.
                let heard = matches!(offered, Ok(true)) || (matches!(offered, Ok(false)) && has_heard);
                if heard {
                    self.helper_heard.lock().unwrap_or_else(PoisonError::into_inner).insert(u.key.clone());
                    // The helper has heard it. Keep the files until the author has too: a failed tell_lane
                    // must not lose the receipt when the helper's heard file makes the next pass delete them.
                    if receipt && !self.author_heard.lock().unwrap_or_else(PoisonError::into_inner).contains(&u.key) {
                        match self.tell_lane(&u.to.seat, &u.row, &u.key) {
                            Ok(_) => drop(self.author_heard.lock().unwrap_or_else(PoisonError::into_inner).insert(u.key.clone())),
                            Err(why) => {
                                failed = failed.or(Some(format!("{}: {why}", u.files[0].display())));
                                continue;
                            }
                        }
                    }
                    self.author_heard.lock().unwrap_or_else(PoisonError::into_inner).remove(&u.key);
                    self.helper_heard.lock().unwrap_or_else(PoisonError::into_inner).remove(&u.key);
                    u.files.iter().for_each(|f| drop(std::fs::remove_file(f))); // fail-open-allow: heard once, offered no more
                    told += 1;
                    continue;
                }
                if matches!(offered, Ok(false)) && !late {
                    continue;
                }
            }
            let told_one = fleetd_bones::clock::note_spent("untaken_tell", || match receipt {
                true => self.tell_lane(&u.to.seat, &u.row, &u.key),
                false => self.facts(|facts| right::checkout(&u.project, facts)).and_then(|root| self.tell_room(&root, &u.row, &u.key)),
            });
            match told_one {
                Ok(_) => {
                    self.author_heard.lock().unwrap_or_else(PoisonError::into_inner).remove(&u.key);
                    self.helper_heard.lock().unwrap_or_else(PoisonError::into_inner).remove(&u.key);
                    u.files.iter().for_each(|f| drop(std::fs::remove_file(f))); // fail-open-allow: the room takes the same key once
                    told += 1;
                }
                Err(why) => failed = failed.or(Some(format!("{}: {why}", u.files[0].display()))),
            }
        }
        // A change that landed closes the room's open [ACT] rows of its lane: a refusal told and never taken back.
        // Its project's shared folder then follows main, once a pass however many landed, and is asked until it has.
        for l in fleetd_bones::clock::note_spent("landed_scan", || stand::landed(home)) {
            let root = self.facts(|facts| right::checkout(&l.project, facts));
            if let Ok(root) = &root {
                self.tell_handed_land(&l.project, root, &l.lane, &l.by, &l.sha, None);
            }
            let closed = fleetd_bones::clock::note_spent("landed_close", || {
                root.and_then(|root| self.room(&root))
                    .and_then(|room| self.close_acts(&room, &l.project, &l.lane, &l.sha, &l.by))
            });
            // The folder is noted as behind before the marker goes, so no landing is lost in between.
            // An author that is an agent of the fleet is owed a line ([stand::to_authors]): a program is told nothing.
            let owed = self.facts(|facts| alone::is_seat_active(facts.global, &l.by) && right::family_of(&l.by, facts).is_some());
            let told_of = l.file.file_name().and_then(|n| n.to_str()).map(|n| l.file.with_file_name(n.replacen("landed-", "told-", 1))).filter(|_| owed);
            match closed.and_then(|()| stand::follow_now(home, &l.project)) {
                // fail-open-allow: closed or nothing to close with; a marker that stays is looked at again
                Ok(()) => drop(told_of.map_or_else(|| std::fs::remove_file(&l.file), |told| std::fs::rename(&l.file, told))),
                Err(why) => failed = failed.or(Some(format!("{}: {why}", l.file.display()))),
            }
        }
        for (project, root) in fleetd_bones::clock::note_spent("landed_projects", || self.landed_projects()) {
            let green = fleetd_bones::clock::note_spent("red_asks_read", || self.red_heads(&project));
            let seen = stand::red_ask_seen(home, &project);
            if seen.as_deref() == Some(green.signature().as_str()) {
                continue;
            }
            let closed = fleetd_bones::clock::note_spent("red_ask_close", || self.room(&root).and_then(|room| self.close_reds(&room, &project, &green)));
            match closed {
                Ok(()) => stand::keep_red_ask(home, &project, &green.signature()),
                Err(why) => failed = failed.or(Some(format!("{}: {why}", std::path::Path::new(&project).display()))),
            }
        }
        for (project, mut behind) in fleetd_bones::clock::note_spent("behind_scan", || stand::behind(home)) {
            if behind.next_s > now() {
                continue;
            }
            let there = fleetd_bones::clock::note_spent("behind_follow", || self.follow(&project, &mut behind));
            if matches!(there, Ok(true)) {
                stand::caught_up(home, &project);
                continue;
            }
            behind.tries = behind.tries.saturating_add(1);
            behind.next_s = if behind.tries < FOLDER_EAGER { 0.0 } else { now() + FOLDER_AGAIN_S };
            let kept = stand::keep_behind(home, &project, &behind);
            if let Err(why) = there.and(kept) {
                failed = failed.or(Some(format!("shared folder of {project}: {why}")));
            }
        }
        for pass in [fleetd_bones::clock::note_spent("dead_parts_tell", || self.tell_new_dead_parts(home)), fleetd_bones::clock::note_spent("engines_keep", || self.keep_engines())] {
            match pass {
                Ok(n) => told += n,
                Err(why) => failed = failed.or(Some(why)),
            }
        }
        failed.map_or(Ok(told), Err)
    }

    /// Every project `land.next.projects` names, with its checkout: none of them is one this front cannot name.
    fn landed_projects(&self) -> Vec<(String, PathBuf)> {
        let rows = words_of(&self.next_settings(), project::PROJECTS).unwrap_or_default();
        rows.iter()
            .filter_map(|r| r.split_once('=').map(|(n, _)| n.trim().to_owned()))
            .filter_map(|name| self.facts(|facts| right::checkout(&name, facts)).ok().map(|root| (name.clone(), root)))
            .collect()
    }

    /// Where a word on commit `tip` belongs when no --repo names it: the caller's folder, unless that does not hold the commit and the landing store of exactly one project does.
    fn folder_of(&self, folder: PathBuf, tip: &str) -> PathBuf {
        let commit = format!("{tip}^{{commit}}");
        let holds = |dir: &Path| git::run(dir, &["rev-parse", "--verify", "--quiet", &commit], GIT_BOUND, &[("GIT_NO_LAZY_FETCH", "1")]).ok();
        if !(7..=40).contains(&tip.len()) || !tip.bytes().all(|b| b.is_ascii_hexdigit()) || holds(&folder) {
            return folder;
        }
        let mut of: Vec<PathBuf> = self.landed_projects().into_iter().filter(|(name, _)| holds(&desk::store_of(self.fleet_home(), name))).map(|(_, root)| root).collect();
        if of.len() == 1 { of.remove(0) } else { folder }
    }

    fn red_heads(&self, name: &str) -> super::ports::GreenHeads {
        let log = desk::log_of(self.fleet_home(), name);
        let reds = heads::open_reds_of(&log).unwrap_or_default();
        let green = heads::greens_of(&log).unwrap_or_default();
        let secs = |ms: u64| ms / 1000;
        super::ports::GreenHeads {
            red: reds.iter().map(|r| (r.test.to_string(), secs(r.since_ms))).collect(),
            green: green.into_iter().map(|(test, mark)| (test.to_string(), secs(mark.at_ms))).collect(),
        }
    }

    /// The old lander's last step, for a landing by `land enter`: the folder the registry names for the project moves to
    /// main. `Ok(false)`: it is not there yet. Its room hears of one that may not move, and of a main that could not be
    /// fetched for some minutes, once for each commit the folder stands at.
    fn follow(&self, name: &str, behind: &mut stand::Behind) -> Result<bool, String> {
        let home = self.fleet_home();
        let rows = words_of(&self.next_settings(), project::PROJECTS).map_err(|e| e.0)?;
        // No row, so no main is named for it (alone.rs).
        let Ok(named) = project::named(name, &rows) else { return Ok(true) };
        let root = self.facts(|facts| right::checkout(name, facts))?;
        let (kind, at, said, failed) = match shared_ff::follow(home, &root, &named.trunk, &named.url) {
            Ok(None) => return Ok(true),
            // A lock is some git at work there, and goes by itself: only one that stays is for a person.
            Ok(Some((_, line))) if line.contains("index.lock") && now() - *behind.failing_since_s.get_or_insert_with(now) < FOLDER_TOLD_AFTER_S => return Ok(false),
            Ok(Some((at, line))) => {
                if !line.contains("index.lock") {
                    behind.failing_since_s = None;
                }
                ("folder-behind", at, format!("the shared folder stays behind main: {line}. Clear that there; it then moves by itself."), None)
            }
            Err(why) => {
                if now() - *behind.failing_since_s.get_or_insert_with(now) < FOLDER_TOLD_AFTER_S {
                    return Err(why);
                }
                let said = format!("the shared folder could not be brought to main for some minutes: {why}. It is asked until it can.");
                ("folder-unfetched", shared_ff::stands_at(&root), said, Some(why))
            }
        };
        let key = format!("{kind}/{name}/{at}");
        if behind.told != key {
            let lead = land_told(home, &fabhome::beside(home), &root).map_or_else(String::new, |seat| format!("@{seat} "));
            self.tell_room(&root, &format!("{lead}fleet land, {name}: {said}"), &key)?;
            behind.told = key;
        }
        failed.map_or(Ok(false), Err)
    }

    fn family(&self, seat: &str, call: &Call<'_>, caller: &Value) -> Option<String> {
        self.rights(call, caller, |_, facts| right::family_of(desk::seat_of(seat), facts))
    }

    /// The word of another family on a change that may not enter without it.
    pub(super) fn next_read(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> CliAnswer {
        if asks_help(rest) {
            return CliAnswer::out(0, format!("{}{}", words::READ, words::READ_HOW).split('\n').map(String::from).collect());
        }
        let named = rest.iter().any(|w| w == "--repo");
        let Ok((folder, rest)) = folder(&rest.iter().collect::<Vec<_>>(), call) else { return CliAnswer::refuse(2, words::READ.into()) };
        let [tip, said @ ..] = rest.as_slice() else { return CliAnswer::refuse(2, words::READ.into()) };
        let folder = if named { folder } else { self.folder_of(folder, tip) };
        let not_live = said.iter().any(|w| *w == "--not-live");
        let said: Vec<&String> = said.iter().copied().filter(|w| *w != "--not-live").collect();
        let (area, said) = match said.as_slice() {
            [flag, area, said @ ..] if *flag == "--area" => (Some(*area), said),
            said => (None, said),
        };
        let (cured, said) = match said {
            [flag, cure, why @ ..] if *flag == "--fix" && area.is_none() => (Some((*cure).to_owned()), why),
            said => (None, said),
        };
        let (not_mine, said) = match said {
            [flag, why @ ..] if *flag == "--not-mine" && area.is_none() => (true, why),
            said => (false, said),
        };
        let (retract, said) = match said {
            [flag, why @ ..] if *flag == "--retract" && area.is_none() => (true, why),
            said => (false, said),
        };
        let (no, hand_opt, claim_hand, said) = match said {
            [flag, hflag, seat, why @ ..] if *flag == "--no" && *hflag == "--hand" && area.is_none() => (true, Some(*seat), false, why),
            [hflag, seat, flag, why @ ..] if *hflag == "--hand" && *flag == "--no" && area.is_none() => (true, Some(*seat), false, why),
            [flag, why @ ..] if *flag == "--no" && area.is_none() => (true, None, false, why),
            [flag] if *flag == "--hand" && area.is_none() => (false, None, true, &[][..]),
            _ => (false, None, false, said),
        };
        if tip.starts_with("--")
            || not_live && !no
            || cured.is_some() && (no || claim_hand || not_mine || retract)
            || not_mine && (no || claim_hand || retract)
            || retract && (no || claim_hand || not_mine)
            || hand_opt.is_some_and(|s| s.is_empty() || s.starts_with('-') || s.chars().any(char::is_whitespace))
            || area.into_iter().chain(said.iter().copied()).any(|w| w.starts_with("--"))
        {
            return CliAnswer::refuse(2, words::READ.into());
        }
        let why = said.iter().map(|w| w.as_str()).collect::<Vec<_>>().join(" ");
        if no && !why.chars().any(char::is_alphanumeric) {
            return CliAnswer::refuse(2, "fleet land read: --no needs WHY in words".into());
        }
        if not_mine && !why.chars().any(char::is_alphanumeric) {
            return CliAnswer::refuse(2, "fleet land read: --not-mine needs WHY in words".into());
        }
        if retract && !why.chars().any(char::is_alphanumeric) {
            return CliAnswer::refuse(2, "fleet land read: --retract needs WHY in words".into());
        }
        if matches!(why.trim(), "WORDS" | "WHY") {
            return CliAnswer::refuse(2, format!("fleet land read: {} stands for your own words. Next: the same line, with FILE:LINE and what you saw there in its place", why.trim()));
        }
        if let Some(cure) = &cured {
            if !why.chars().any(char::is_alphanumeric) || cure.starts_with('-') || cure.chars().any(char::is_whitespace) {
                return CliAnswer::refuse(2, "fleet land read: --fix needs COMMIT and WHY in words. Next: fleet land read SHA --fix COMMIT WHY...".into());
            }
            let asks = || {
                let (_, project) = self.next_project(To::Read(Readers::Fleet), &folder, call, caller)?;
                let by = call.caller_text("name").unwrap_or("");
                // `why` is one already-joined string whose words held no `--` (refused above), so it goes as the
                // reason's one word, as it always has.
                self.unread_fix(&project.name, by, tip, cure, &[why.as_str()], call)
            };
            return answer("read", asks());
        }
        let by = call.caller_text("name").unwrap_or("");
        let read = || {
            let to = if area.is_some() { To::Land } else { To::Read(Readers::Fleet) };
            let (entry, project) = self.next_project(to, &folder, call, caller)?;
            let post = |flag: &str, what: &str, lines: &mut Vec<String>| {
                let row = format!("fleet land read {flag}, {}: {}", project.name, lines.join(" "));
                lines.push(match self.tell_read(&entry.lane, &row) {
                    Ok(room) => format!("said in {room}"),
                    Err(why) => format!("the {what} holds, but no room was told: {why}"),
                });
            };
            if claim_hand {
                let (done, mut lines) = match self.handed(&project, call, || Asks::Hand { project: project.name.clone(), tip: (*tip).clone(), by: by.to_owned() }) {
                    Some(answered) => answered?,
                    None => {
                        let (lines, held) = self.desk.hand(&project, tip, by, &Clock)?;
                        (held, lines)
                    }
                };
                if done {
                    post("--hand", "hand", &mut lines);
                }
                return Ok((done, lines));
            }
            if no {
                let hand = hand_opt.map(|s| s.to_owned());
                let (done, mut lines) = match self.handed(&project, call, || Asks::No { project: project.name.clone(), tip: (*tip).clone(), by: by.to_owned(), why: why.clone(), hand: hand.clone() }) {
                    Some(answered) => answered?,
                    None => {
                        let (lines, held) = self.desk.no(&project, tip, by, &why, hand.as_deref(), &|seat| self.family(seat, call, caller), &Clock)?;
                        (held, lines)
                    }
                };
                if not_live {
                    let ask = fleetd_release::release_follow_rows::Ask { bad: Some(tip), actor: by, reason: why.as_str(), ..Default::default() };
                    return Ok(self.keep_off(&entry, &project, tip, &ask, done, lines));
                }
                if done {
                    post("--no", "no", &mut lines);
                    if let Some(room) = lines.last().and_then(|l| l.strip_prefix("said in ")) {
                        let _ = self.close_reads(room, by, tip);
                    }
                }
                return Ok((done, lines));
            }
            if not_mine {
                let (done, mut lines) = match self.handed(&project, call, || Asks::NotMine { project: project.name.clone(), tip: (*tip).clone(), by: by.to_owned(), why: why.clone() }) {
                    Some(answered) => answered?,
                    None => {
                        let (lines, held) = self.desk.not_mine(&project, tip, by, &why, &|seat| self.family(seat, call, caller), &Clock)?;
                        (held, lines)
                    }
                };
                if done {
                    post("--not-mine", "not-mine", &mut lines);
                    if let Some(room) = lines.last().and_then(|l| l.strip_prefix("said in ")) {
                        let _ = self.close_reads(room, by, tip);
                    }
                }
                return Ok((done, lines));
            }
            if retract {
                let (done, mut lines) = match self.handed(&project, call, || Asks::Retract { project: project.name.clone(), tip: (*tip).clone(), by: by.to_owned(), why: why.clone() }) {
                    Some(answered) => answered?,
                    None => {
                        let (lines, held) = self.desk.retract(&project, tip, by, &why, &|seat| self.family(seat, call, caller), &Clock)?;
                        (held, lines)
                    }
                };
                if done {
                    post("--retract", "retract", &mut lines);
                    if let Some(room) = lines.last().and_then(|l| l.strip_prefix("said in ")) {
                        let _ = self.close_reads(room, by, tip);
                    }
                }
                return Ok((done, lines));
            }
            let file = fleetd_land::unread::names_file(&said.iter().map(|w| w.as_str()).collect::<Vec<&str>>().join(" "));
            let why = why.chars().any(char::is_alphanumeric).then_some(why);
            let opened = match area {
                None => self.room(&entry.lane).ok().map(|room| Said { room, file }),
                Some(_) => None,
            };
            let (done, mut lines) = match self.handed(&project, call, || match area {
                Some(area) => Asks::Reread { project: project.name.clone(), area: area.clone(), commit: (*tip).clone(), by: by.to_owned() },
                None => Asks::Read { project: project.name.clone(), tip: (*tip).clone(), by: by.to_owned(), said: opened.clone(), why: why.clone() },
            }) {
                Some(answered) => answered?,
                None if area.is_some() => return Err(Fault(format!("no process stands for {}, and only one keeps the readings of its areas", project.name))),
                None => {
                    let (mut lines, on_main) = self.desk.read(&project, tip, by, &|seat| self.family(seat, call, caller), &Clock, (opened, why))?;
                    if !on_main {
                        lines.push("next: where it was refused for this, its author enters it again".into());
                    }
                    (true, lines)
                }
            };
            if done {
                let said: Vec<&str> = said.iter().map(|w| w.as_str()).collect();
                let row = format!("fleet land read, {}: {}. {}", project.name, lines.join(" "), said.join(" "));
                let room = self.room(&entry.lane).map_err(|why| why.to_owned());
                let told: Result<String, String> = match &room {
                    Err(why) => Err(why.clone()),
                    Ok(room) if file && area.is_some() => self.tell_read(&entry.lane, row.trim_end()).map(|_| room.clone()),
                    Ok(room) => Ok(room.clone()),
                };
                if let Ok(room) = &told {
                    let _ = self.close_reads(room, by, tip);
                }
                lines.push(match told {
                    Err(why) => format!("the read counts, but no room was told: {why}"),
                    Ok(room) if file && area.is_some() => format!("said in {room}"),
                    Ok(room) => format!("recorded in the landing log; the read asks of {tip} in {room} closed"),
                });
                if area.is_none() && !file {
                    lines.push(words::READ_BARE.into());
                }
            }
            Ok((done, lines))
        };
        answer("read", read())
    }

    /// The reader's `--not-live`, after its no: no version that holds `tip` goes live, and the change's author is told in the room.
    /// It stands whatever the no came to: an unflagged change that is on main already takes no no. -> whether it holds, and what to say.
    fn keep_off(&self, entry: &right::Entry, project: &Project, tip: &str, ask: &fleetd_release::release_follow_rows::Ask<'_>, done: bool, mut lines: Vec<String>) -> (bool, Vec<String>) {
        let held = self.holds.as_ref().ok_or_else(|| "this front follows no releases".to_owned()).and_then(|holds| holds(ask));
        let row = match &held {
            Ok(stands) => format!("no version with {tip} goes live, by {}. It ends with its cure (once that is on main: fleet land unread fix {tip} COMMIT WHY), with {tip} taken out of main, or at that time", stands.as_deref().unwrap_or(ask.actor)),
            Err(no) => format!("NOT HELD, a version with {tip} can go live: {no}. Next: fleetd tick release follow not-without {tip} --actor {} --reason WHY", ask.actor),
        };
        let author = stand::with_lifecycle(&desk::log_of(self.fleet_home(), &project.name), false, |rows| rows.iter().rev().find_map(|e| match &e.event {
            log::Event::Asked(c) if c.tip.as_str().starts_with(tip) => Some(c.author.clone()),
            log::Event::Landed(l) if l.place.commit.as_str().starts_with(tip) => Some(l.author.clone()),
            _ => None,
        })).ok().flatten(); // fail-open-allow: the row stands and is said in the room, only without the author's name
        let to = author.map(|a| format!("@{} ", desk::seat_of(&a))).unwrap_or_default();
        lines.push(row);
        let told = self.tell_read(&entry.lane, &format!("[ACT] {to}fleet land read --no --not-live, {}: {}", project.name, lines.join(" ")));
        if done {
            if let Ok(room) = &told {
                let _ = self.close_reads(room, ask.actor, tip);
            }
        }
        lines.push(match told {
            Ok(room) => format!("said in {room}"),
            Err(why) => format!("no room was told: {why}"),
        });
        (held.is_ok(), lines)
    }

    /// Reading after the landing. It opens no landing, so whoever may read the project may do it.
    pub(super) fn next_unread(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> CliAnswer {
        if asks_help(rest) {
            return CliAnswer::out(0, stand::UNREAD.split('\n').map(String::from).collect());
        }
        let named = rest.iter().any(|w| w == "--repo");
        let Ok((folder, rest)) = folder(&rest.iter().collect::<Vec<_>>(), call) else { return CliAnswer::refuse(2, stand::UNREAD.into()) };
        let words: Vec<&str> = rest.iter().map(|w| w.as_str()).collect();
        let folder = match words.as_slice() {
            ["found" | "fix", tip, ..] if !named => self.folder_of(folder, tip),
            _ => folder,
        };
        if let Some(target_rev) = parse_in_flag(&words) {
            let target_rev = match target_rev {
                Ok(rev) => rev,
                Err(()) => return CliAnswer::refuse(2, stand::UNREAD.into()),
            };
            let asks = || {
                let (entry, project) = self.next_project(To::Read(Readers::Fleet), &folder, call, caller)?;
                self.unread_in(&entry, &project, &target_rev, call, caller)
            };
            return answer("unread", asks());
        }
        let asks = || {
            let (entry, project) = self.next_project(To::Read(Readers::Fleet), &folder, call, caller)?;
            let by = call.caller_text("name").unwrap_or("");
            let post = |lines: &mut Vec<String>| match self.room(&entry.lane) {
                Ok(room) => match self.tell_read(&entry.lane, &format!("fleet land unread {}: {}", words.join(" "), lines.join(" "))) {
                    Ok(_) => lines.push(format!("said in {room}")),
                    Err(why) => lines.push(format!("the row stands, but no room was told: {why}")),
                },
                Err(why) => lines.push(format!("the row stands, and no room is named for {} to be told: {why}", project.name)),
            };
            match words.as_slice() {
                ["fix", change, commit, why @ ..] => {
                    let (done, mut lines) = self.unread_fix(&project.name, by, change, commit, why, call)?;
                    if done {
                        post(&mut lines);
                    }
                    Ok((done, lines))
                }
                _ => {
                    let seal = self.seal.as_ref().ok_or_else(|| Fault("this front holds no key to sign an order with".into()))?;
                    let (done, mut lines) = stand::unread_signed(self.fleet_home(), &project.name, by, &words, &**seal, waits(call))?;
                    // `found CHANGE WHY...` and `clean CHANGE WHY...` write a ReadAfter row; the rest read.
                    if done && matches!(words.as_slice(), ["found", _, _, ..] | ["clean", _, _, ..]) {
                        post(&mut lines);
                    }
                    Ok((done, lines))
                }
            }
        };
        answer("unread", asks())
    }

    fn unread_fix(&self, project: &str, by: &str, change: &str, cure: &str, why: &[&str], call: &Call<'_>) -> Result<(bool, Vec<String>), Fault> {
        let seal = self.seal.as_ref().ok_or_else(|| Fault("this front holds no key to sign an order with".into()))?;
        let words = ["fix", change, cure].into_iter().chain(why.iter().copied()).collect::<Vec<_>>();
        let (done, mut lines) = stand::unread_signed(self.fleet_home(), project, by, &words, &**seal, waits(call))?;
        if done {
            if let Some(holds) = &self.holds {
                match holds(&fleetd_release::release_follow_rows::Ask { bad: Some(change), cure: Some(cure), actor: by, ..Default::default() }) {
                    Ok(stands) => lines.extend(stands.map(|s| format!("versions with this cure may go live again: {s}"))),
                    Err(why) => lines.push(format!("where a row keeps {change} from going live, it does not know this cure: {why}. Next: fleetd tick release follow not-without {change} --cure {cure} --actor {by} --reason WHY")),
                }
            }
        }
        Ok((done, lines))
    }

    /// `fleet land unread --in SHA`: which flagged unread landings in `project`'s landing log are ancestors of `rev`
    /// (and not undone in `rev`) that nobody of another family has read yet. Exit 0 when none, exit 1 when any exist.
    fn unread_in(&self, entry: &right::Entry, project: &Project, rev: &str, call: &Call<'_>, caller: &Value) -> Result<(bool, Vec<String>), Fault> {
        let store = desk::store_of(self.fleet_home(), &project.name);
        let candidates = [store.as_path(), entry.lane.as_path(), entry.root.as_path()];
        let (repo, target_oid) = candidates
            .into_iter()
            .filter(|p| p.exists())
            .find_map(|dir| {
                let ran = git::run(dir, &["rev-parse", "--verify", &format!("{rev}^{{commit}}")], GIT_BOUND, &[]);
                if !ran.ok() {
                    return None;
                }
                Oid::try_from(ran.out.trim().to_owned()).ok().map(|oid| (dir.to_path_buf(), oid))
            })
            .ok_or_else(|| Fault(format!("{rev:?} is not a commit in {}", project.name)))?;
        let log_path = desk::log_of(self.fleet_home(), &project.name);
        let ancestors = |need: &[&Oid]| -> Result<std::collections::HashSet<Oid>, Fault> {
            unread_ancestors(&repo, &project.name, &target_oid, need)
        };
        let family_of = |seat: &str| self.family(seat, call, caller);
        let found = fleetd_land::unread::flagged_in_log(&log_path, &ancestors, &family_of, project)?;
        if found.is_empty() {
            let owed = stand::first_rank_unread(self.fleet_home(), &project.name)?;
            let head = format!("no unread flagged changes in {}", &target_oid.as_str()[..12]);
            let said = match owed {
                Some((n, whole)) => format!("{head}; first rank unread besides: {n} (fleet land unread), {whole}"),
                None => head,
            };
            return Ok((true, vec![said]));
        }
        let lines = found
            .into_iter()
            .map(|f| {
                let dangers: Vec<String> = f
                    .dangers
                    .iter()
                    .map(|d| match f.danger_where.get(d).map(String::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                        Some(at) => format!("{}: {at}", d.name()),
                        None => d.name().to_owned(),
                    })
                    .collect();
                let summary = if f.paths.is_empty() { String::new() } else { format!(" ({})", f.paths.join(", ")) };
                format!("{} {} by {} [{}]{summary}", &f.commit.as_str()[..12], f.change.0, f.author, dangers.join(", "))
            })
            .collect();
        Ok((false, lines))
    }

    /// Out of main at once, on a word. A project that is turned off may still have a change to take out.
    pub(super) fn next_undo(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> CliAnswer {
        if asks_help(rest) {
            return CliAnswer::out(0, words::UNDO.split('\n').map(String::from).collect());
        }
        // `--repo` is an option only before a lone `--`.
        let (options, text) = rest.split_at(rest.iter().position(|w| w == "--").unwrap_or(rest.len()));
        let Ok((folder, mut said)) = folder(&options.iter().collect::<Vec<_>>(), call) else { return CliAnswer::refuse(2, words::UNDO.into()) };
        let withdraw = said.iter().any(|w| *w == "--withdraw");
        said.retain(|w| *w != "--withdraw");
        said.extend(text);
        let Some((said, preview, read_first)) = stand::plain_undo(&said.iter().map(|w| w.as_str()).collect::<Vec<_>>()) else { return CliAnswer::refuse(2, words::UNDO.into()) };
        let [name, why @ ..] = said.as_slice() else { return CliAnswer::refuse(2, words::UNDO.into()) };
        let why = why.join(" ");
        if withdraw && !preview && !read_first && why.is_empty() && !name.starts_with('-') {
            let ask = || {
                let (entry, project) = self.next_project(To::Land, &folder, call, caller)?;
                if entry.handed_row.is_some() {
                    return Err(Fault(format!(
                        "a handed-off row grants landing only its own lane in {}, not withdrawing an undo of {name}. Next: ask a member of {} to run fleet land undo --withdraw {name}",
                        project.name, project.name
                    )));
                }
                let by = Named::try_from(call.caller_text("name").unwrap_or("").to_owned()).map_err(Fault)?;
                if let Some(said) = self.handed(&project, call, || Asks::Withdraw { project: project.name.clone(), name: (*name).to_owned(), by: by.as_str().to_owned() }) {
                    return said;
                }
                Ok((true, vec![self.desk.withdraw(&project, name, by.as_str(), &Clock)?]))
            };
            return answer("undo", ask());
        }
        if withdraw || (preview && read_first) || (!preview && why.trim().is_empty()) || name.starts_with('-') {
            return CliAnswer::refuse(2, words::UNDO.into());
        }
        if preview {
            let look = || {
                let (_, project) = self.next_project(To::Read(Readers::Fleet), &folder, call, caller)?;
                Ok((true, stand::preview(self.fleet_home(), &project, name)?))
            };
            return answer("undo", look());
        }
        let asked_at = Clock.now_ms();
        let undo = || {
            let is_owner = fleetd_store::caller_is_owner(call);
            let (entry, project, asker) = if is_owner {
                self.next_project(To::OwnerUndo, &folder, call, caller).map(|(entry, project)| (entry, project, false))?
            } else {
                self.land_or_ask(&folder, call, caller)?
            };
            if entry.handed_row.is_some() {
                return Err(Fault(format!(
                    "a handed-off row grants landing only its own lane in {}, not undoing {name}. Next: ask a member of {} to run fleet land undo {name} WHY",
                    project.name, project.name
                )));
            }
            self.main_is_free(&project.name)?;
            let _leaves = alone::Leaves(&self.desk, &project);
            let by = Named::try_from(call.caller_text("name").unwrap_or("").to_owned()).map_err(Fault)?;
            let ask = || Asks::undo(desk::Undo { project: project.name.clone(), name: (*name).to_owned(), by: by.as_str().to_owned(), why: why.clone(), owner: is_owner, asker }, read_first);
            let (wait, taken) = if is_owner || read_first { (waits(call), None) } else { (waits(call).min(UNDO_WAIT), Some(words::say_undo_taken(name))) };
            if let Some(said) = self.handed_wait(&project, ask, wait, taken) {
                return said;
            }
            // What was judged is what goes out: its commit, and not what has the name by then.
            let own = if asker { Some(self.desk.asked_by(&project, name, by.as_str(), &Clock)?) } else { None };
            let because = Because::Word { by: by.as_str().to_owned(), why };
            let (change, undone, with) = self.desk.undo_read_first(&project, own.as_deref().unwrap_or(name), &because, read_first, &*self.parts_in(&project, &entry.root), &Clock)?;
            let mut said = words::say_undo(&project, &change, &undone, &with, Clock.now_ms().saturating_sub(asked_at), &self.job_words(&project));
            if let Entered::Landed(out) = &undone {
                said.1.extend(self.desk.brought_back(&project, &out.place.commit)?);
                if self.desk.undo_held_read_first(&project, &out.place.commit)? {
                    said.1.push(words::UNDO_READ_FIRST.into());
                }
            }
            Ok(said)
        };
        answer("undo", undo())
    }

    /// Says that a refused change on `LANE` is given up so nobody is rung about it any more.
    pub(super) fn next_giveup(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> CliAnswer {
        if asks_help(rest) {
            return CliAnswer::out(0, words::GIVEUP.split('\n').map(String::from).collect());
        }
        let (options, text) = rest.split_at(rest.iter().position(|w| w == "--").unwrap_or(rest.len()));
        let Ok((folder, mut said)) = folder(&options.iter().collect::<Vec<_>>(), call) else {
            return CliAnswer::refuse(2, words::GIVEUP.into());
        };
        said.extend(text);
        let Some((said, _)) = stand::plain(&said.iter().map(|w| w.as_str()).collect::<Vec<_>>(), None) else {
            return CliAnswer::refuse(2, words::GIVEUP.into());
        };
        let [lane, why @ ..] = said.as_slice() else {
            return CliAnswer::refuse(2, words::GIVEUP.into());
        };
        let why = why.join(" ");
        if lane.starts_with('-') || !why.chars().any(char::is_alphanumeric) {
            return CliAnswer::refuse(2, words::GIVEUP.into());
        }
        let ask = || {
            let is_owner = fleetd_store::caller_is_owner(call);
            let (entry, project) = self.next_project(if is_owner { To::OwnerUndo } else { To::Land }, &folder, call, caller)?;
            let by = Named::try_from(call.caller_text("name").unwrap_or("").to_owned()).map_err(Fault)?;
            let is_lead = is_owner || leads(self.fleet_home(), self.fab_home(), &entry.root, by.as_str());
            if let Some(said) = self.handed(&project, call, || Asks::GiveUp {
                project: project.name.clone(),
                lane: (*lane).to_owned(),
                by: by.as_str().to_owned(),
                why: why.clone(),
                is_lead,
            }) {
                return said;
            }
            Ok((true, vec![self.desk.giveup(&project, lane, by.as_str(), is_lead, &why, &Clock)?]))
        };
        answer("giveup", ask())
    }

    /// Ends the pause between full rounds behind main (`apart_ms`) now and says which head the round will begin on.
    pub(super) fn next_round(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> CliAnswer {
        if asks_help(rest) {
            return CliAnswer::out(0, words::ROUND.split('\n').map(String::from).collect());
        }
        let Ok((folder, said)) = folder(&rest.iter().collect::<Vec<_>>(), call) else {
            return CliAnswer::refuse(2, words::ROUND.into());
        };
        if !said.is_empty() {
            return CliAnswer::refuse(2, words::ROUND.into());
        }
        let ask = || {
            let (_, project) = self.next_project(To::Land, &folder, call, caller)?;
            if project.tests_behind == TestsBehind::Own {
                return Err(Fault(format!("{} runs its own tests behind main ({})", project.name, fleetd_land::behind::OWN)));
            }
            let by = call.caller_text("name").unwrap_or("").to_owned();
            let ask = || Asks::Round { project: project.name.clone(), by };
            self.handed(&project, call, ask).unwrap_or_else(|| Err(Fault(format!("no engine stands for {}, and only one runs rounds behind main", project.name))))
        };
        answer("round", ask())
    }

    /// Whether HEAD, or the commit named, builds on main as it is now. Nothing lands.
    pub(super) fn next_try(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> CliAnswer {
        if asks_help(rest) {
            return CliAnswer::out(0, words::TRY.split('\n').map(String::from).collect());
        }
        let commit = match folder(&rest.iter().collect::<Vec<_>>(), call).as_ref().map(|(at, said)| (at.clone(), said.as_slice())) {
            Ok((at, [])) => (at, "HEAD".to_owned()),
            Ok((at, [sha])) if !sha.starts_with('-') => (at, (*sha).clone()),
            _ => return CliAnswer::refuse(2, words::TRY.into()),
        };
        let ask = || {
            let (entry, project) = self.next_project(To::Land, &commit.0, call, caller)?;
            let seen = git::run(&entry.lane, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{}^{{commit}}", commit.1)], GIT_BOUND, &[]);
            let tip = Oid::try_from(seen.out.trim().to_owned()).map_err(|_| Fault(format!("{} is no commit of {}", commit.1, entry.lane.display())))?;
            let by = call.caller_text("name").unwrap_or("").to_owned();
            let ask = || Asks::Try { project: project.name.clone(), tip, from: entry.lane.clone(), by };
            let (_, lines) = self.handed(&project, call, ask).unwrap_or_else(|| Err(Fault(format!("no engine stands for {}, and only one has warm rooms", project.name))))?;
            Ok((lines.first().is_some_and(|l| words::read_tried(l).builds == Some(true)), lines))
        };
        answer("try", ask())
    }

    /// Reads only, so any caller may ask of any project.
    pub(super) fn next_heads(&self, rest: &[String], call: &Call<'_>) -> CliAnswer {
        if asks_help(rest) {
            return CliAnswer::out(0, heads::USAGE.split('\n').map(String::from).collect());
        }
        let whole = rest.iter().any(|w| w == "--whole-green");
        let mut rest: Vec<String> = rest.iter().filter(|w| w.as_str() != "--whole-green").cloned().collect();
        let at = match rest.iter().position(|w| w == "--at") {
            None => None,
            Some(n) if n + 1 < rest.len() && !whole => {
                let named = rest.drain(n..n + 2).nth(1).unwrap_or_default();
                match (named.as_str(), Oid::try_from(named.clone())) {
                    ("newest", _) => Some(None),
                    (_, Ok(commit)) => Some(Some(commit)),
                    _ => return CliAnswer::refuse(2, format!("fleet land heads --at: {named:?} is no full commit id. Next: git rev-parse it, or ask --at newest")),
                }
            }
            Some(_) => return CliAnswer::refuse(2, heads::USAGE.into()),
        };
        let home = self.fleet_home();
        // Only a project name (including the checkout's) can select a kept engine. A log
        // supplied by path must never borrow a project's checks from its file name.
        let project = |name: &str| {
            if (whole || at.is_some()) && super::keeper::keeps(home, name) {
                let kept = stand::kept_in(home, self.fab_home(), name)?;
                return Ok((desk::log_of(home, name), Some(kept.project)));
            }
            let dir = home.join(desk::DIR);
            let from = if rest.is_empty() { heads::of(&dir, name) } else { heads::of_named(&dir, name)? };
            Ok((from, None))
        };
        let source = match rest.as_slice() {
            [log] if log.contains('/') => Ok((PathBuf::from(log), None)),
            [name] => project(name),
            [] => match cwd(call).map(|dir| fleetd_infra::routeread::project_of(dir, &home.join("_global/registry.json"))) {
                Some(Ok(Some(name))) => project(&name),
                Some(Err(e)) => Err(Fault(format!("{e}. Next: name the project"))),
                _ => Err(Fault("this folder is no git checkout of a registered project (a folder of checkouts, registered or not, has no landing log). Next: go into one of its checkouts, or name the project".into())),
            },
            _ => return CliAnswer::refuse(2, heads::USAGE.into()),
        };
        if let Some(commit) = at {
            // One line of JSON whatever the answer is, so that a script never takes words for one.
            let one = match source {
                Ok((log, Some(project))) => heads::at_project(&log, &desk::store_of(home, &project.name), &project, commit.as_ref(), Clock.now_ms()),
                Ok((from, None)) => heads::at(&from, commit.as_ref(), Clock.now_ms()),
                Err(why) => One::not(rest.first().map_or("", String::as_str), commit.as_ref().map_or("", Oid::as_str), State::UnknownProject, why.0, Clock.now_ms()),
            };
            return match serde_json::to_string(&one) {
                Ok(line) => CliAnswer::out(one.state.exit_code(), vec![line]),
                Err(e) => CliAnswer::refuse(4, format!("fleet land heads --at: {e}")),
            };
        }
        if whole {
            // One word for scripts: the full sha of the newest head that has every answer and none red, and exit 1 when none has.
            let green = source.and_then(|(from, project)| {
                let oid = match project {
                    Some(project) => heads::whole_green_project(&from, &project)?,
                    None if from.extension().is_some_and(|x| x == "json") => heads::whole_green(&from)?,
                    None => return Err(Fault(format!("no settings of the landing system at {}", from.display()))),
                };
                Ok((from, oid))
            });
            return match green {
                Ok((_, Some(oid))) => CliAnswer::out(0, vec![oid.to_string()]),
                Ok((from, None)) => CliAnswer::refuse(1, format!("no head of {} has every listed test answered and none red", from.display())),
                Err(why) => CliAnswer::refuse(words::exit_code(&why.0), format!("fleet land heads: {}", why.0)),
            };
        }
        answer("heads", source.and_then(|(log, _)| page(&self.next_settings(), &log)).map(|lines| (true, lines)))
    }

    fn fab_client(&self) -> Result<PathBuf, Fault> {
        self.fab.clone().or_else(crate::land::shared::release_fab).ok_or_else(|| Fault("this process cannot name its own release, so no job can be sent".into()))
    }
}

/// What became of a tip that was handed in for its author.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandedIn {
    /// Whether it is on main, and the lines its author would read.
    Answered(bool, Vec<String>),
    /// The order may stand and has no answer.
    Sent(String),
    /// Nothing was ordered, for a reason that is the author's to change.
    Not(String),
}

/// How long a dry run's check may take, its wait for a node with it.
const DRY_WALL_MS: u64 = 1_800_000;

/// What an engine's landed answer ends with: where a red is heard, and the undo by hand, as the answer without an engine names it.
fn behind_line(project: &Project, landed: bool, room: Option<String>, name: Option<&str>) -> Option<String> {
    let heard = room.map(|room| format!("its tests run behind it; if one turns red you hear it in {room}"));
    let undo = name.map(|name| format!("To undo it: fleet land undo {name} WHY"));
    let said: Vec<String> = heard.into_iter().chain(undo).collect();
    (landed && project.tests_behind == TestsBehind::Engine && !said.is_empty()).then(|| said.join(". "))
}

/// The first line of the cure that somebody left beside the log for this refused tip. It is read at each answer, for it comes
/// after the refusal, and nothing here writes it. A file that is not there or does not read adds nothing.
fn cure_line(home: &Path, project: &str, tip: &Oid) -> Option<String> {
    let at = desk::log_of(home, project).with_extension("cures").join(format!("{tip}.txt"));
    // Open with O_NOFOLLOW | O_NONBLOCK so a symlink cannot read an arbitrary file and a pipe or device cannot hold the answer back.
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let file = fleetd_infra::fs::open_no_follow(&at, &mut opts, true).ok()?; // fail-open-allow: no cure is today's answer
    if !file.metadata().ok().is_some_and(|m| m.is_file()) {
        return None;
    }
    let mut head = Vec::new();
    file.take(4096).read_to_end(&mut head).ok()?; // fail-open-allow: as above
    let raw: String = String::from_utf8_lossy(head.split(|b| *b == b'\n').next()?)
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .collect();
    let line: String = raw.trim().chars().take(400).collect();
    (!line.is_empty()).then(|| format!("cure: {line}"))
}

fn check_word(check: &Check) -> &'static str {
    match check {
        Check::Secrets => "secrets",
        Check::Types(_) => "types",
        Check::Lints => "lints",
        Check::Test(_) => "test",
    }
}

fn done((done, lines): (bool, Vec<String>)) -> (i32, Vec<String>) {
    (i32::from(!done), lines)
}

fn answer(word: &str, got: Result<(bool, Vec<String>), Fault>) -> CliAnswer {
    answer_rc(word, got.map(done))
}

fn answer_rc(word: &str, got: Result<(i32, Vec<String>), Fault>) -> CliAnswer {
    match got {
        Ok((rc, lines)) => CliAnswer::out(rc, lines),
        Err(why) => CliAnswer::refuse(words::exit_code(&why.0), format!("fleet land {word}: {}", why.0)),
    }
}

/// How long an answer is waited for: it must still reach the one who asks.
fn waits(call: &Call<'_>) -> Duration {
    call.left().saturating_sub(Duration::from_secs(2))
}

const UNDO_WAIT: Duration = Duration::from_secs(8);

fn cwd<'a>(call: &Call<'a>) -> Option<&'a Path> {
    call.request.get("cwd").and_then(Value::as_str).map(Path::new).filter(|c| c.is_absolute())
}

fn enter_usage() -> String {
    let mut lines = words::USAGE.split('\n');
    let first = lines.next().unwrap_or(words::USAGE);
    let rest: Vec<&str> = lines.collect();
    let head = first.replacen("[--dry]", "[--dry] [--because TEXT]", 1);
    if rest.is_empty() {
        head
    } else {
        format!("{head}\n{} --because TEXT gives a reason in words when a lane's named task row is already closed, or takes a change that is not read first past a no that it was refused for (not where the project names a reader for you). --reader SEAT names the ONE seat asked to read a change that waits --read-first while it can answer now; with its reviews off, walled or at rest another is asked, and the answer says who. Without it the door asks by the pair rule.", rest.join("\n"))
    }
}

struct Words {
    dry: bool,
    read_first: bool,
    /// What `--reader SEAT` named beside `--read-first`: the ONE seat the door asks to read the change.
    reader: Option<String>,
    folder: PathBuf,
    because: Option<String>,
    message: Option<PathBuf>,
    /// The commit its author tested.
    tested: String,
    request: Option<u64>,
}

fn parse_enter_args(rest: &[String], call: &Call<'_>) -> Result<Words, ()> {
    let here = cwd(call).ok_or(())?;
    let (mut dry, mut read_first, mut repo, mut because, mut message, mut tested) = (false, false, None::<PathBuf>, None::<String>, None::<PathBuf>, None::<String>);
    let mut reader = None::<String>;
    let mut request = None::<u64>;
    let number = |w: &str| w.trim_start_matches('#').parse::<u64>().ok().filter(|n| *n > 0).ok_or(());
    let sha = |w: &str| (7..=40).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_hexdigit());
    let mut i = 0;
    while i < rest.len() {
        let w = rest[i].as_str();
        if w == "--dry" {
            dry = true;
        } else if w == "--read-first" {
            read_first = true;
        } else if w == "--reader" {
            if reader.is_some() { return Err(()); }
            let seat = rest.get(i + 1).ok_or(())?;
            if seat.trim().is_empty() { return Err(()); }
            reader = Some(seat.trim().to_owned());
            i += 1;
        } else if let Some(seat) = w.strip_prefix("--reader=") {
            if reader.is_some() || seat.trim().is_empty() { return Err(()); }
            reader = Some(seat.trim().to_owned());
        } else if w == "--repo" {
            if repo.is_some() { return Err(()); }
            let dir = rest.get(i + 1).ok_or(())?;
            repo = Some(here.join(dir));
            i += 1;
        } else if let Some(dir) = w.strip_prefix("--repo=") {
            if repo.is_some() || dir.is_empty() { return Err(()); }
            repo = Some(here.join(dir));
        } else if w == "--because" {
            if because.is_some() { return Err(()); }
            let val = rest.get(i + 1).ok_or(())?;
            because = Some(val.clone());
            i += 1;
        } else if let Some(val) = w.strip_prefix("--because=") {
            if because.is_some() { return Err(()); }
            because = Some(val.to_owned());
        } else if w == "--request" {
            if request.is_some() { return Err(()); }
            request = Some(number(rest.get(i + 1).ok_or(())?)?);
            i += 1;
        } else if let Some(n) = w.strip_prefix("--request=") {
            if request.is_some() { return Err(()); }
            request = Some(number(n)?);
        } else if w == "--message" {
            if message.is_some() { return Err(()); }
            message = Some(here.join(rest.get(i + 1).ok_or(())?));
            i += 1;
        } else if let Some(file) = w.strip_prefix("--message=") {
            if message.is_some() || file.is_empty() { return Err(()); }
            message = Some(here.join(file));
        } else if w.starts_with('-') || tested.is_some() || !sha(w) {
            return Err(());
        } else {
            tested = Some(w.to_owned());
        }
        i += 1;
    }
    Ok(Words { dry, read_first, reader, folder: repo.unwrap_or_else(|| here.to_owned()), because, message, tested: tested.unwrap_or_default(), request })
}

/// Parses `--in SHA` or `--in=SHA` from `fleet land unread` arguments. None when `--in` is absent.
fn parse_in_flag(words: &[&str]) -> Option<Result<String, ()>> {
    match words {
        ["--in", rev] if !rev.is_empty() && !rev.starts_with('-') => Some(Ok((*rev).to_owned())),
        [w] if w.starts_with("--in=") => {
            let rev = w.trim_start_matches("--in=");
            if !rev.is_empty() && !rev.starts_with('-') { Some(Ok(rev.to_owned())) } else { Some(Err(())) }
        }
        _ if words.iter().any(|w| *w == "--in" || w.starts_with("--in=")) => Some(Err(())),
        _ => None,
    }
}

/// Which commits in `need` are ancestors of `target_oid` in `repo`, checked per candidate through
/// `fleetd_infra::revlist_cache::is_ancestor` (`git merge-base --is-ancestor`, 0 B stdout) instead of
/// dumping the full history via `git rev-list <target_oid>` (~1.62 MiB/call on fleet).
fn unread_ancestors(repo: &Path, project_name: &str, target_oid: &Oid, need: &[&Oid]) -> Result<std::collections::HashSet<Oid>, Fault> {
    let mut found = std::collections::HashSet::new();
    for cand in need {
        if *cand == target_oid {
            found.insert(target_oid.clone());
            continue;
        }
        let is_anc = git::ancestor(repo, cand.as_str(), target_oid.as_str(), GIT_BOUND, &[]).map_err(|ran| Fault(format!(
            "git merge-base --is-ancestor {cand} {target_oid} failed in {project_name}: {}", ran.err.trim()
        )))?;
        if is_anc {
            found.insert((*cand).clone());
        }
    }
    Ok(found)
}

/// The folder asked about (--repo DIR, else the caller's own) and the words left. Err: no folder is named.
pub(super) fn folder<'a>(rest: &[&'a String], call: &Call<'_>) -> Result<(PathBuf, Vec<&'a String>), ()> {
    let here = cwd(call).ok_or(())?;
    match rest.iter().position(|w| *w == "--repo") {
        None => Ok((here.to_owned(), rest.to_vec())),
        Some(i) => {
            let dir = rest.get(i + 1).ok_or(())?;
            Ok((here.join(dir), [&rest[..i], &rest[i + 2..]].concat()))
        }
    }
}

/// The seat whose change a lane `helper-SEAT-task-N` carries, whoever enters it. Only when every commit of its own names
/// that seat: a commit of another may be the work of who enters, whose read must then not count.
fn helpers_seat(lane: &Path, branch: &str, place: &Place) -> Option<String> {
    let (seat, row) = fleetd_infra::taskid::first_try(branch).strip_prefix("lane/helper-")?.rsplit_once("-task-")?;
    if row.is_empty() || !row.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let said = git::run(lane, &["log", "--no-merges", "--format=%x01%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)", place.commit.as_str(), "--not", place.parent.as_str()], GIT_BOUND, &[]);
    let by: Vec<&str> = said.out.split('\u{1}').skip(1).map(str::trim).collect();
    (said.ok() && !by.is_empty() && by.iter().all(|s| s.eq_ignore_ascii_case(seat))).then(|| by[0].to_owned())
}

/// The folder's branch, its commit and tree with the commit of main it stands on, and what lies there uncommitted.
pub(super) fn folder_head(entry: &right::Entry) -> Result<(String, Place, Option<String>), Fault> {
    let branch = asked_there(entry, &["symbolic-ref", "--quiet", "--short", "HEAD"], "put the change on a branch: git switch -c NAME")?;
    let place = place_of(entry, "HEAD")?;
    let status = asked_there(entry, &["status", "--porcelain"], "read git status there")?;
    let new: Vec<&str> = status.lines().filter_map(|l| l.strip_prefix("?? ")).collect();
    let loose = (!status.is_empty()).then(|| {
        let never = if new.is_empty() { String::new() } else { format!("; never added to git: {}", new[..new.len().min(3)].join(", ")) };
        format!("{} changed or new files of {} are not committed and stay here{never}", status.lines().count(), entry.lane.display())
    });
    Ok((branch, place, loose))
}

fn asked_there(entry: &right::Entry, args: &[&str], next: &str) -> Result<String, Fault> {
    let ran = git::run(&entry.lane, args, GIT_BOUND, &[]);
    if ran.ok() { Ok(ran.out.trim().to_owned()) } else { Err(Fault(format!("{}: {}. Next: {next}", entry.lane.display(), ran.said(200)))) }
}

/// A commit of this folder, and where it left the main it goes to.
pub(super) fn place_of(entry: &right::Entry, commit: &str) -> Result<Place, Fault> {
    let main = format!("refs/remotes/{}/{}", entry.remote, entry.branch);
    let seen = asked_there(entry, &["rev-parse", &format!("{commit}^{{commit}}"), &format!("{commit}^{{tree}}")], "commit the change")?;
    let base = asked_there(entry, &["merge-base", commit, &main], &format!("git fetch {}, and start the change from {}", entry.remote, entry.branch))?;
    let (tip, tree) = seen.split_once('\n').unwrap_or_default();
    let oid = |s: &str| Oid::try_from(s.to_owned()).map_err(Fault);
    Ok(Place { commit: oid(tip)?, tree: oid(tree)?, parent: oid(&base)? })
}

/// The kept jobs that the stop word called off; None while no stop was asked. Of the process, which serves one project. A
/// restart never sets it, and its jobs stay for the next process.
static STOP: Mutex<Option<BTreeSet<String>>> = Mutex::new(None);
const WHY_STOPPED: &str = "fleet-land stop: the engine that sent it was stopped";

/// The stop word was given.
pub(super) fn stop_word() {
    STOP.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert_default();
}

/// The jobs that the stop word has called off. None: nobody said it.
pub(super) fn called_off_by_stop() -> Option<Vec<String>> {
    STOP.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|jobs| jobs.iter().cloned().collect())
}

/// Runs a project's own commands as jobs on exactly the commit asked about. `repo` is a checkout or a project's store
/// (fleetd-land desk.rs): the client sends that commit from there, and no folder's state counts.
#[derive(Clone)]
pub struct ByFab {
    pub fab: PathBuf,
    pub repo: PathBuf,
    pub fleet_home: PathBuf,
    pub fab_home: PathBuf,
    pub project: project::Now,
    /// The one who asks is ending: jobs are called off and none is sent.
    pub over: Arc<AtomicBool>,
    /// By check: how many jobs of it had no answer. The next one is another job.
    pub lost: Arc<Mutex<HashMap<String, u32>>>,
    /// Cached reading of whether the project has only one registered test machine, refreshed every few minutes.
    pub places: Arc<Mutex<Option<(Instant, bool)>>>,
}

/// How often `fab capacity --json` is re-read to count registered machines, and its wall bound.
const PLACES_EVERY: Duration = Duration::from_secs(180);
const CAPACITY_WALL: Duration = Duration::from_secs(10);

/// How often the wait for a job looks, and how long its client may take to call it off.
const LOOK: Duration = Duration::from_millis(100);
/// So many ended jobs of one check are passed over in one go.
const KEPT_ENDS: u32 = 8;
/// So many pages of live jobs are read for the one that holds a key.
const LIVE_PAGES: u32 = 16;
const CALLED_OFF: Duration = Duration::from_secs(20);
/// Why a job is cancelled that the engine gave up while it goes on.
const WHY_GIVEN_UP: &str = "the landing engine no longer waits for its answer";

/// What comes through a pipe, line by line, until it is closed at its other end.
fn reads(pipe: Option<impl Read + Send + 'static>) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tell, hear) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        fleetd_infra::dutyio::fold("land-cmd-read", move || {
            let (mut pipe, mut line) = (pipe.map(BufReader::new), Vec::new());
            // fail-open-allow: an answer that is cut does not read, and that is no answer
            while pipe.as_mut().is_some_and(|p| p.read_until(b'\n', &mut line).is_ok_and(|n| n > 0)) {
                if tell.send(std::mem::take(&mut line)).is_err() {
                    return;
                }
            }
        });
    });
    hear
}
/// The rows of a project's log that hold the claims the silent-twice rule reads: the `Reading`, `ReadingOver`, `Read`,
/// `ReadAfter`, `Reread`, `Landed` and clean words in a beat that [heads::unread_entries] keeps, merged in log order with the
/// `Asked` rows from [stand::with_lifecycle] so `silent_twice` can map `Landed` to the asked tip without dropping claims.
fn rows_holding_claims(log: &Path) -> Vec<Entry> {
    let mut rows = heads::unread_entries(log).unwrap_or_default();
    let asked = stand::with_lifecycle(log, false, |life| {
        life.iter().filter(|e| matches!(e.event, fleetd_land::log::Event::Asked(_))).cloned().collect::<Vec<_>>()
    }).unwrap_or_default();
    if !asked.is_empty() {
        rows.extend(asked);
        rows.sort_by_key(|e| e.seq);
        rows.dedup_by_key(|e| e.seq);
    }
    rows
}

/// The log of a job that runs, on one client held from this byte to the job's end.
pub(super) struct HeldLog {
    child: std::process::Child,
    out: std::sync::mpsc::Receiver<Vec<u8>>,
    err: std::sync::mpsc::Receiver<Vec<u8>>,
}

pub(super) enum Goes {
    On,
    /// The client left: the job ended, or the log did not read.
    Over,
    /// The job began again, and its log with it.
    Anew,
}

impl HeldLog {
    /// What came since the last look.
    pub(super) fn more(&self) -> (Vec<u8>, Goes) {
        use std::sync::mpsc::TryRecvError;
        if self.err.try_iter().any(|line| String::from_utf8_lossy(&line).contains(" began again as ")) {
            return (Vec::new(), Goes::Anew);
        }
        let mut out = Vec::new();
        loop {
            match self.out.try_recv() {
                Ok(line) => out.extend(line),
                Err(TryRecvError::Empty) => return (out, Goes::On),
                Err(TryRecvError::Disconnected) => return (out, Goes::Over),
            }
        }
    }
}

impl Drop for HeldLog {
    fn drop(&mut self) {
        proc::signal_group(i32::try_from(self.child.id()).unwrap_or(0), proc::SIGKILL);
        let _ = self.child.wait(); // fail-open-allow: it only read
    }
}

impl Run for ByFab {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        self.run_but(asks, &BTreeSet::new())
    }
    fn run_but(&self, asks: &[Ask], not_on: &BTreeSet<String>) -> Vec<Proof> {
        self.all(asks, not_on, &NEVER)
    }
    fn run_until(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
        self.all(asks, not_on, off)
    }
    fn run_each(&self, asks: &[Ask], not_on: &BTreeSet<String>, _solo: bool, said: &(dyn Fn(Vec<(usize, Proof)>) -> bool + Sync)) {
        if asks.is_empty() {
            return;
        }
        if asks.len() == 1 {
            let _ = said(vec![(0, self.caught(&asks[0], not_on, &NEVER))]);
            return;
        }
        let off = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Proof)>();
        for (i, ask) in asks.iter().cloned().enumerate() {
            let fab = self.clone();
            let not_on = not_on.clone();
            let off = Arc::clone(&off);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let p = fab.caught(&ask, &not_on, &off);
                if !off.load(Ordering::SeqCst) {
                    let _ = tx.send((i, p));
                }
            });
        }
        drop(tx);
        while let Ok(one) = rx.recv() {
            if off.load(Ordering::SeqCst) {
                break;
            }
            if !said(vec![one]) {
                off.store(true, Ordering::SeqCst);
                break;
            }
        }
    }
    fn one_place(&self) -> bool {
        if let Some((at, one)) = *self.places.lock().unwrap_or_else(PoisonError::into_inner) {
            if at.elapsed() < PLACES_EVERY || self.over.load(Ordering::SeqCst) {
                return one;
            }
        }
        if self.over.load(Ordering::SeqCst) {
            return false;
        }
        let one = self.read_one_place();
        *self.places.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), one));
        one
    }
    /// The job's log, without what the box itself says in it.
    fn words(&self, proof: &Proof) -> Option<String> {
        let log = (!proof.job.is_empty()).then(|| self.output(&proof.job).ok())??; // fail-open-allow: no words is an answer, and who asks goes on without
        Some(log.lines().filter(|l| !l.starts_with("fabd-node: ") && !l.starts_with("fab: ")).collect::<Vec<_>>().join("\n"))
    }
}

/// Host exclusions (`FAB_EXCLUDE_HOSTS`) and soft avoids (`FAB_AVOID_HOSTS`) for one fab job.
#[derive(Clone, Copy)]
pub(super) struct Hosts<'a> {
    pub(super) not_on: &'a BTreeSet<String>,
    pub(super) avoid: &'a BTreeSet<String>,
}

/// For one who waits for the answer whatever comes.
pub(super) static NEVER: AtomicBool = AtomicBool::new(false);

pub(super) fn proof(ask: &Ask, answer: Answer) -> Proof {
    let now = Clock.now_ms();
    Proof { check: ask.check.clone(), place: ask.place.clone(), answer, inputs: None, runner: "fab".into(), job: String::new(), started_ms: now, ended_ms: now, core_ms: 0 , tests_ms: 0 }
}

/// Reading what a job printed, a list of every test at the most.
const OUTPUT_WALL: Duration = Duration::from_secs(120);

/// Per-job tracking passed into [ByFab::command] when a job carries an input file and reports its job id as soon as accepted.
pub(super) struct Tracked<'a> {
    pub(super) file: &'a Path,
    pub(super) job: &'a Mutex<String>,
    pub(super) on_taken: Option<&'a (dyn Fn() + Sync)>,
}

impl ByFab {
    /// One job, its runner's panic a no-answer as in `all`: a lost answer would end the whole round, and on the one-ask
    /// path the panic would unwind the landing engine's own thread.
    fn caught(&self, ask: &Ask, not_on: &BTreeSet<String>, off: &AtomicBool) -> Proof {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold("land-proof", || self.one(ask, not_on, off))))
            .unwrap_or_else(|_| proof(ask, Answer::NotAnswered("the runner itself failed".into())))
    }

    fn read_one_place(&self) -> bool {
        let mut cmd = Command::new(&self.fab);
        cmd.args(["capacity", "--json"]).current_dir(&self.repo);
        for name in git::SELECTION_ENV {
            cmd.env_remove(name);
        }
        let Ok(ran) = bounded(&mut cmd, None, CAPACITY_WALL) else {
            return false;
        };
        if !ran.ok() {
            return false;
        }
        let Some(doc) = crate::land::shared::last_json(&ran.out_text()) else {
            return false;
        };
        let project = (self.project)();
        let test_words = project.jobs.test.as_ref().unwrap_or(&project.job);
        let types_words = project.jobs.types.as_ref().unwrap_or(&project.job);
        registered_machines(&doc, test_words) == Some(1)
            && (project.types.is_empty() || registered_machines(&doc, types_words) == Some(1))
    }

    fn all(&self, asks: &[Ask], not_on: &BTreeSet<String>, off: &AtomicBool) -> Vec<Proof> {
        std::thread::scope(|s| {
            let jobs: Vec<_> = asks.iter().map(|ask| s.spawn(move || fleetd_infra::dutyio::fold("land-proof", || self.one(ask, not_on, off)))).collect();
            jobs.into_iter().zip(asks).map(|(job, ask)| job.join().unwrap_or_else(|_| proof(ask, Answer::NotAnswered("the runner itself failed".into())))).collect()
        })
    }

    pub(super) fn one(&self, ask: &Ask, not_on: &BTreeSet<String>, off: &AtomicBool) -> Proof {
        let project = (self.project)();
        if ask.check == Check::Secrets && alone::keys_here(&project) {
            return alone::look_for_keys(&self.repo, &self.fleet_home, &self.fab_home, ask);
        }
        match project::command(&project, &ask.check, &ask.place) {
            Some(command) => {
                let empty = BTreeSet::new();
                let mut said = self.command(ask, project::job(&project, &ask.check), None, &command, Hosts { not_on, avoid: &empty }, &[off]);
                if said.answer == Answer::Passed && matches!(ask.check, Check::Test(_)) {
                    said.answer = self.output(&said.job).map_or_else(|Fault(why)| Answer::NotAnswered(why), |out| project::passed(&project, &ask.check, &ask.place, &out));
                } else if matches!((&said.answer, &ask.check), (Answer::NotAnswered(why), Check::Test(_)) if why.starts_with("exit Some(125)")) {
                    // fab calls every 125 its own (infra). Only the command's own words tell a test that cannot tell here from a box that refused.
                    if let Some(why) = self.output(&said.job).ok().as_deref().and_then(project::ran_nothing) {
                        said.answer = Answer::skipped(why);
                    }
                }
                said
            }
            None => proof(ask, Answer::NotAnswered("the project has no command for this check".into())),
        }
    }

    fn named(&self, printed: &str) -> Option<Map<String, Value>> {
        let line = printed.lines().rfind(|l| !l.trim().is_empty())?.strip_prefix("fab: exit=")?;
        let job = line.rsplit_once(" id=")?.1.trim();
        if job.is_empty() || job.starts_with('-') || job.chars().any(char::is_whitespace) {
            return None;
        }
        let mut cmd = Command::new(&self.fab);
        cmd.args(["job", "get", job]);
        let ran = bounded(&mut cmd, None, OUTPUT_WALL).ok().filter(Bounded::ok)?; // fail-open-allow: no job is no answer
        crate::land::shared::last_json(&ran.out_text())
    }

    /// What a job printed.
    pub(super) fn output(&self, job: &str) -> Result<String, Fault> {
        self.output_from(job, 0).map(|out| String::from_utf8_lossy(&out).into_owned())
    }

    /// The same from this byte on; it can still run.
    pub(super) fn output_from(&self, job: &str, from: u64) -> Result<Vec<u8>, Fault> {
        self.look(&["job", "log", job, "--offset", &from.to_string()], "output", job)
    }

    /// The same while it runs, held: see [HeldLog].
    pub(super) fn held_log(&self, job: &str, from: u64) -> std::io::Result<HeldLog> {
        let mut cmd = Command::new(&self.fab);
        cmd.args(["job", "log", job, "--offset", &from.to_string(), "--follow"]);
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        proc::configure_pdeathsig_term(&mut cmd);
        let mut child = cmd.spawn()?;
        let (out, err) = (reads(child.stdout.take()), reads(child.stderr.take()));
        Ok(HeldLog { child, out, err })
    }

    /// The record of a job that did not end, or not by itself, where it is the one this ask sent with this file, on the asked
    /// tree. Answers its cores.
    pub(super) fn sent_with(&self, ask: &Ask, data: &Path, said: &mut Proof) -> Result<u64, Fault> {
        let record = crate::land::shared::last_json(&String::from_utf8_lossy(&self.look(&["job", "get", &said.job], "record", &said.job)?));
        let Some(record) = record.filter(|r| r.get("tree").and_then(Value::as_str) == Some(ask.place.tree.as_str())) else {
            return Err(Fault(format!("job {} was not on tree {}", said.job, ask.place.tree)));
        };
        let key = record.get("idempotency_key").and_then(Value::as_str).unwrap_or_default().to_owned();
        if !folder_key(data).is_some_and(|k| key.starts_with(&format!("land-{k}-"))) {
            return Err(Fault(format!("job {} was sent for {key:?}, not for {}", said.job, data.display())));
        }
        read_job(&record, ask, &key, said);
        Ok(record.get("allocated_cores").and_then(Value::as_u64).unwrap_or(1))
    }

    fn look(&self, words: &[&str], what: &str, job: &str) -> Result<Vec<u8>, Fault> {
        let mut cmd = Command::new(&self.fab);
        cmd.args(words);
        let ran = bounded(&mut cmd, None, OUTPUT_WALL).map_err(|e| Fault(format!("the {what} of job {job}: {e}")))?;
        if ran.ok() { Ok(ran.out) } else { Err(Fault(format!("the {what} of job {job}: {}", ran.err_text().trim()))) }
    }

    /// Fab holds `key` for a job sent with other words: the program that lands was swapped while it ran, and its words carry
    /// that program's own test lister. The job asks the same of the same commit, so it is heard to its end. None: fab lists it
    /// no more, it ended without an answer or it stands on another tree, and nothing of it runs, so the next key may be sent.
    fn taken_over(&self, key: &str, ask: &Ask, off: &[&AtomicBool], tracked: Option<&Tracked<'_>>, said: &mut Proof) -> Option<Answer> {
        let found = match self.holder(key) {
            Ok(found) => found?,
            Err(Fault(why)) => return Some(Answer::NotAnswered(why)),
        };
        let id = found.get("job_id").and_then(Value::as_str).unwrap_or_default().to_owned();
        let here = found.get("tree").and_then(Value::as_str) == Some(ask.place.tree.as_str());
        let ended = found.get("terminal").and_then(Value::as_bool) == Some(true);
        let hear = |said: &mut Proof| {
            if let Some(tracked) = tracked {
                *tracked.job.lock().unwrap_or_else(PoisonError::into_inner) = id.clone();
                tracked.on_taken.inspect(|taken| taken());
            }
            said.job.clone_from(&id);
        };
        if ended {
            let mut was = said.clone();
            let answer = read_job(&found, ask, key, &mut was);
            // A check's red that ended under other words is asked again: the words may have been changed to cure it.
            if !here || matches!(answer, Answer::NotAnswered(_)) || (tracked.is_none() && answer != Answer::Passed) {
                return None;
            }
            *said = was;
            hear(said);
            return Some(answer);
        }
        let mut wait = Command::new(&self.fab);
        wait.args(["job", "wait", &id]).env_remove("FAB_CANCEL_ON_EXIT");
        if here {
            hear(said);
            match self.until_over(wait, Duration::from_millis(ask.wall_ms), true, off, None, Some(&id)) {
                Err(e) => return Some(Answer::NotAnswered(format!("job {id} was not heard: {e}"))),
                Ok(ran) if !ran.finished() => return Some(Answer::NotAnswered(format!("no answer in {} ms", ask.wall_ms))),
                Ok(_) => {}
            }
        } else {
            self.call_off(&id);
            let _ = bounded(&mut wait, None, CALLED_OFF); // fail-open-allow: its record says whether it ended
        }
        let record = self.look(&["job", "get", &id], "record", &id).map(|out| crate::land::shared::last_json(&String::from_utf8_lossy(&out)));
        let record = match record {
            Ok(Some(record)) if record.get("terminal").and_then(Value::as_bool) == Some(true) => record,
            Ok(_) => return Some(Answer::NotAnswered(format!("job {id} holds key {key} and still runs"))),
            Err(Fault(why)) => return Some(Answer::NotAnswered(why)),
        };
        if !here {
            return None;
        }
        let mut was = said.clone();
        let answer = read_job(&record, ask, key, &mut was);
        if matches!(answer, Answer::NotAnswered(_)) || (tracked.is_none() && answer != Answer::Passed) {
            return None;
        }
        *said = was;
        Some(answer)
    }

    /// The record of the job sent for `key`: of all that are live, then of the newest of the project. None: in neither.
    fn holder(&self, key: &str) -> Result<Option<Map<String, Value>>, Fault> {
        /// The job of one page that holds the key, and where the next page goes on.
        type Page = (Option<Map<String, Value>>, Option<u64>);
        let list = |words: &[&str]| -> Result<Page, Fault> {
            let unread = |why: String| Fault(format!("the jobs were not listed to find key {key}: {why}"));
            let mut cmd = Command::new(&self.fab);
            // The list is of the project whose checkout it is asked in.
            cmd.args(["job", "list", "--json"]).args(words).current_dir(&self.repo);
            for name in git::SELECTION_ENV {
                cmd.env_remove(name);
            }
            let ran = bounded(&mut cmd, None, OUTPUT_WALL).map_err(|e| unread(e.to_string()))?;
            let doc = ran.ok().then(|| crate::land::shared::last_json(&ran.out_text())).flatten().ok_or_else(|| unread(ran.err_text().trim().to_owned()))?;
            let jobs = doc.get("jobs").and_then(Value::as_array).ok_or_else(|| unread("the list has no jobs".into()))?;
            let found = jobs.iter().filter_map(Value::as_object).find(|j| j.get("idempotency_key").and_then(Value::as_str) == Some(key));
            Ok((found.cloned(), doc.get("next_before").and_then(Value::as_u64)))
        };
        let mut before = None::<String>;
        for _ in 0..LIVE_PAGES {
            let (found, next) = list(&before.as_deref().map_or_else(|| vec!["--running"], |b| vec!["--running", "--before", b]))?;
            if found.is_some() {
                return Ok(found);
            }
            let Some(next) = next else { return list(&["--limit", "200"]).map(|(found, _)| found) };
            before = Some(next.to_string());
        }
        Err(Fault(format!("more than {LIVE_PAGES} pages of live jobs, so whether key {key} is held by one is not known")))
    }

    /// Sends the job and waits for it. When the time is over, or the one who asks ends, the client is told to call its job off:
    /// not one that `stays` for the next one who asks. One whose answer came from elsewhere (`off`) stays for nobody.
    /// The job goes to `job` as soon as the client has named it. `known` is the job of a client that only waits for it.
    fn until_over(&self, mut cmd: Command, wall: Duration, stays: bool, off: &[&AtomicBool], tracked: Option<&Tracked<'_>>, known: Option<&str>) -> std::io::Result<Bounded> {
        let (over, off) = (|| self.over.load(Ordering::SeqCst), || off.iter().any(|o| o.load(Ordering::SeqCst)));
        if over() || off() {
            return Err(std::io::Error::other("whoever asked is ending"));
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        // One that stays outlives this process: its client is left alone, or ended without a word to call the job off.
        if !stays {
            proc::configure_pdeathsig_term(&mut cmd);
        }
        let mut child = cmd.spawn()?;
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let (out, err) = (reads(out), reads(err));
        let (mut out_text, mut err_text) = (Vec::new(), Vec::new());
        let (from, group) = (Instant::now(), i32::try_from(child.id()).unwrap_or(0));
        let mut told: Option<Instant> = None;
        // Its job was to be left for the next process, and there may be none: see [Self::call_off].
        let mut left = false;
        let status = loop {
            for line in err.try_iter() {
                if let (Some(tracked), Some(id)) = (tracked, sent_as(&String::from_utf8_lossy(&line))) {
                    *tracked.job.lock().unwrap_or_else(PoisonError::into_inner) = id;
                    if let Some(notify) = tracked.on_taken {
                        notify();
                    }
                }
                err_text.extend(line);
            }
            if let Some(status) = child.try_wait()? {
                break status;
            }
            match told {
                None if over() || off() || from.elapsed() > wall => {
                    left = stays && over() && !off();
                    proc::signal_group(group, if left { proc::SIGKILL } else { proc::SIGTERM });
                    told = Some(Instant::now());
                }
                Some(at) if at.elapsed() > CALLED_OFF => {
                    proc::signal_group(group, proc::SIGKILL);
                }
                _ => {}
            }
            std::thread::sleep(LOOK);
        };
        // A child of the client may hold a pipe after it has ended. What is cut then does not read, and that is no answer.
        let ends = Instant::now() + CALLED_OFF;
        for (pipe, text) in [(out, &mut out_text), (err, &mut err_text)] {
            while let Ok(line) = pipe.recv_timeout(ends.saturating_duration_since(Instant::now())) {
                text.extend(line);
            }
        }
        // The client of a job that stays calls nothing off, so who gives its job up does: not one left for the next process.
        if told.is_some() && stays && (!left || called_off_by_stop().is_some()) {
            if let Some(job) = known.map(str::to_owned).or_else(|| sent_as(&String::from_utf8_lossy(&err_text))) {
                self.call_off(&job);
            }
        }
        Ok(Bounded { status: told.is_none().then_some(status), out: out_text, err: err_text })
    }

    /// Cancels a job that this process's own submit named, and notes it as called off when fab took the word.
    /// Fab refuses one that has ended, which the line below then says.
    fn call_off(&self, job: &str) {
        let mut cmd = Command::new(&self.fab);
        let why = if called_off_by_stop().is_some() { WHY_STOPPED } else { WHY_GIVEN_UP };
        cmd.args(["job", "cancel", job, "--reason", why]);
        match bounded(&mut cmd, None, CALLED_OFF) {
            // Noted only under the stop word, which is what reads the note.
            Ok(ran) if ran.ok() => drop(STOP.lock().unwrap_or_else(PoisonError::into_inner).as_mut().map(|jobs| jobs.insert(job.to_owned()))),
            Ok(ran) => eprintln!("job {job} was not called off: {}. Next: fab job cancel {job} --reason TEXT", ran.err_text().trim()),
            Err(e) => eprintln!("job {job} was not called off: {e}. Next: fab job cancel {job} --reason TEXT"),
        }
    }

    /// A commit of the same files on the same parent that has the same id whenever it is made. A merge has a new one each time.
    /// It says what the change's own commits say: a project's check may read there what its author declares.
    fn same_commit(&self, place: &Place) -> Option<String> {
        let who = ["AUTHOR", "COMMITTER"].map(|w| [(format!("GIT_{w}_NAME"), "land"), (format!("GIT_{w}_EMAIL"), "land@localhost"), (format!("GIT_{w}_DATE"), "1000000000 +0000")]);
        let env: Vec<(&str, &str)> = who.iter().flatten().map(|(k, v)| (k.as_str(), *v)).collect();
        let own = git::run(&self.repo, &["log", "--format=%H%x1f%P%x1f%B%x1e", place.commit.as_str(), "--not", place.parent.as_str()], GIT_BOUND, &[]);
        // fail-open-allow: without the words the files are still asked, and a check that wants a word refuses
        let own: String = if own.ok() { said_by_the_change(&own.out, place.commit.as_str()).chars().take(OWN_WORDS).collect() } else { String::new() };
        let words = format!("to be checked\n\n{own}");
        let made = git::run(&self.repo, &["commit-tree", place.tree.as_str(), "-p", place.parent.as_str(), "-m", words.trim_end()], GIT_BOUND, &env);
        // fail-open-allow: without it the real commit is asked, as a job of its own
        made.ok().then(|| made.out.trim().to_owned())
    }

    /// The box this job runs on, and since when. None: it waits for one.
    pub(super) fn box_of(&self, job: &str) -> Result<Option<(String, u64)>, Fault> {
        let record = crate::land::shared::last_json(&String::from_utf8_lossy(&self.look(&["job", "get", job], "record", job)?)).ok_or_else(|| Fault(format!("the record of job {job} does not read")))?;
        let on = ["node", "assigned_host"].iter().find_map(|k| record.get(*k)?.as_str().filter(|n| !n.is_empty()).map(str::to_owned));
        let since = record["attempts"].as_array().and_then(|a| a.last()?["started_ms"].as_u64()).unwrap_or(0);
        Ok(on.map(|on| (on, since)))
    }

    /// One command as one job on the asked place, sent with these words, with a file for it to read and a place for the job's name, on
    /// none of the boxes in `hosts.not_on`, and softly avoiding the boxes in `hosts.avoid` (`FAB_AVOID_HOSTS`, which yields if no other box fits).
    pub(super) fn command(&self, ask: &Ask, words: &[String], data: Option<Tracked<'_>>, command: &[String], hosts: Hosts<'_>, off: &[&AtomicBool]) -> Proof {
        let Hosts { not_on, avoid } = hosts;
        // The same check of the same files is one job, whoever asks: a process that starts again takes over what the one before
        // it asked, running or done. Not so the tests, where asked again is run again: a job with a file is the same one only when it
        // comes from the same folder. Words that only place a job are no part of its key: fab refuses the key with other words,
        // and [Self::taken_over] hears the job that holds it.
        let same = if data.is_none() && !matches!(ask.check, Check::Test(_)) { self.same_commit(&ask.place) } else { None };
        let at = same.as_deref().unwrap_or(ask.place.commit.as_str());
        let command: Vec<String> = command.iter().map(|w| w.replace(ask.place.commit.as_str(), at)).collect();
        let wall_min = ask.wall_ms.div_ceil(60_000).max(1).to_string();
        let key = same.is_some().then(|| fleetd_infra::crypto::sha256_hex(format!("{} {at} {wall_min} {:?} {not_on:?} {command:?}", self.repo.display(), asked_of(words)).as_bytes())[..24].to_owned());
        let data_file = data.as_ref().map(|t| t.file);
        let key = key.or_else(|| folder_key(data_file?));
        static ONCE: AtomicU64 = AtomicU64::new(0);
        let mut said = proof(ask, Answer::NotAnswered(String::new()));
        for _ in 0..KEPT_ENDS {
            let asked_ms = Clock.now_ms();
            let lost = key.as_ref().map_or(0, |k| self.lost.lock().unwrap_or_else(PoisonError::into_inner).get(k).copied().unwrap_or(0));
            let submit_key = match &key {
                Some(k) => format!("land-{k}-{lost}"),
                None => format!("land-once-{asked_ms}-{}-{}", std::process::id(), ONCE.fetch_add(1, Ordering::Relaxed)),
            };
            let mut cmd = Command::new(&self.fab);
            cmd.args(["test", "--repo"]).arg(&self.repo);
            cmd.args(["--ref", at, "--tree", ask.place.tree.as_str(), "--json"]);
            // A job that stays is not its client's to cancel: the unit's stop sends TERM to every process of the engine. Only
            // one that nobody asks for again is cancelled with its client.
            if key.is_some() {
                cmd.env_remove("FAB_CANCEL_ON_EXIT");
            } else {
                cmd.arg("--cancel-on-exit");
            }
            cmd.args(["--wall-min", &wall_min]).args(words);
            cmd.args(["--key", &submit_key]);
            let (hard, soft): (BTreeSet<&str>, BTreeSet<&str>) = if (!not_on.is_empty() || !avoid.is_empty()) && self.one_place() {
                (BTreeSet::new(), BTreeSet::new())
            } else {
                (not_on.iter().map(String::as_str).collect(), avoid.iter().map(String::as_str).collect())
            };
            if !hard.is_empty() {
                let kept = std::env::var("FAB_EXCLUDE_HOSTS").unwrap_or_default();
                let all: Vec<&str> = hard.into_iter().chain([kept.as_str()]).collect();
                cmd.env("FAB_EXCLUDE_HOSTS", all.join(","));
            }
            if !soft.is_empty() {
                let kept = std::env::var("FAB_AVOID_HOSTS").unwrap_or_default();
                let all: Vec<&str> = soft.into_iter().chain(kept.split(',').filter(|s| !s.trim().is_empty())).collect();
                cmd.env("FAB_AVOID_HOSTS", all.join(","));
            }
            if let Some(file) = data_file {
                cmd.arg("--input").arg(file);
            }
            cmd.arg("--").args(&command);
            for name in git::SELECTION_ENV {
                cmd.env_remove(name);
            }
            let ran = self.until_over(cmd, Duration::from_millis(ask.wall_ms), key.is_some(), off, data.as_ref(), None);
            said.ended_ms = Clock.now_ms();
            let held = format!("fab: REFUSED PAYLOAD_CONFLICT: idempotency_key '{submit_key}'");
            if let (Some(key), Some(refused)) = (&key, ran.as_ref().ok().and_then(|ran| ran.err_text().lines().find(|l| l.starts_with(&held)).map(str::to_owned))) {
                match self.taken_over(&submit_key, ask, off, data.as_ref(), &mut said) {
                    Some(answer) => said.answer = answer,
                    None => {
                        said.answer = Answer::NotAnswered(refused);
                        *self.lost.lock().unwrap_or_else(PoisonError::into_inner).entry(key.clone()).or_default() += 1;
                        continue;
                    }
                }
                break;
            }
            // The client names its job when it is sent, so that one that is cut can still be read.
            if let (Ok(ran), Some(_)) = (&ran, data_file) {
                said.job = sent_as(&ran.err_text()).unwrap_or_default();
            }
            said.answer = match ran {
                Err(e) => Answer::NotAnswered(format!("no job could be sent: {e}")),
                Ok(ran) if !ran.finished() => Answer::NotAnswered(format!("no answer in {} ms", ask.wall_ms)),
                Ok(ran) => {
                    let out = ran.out_text();
                    let job = self.named(&out).or_else(|| crate::land::shared::last_json(&out).filter(|j| j.contains_key("job_id")));
                    match job {
                        Some(job) => read_job(&job, ask, &submit_key, &mut said),
                        None => Answer::NotAnswered(ran.err_text().lines().last().unwrap_or("the client said nothing").to_owned()),
                    }
                }
            };
            let (Answer::NotAnswered(_), Some(key), false) = (&said.answer, &key, self.over.load(Ordering::SeqCst)) else { break };
            *self.lost.lock().unwrap_or_else(PoisonError::into_inner).entry(key.clone()).or_default() += 1;
            // One that was called off before this process asked says nothing of the box now: a new one is asked at once.
            if data_file.is_some() || off.iter().any(|o| o.load(Ordering::SeqCst)) || said.job.is_empty() || said.started_ms >= asked_ms {
                break;
            }
        }
        said
    }
}

/// What the commits of a change say, its own merges of main too: an author gives a reason there as well. Only the merge the
/// engine itself made is left out, for its words are new each time and the asked commit has to stay the same one.
fn said_by_the_change(log: &str, landing: &str) -> String {
    let mut said = String::new();
    for entry in log.split('\u{1e}') {
        let mut parts = entry.trim_start().splitn(3, '\u{1f}');
        let (Some(id), Some(parents), Some(words)) = (parts.next(), parts.next(), parts.next()) else { continue };
        if id != landing || parents.split_whitespace().count() < 2 {
            said.push_str(words.trim_end());
            said.push_str("\n\n");
        }
    }
    said
}

/// The job words without those that only say where and how soon it runs: they change no answer.
fn asked_of(words: &[String]) -> Vec<&String> {
    let mut words = words.iter();
    let mut asked = Vec::new();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--cores" | "--cores-max" | "--host" | "--exclude-host" | "--priority" => drop(words.next()),
            "--p0" | "--research" => {}
            w if w.starts_with("--cores=")
                || w.starts_with("--cores-max=")
                || w.starts_with("--host=")
                || w.starts_with("--exclude-host=")
                || w.starts_with("--priority=") => {}
            _ => asked.push(word),
        }
    }
    asked
}

/// Count REGISTERED machines on the job's executor from `fab capacity --json`.
/// Never drops held, excluded, or non-UP machines, and ignores per-job `--exclude-host` / `--strict --host` pins
/// so host filters on a multi-machine estate never weaken proof. Returns `None` (strict) on any incomplete/malformed row.
fn registered_machines(doc: &Map<String, Value>, words: &[String]) -> Option<usize> {
    let rows = doc.get("nodes")?.as_array()?;
    let mut nodes: Vec<(&str, Option<&str>, bool)> = Vec::new();
    for row in rows {
        let obj = row.as_object()?;
        let host = obj.get("host").or_else(|| obj.get("node")).or_else(|| obj.get("name")).and_then(Value::as_str).filter(|h| !h.is_empty())?;
        let exec = obj.get("executor").and_then(Value::as_str).filter(|e| !e.is_empty());
        let visited = obj.get("visited").and_then(Value::as_bool) == Some(true) || obj.get("state").and_then(Value::as_str) == Some("VISITED");
        nodes.push((host, exec, visited));
    }
    let mut req_exec: Option<&str> = None;
    let mut iter = words.iter();
    while let Some(w) = iter.next() {
        if w == "--executor" { req_exec = iter.next().map(String::as_str).filter(|s| !s.is_empty()); }
        else if let Some(v) = w.strip_prefix("--executor=").filter(|s| !s.is_empty()) { req_exec = Some(v); }
    }
    let is_local = |host: &str, exec: Option<&str>| host == "local" || matches!(exec, Some("local" | "local-process"));
    let has_remote = nodes.iter().any(|&(h, e, v)| !v && !is_local(h, e));
    let mut hosts = BTreeSet::new();
    for (host, exec, visited) in nodes {
        let matches_exec = match req_exec {
            Some(target) if matches!(target, "local" | "local-process") => is_local(host, exec) || exec == Some(target),
            Some(target) => !is_local(host, exec) && exec.is_none_or(|e| e == target),
            None => !visited && !(has_remote && is_local(host, exec)),
        };
        if matches_exec {
            hosts.insert(host);
        }
    }
    Some(hosts.len())
}

/// A file's job is told by the folder the file lies in.
fn folder_key(data: &Path) -> Option<String> {
    Some(data.parent()?.file_name()?.to_string_lossy().into_owned())
}

/// The job as its client named it on sending.
fn sent_as(err: &str) -> Option<String> {
    let id = |l: &str| l.strip_prefix("fab: job ")?.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().map(str::to_owned);
    err.lines().find_map(id).filter(|id| !id.is_empty())
}

/// A pass or a failure is only what the project's command itself answered, on this very tree and for this very key. A lost
/// node, a refused job, another job, or a command that is not there, was killed or
/// says with 125 that this box can not tell is no answer.
fn read_job(job: &Map<String, Value>, ask: &Ask, expected_key: &str, said: &mut Proof) -> Answer {
    let text = |k: &str| job.get(k).and_then(Value::as_str).unwrap_or_default();
    let ms = |k: &str| job.get(k).and_then(Value::as_u64);
    if text("idempotency_key") != expected_key {
        return Answer::NotAnswered(format!("job {} is not the one sent for key {expected_key}", text("job_id")));
    }
    said.job = text("job_id").to_owned();
    // The box, so that a red of the box is told from a red of the change.
    if let Some(node) = ["node", "assigned_host"].map(text).into_iter().find(|n| !n.is_empty()) {
        said.runner = node.to_owned();
    }
    said.started_ms = ms("created_ms").unwrap_or(said.started_ms);
    said.ended_ms = ms("finished_ms").unwrap_or(said.ended_ms).max(said.started_ms);
    said.core_ms = (job.get("cpu_s").and_then(Value::as_f64).unwrap_or(0.0) * 1000.0) as u64;
    let ended = job.get("terminal").and_then(Value::as_bool) == Some(true);
    if !ended || text("tree") != ask.place.tree.as_str() || said.job.is_empty() {
        return Answer::NotAnswered(format!("job {} did not end on tree {}", said.job, ask.place.tree));
    }
    match job.get("exit_code").and_then(Value::as_i64) {
        Some(0) if text("failure_class").is_empty() => Answer::Passed,
        Some(code) if code > 0 && !matches!(code, 125..=127 | 137 | 143) && text("failure_class") == "test" => Answer::Failed,
        code => Answer::NotAnswered(format!("exit {code:?}, {} {}", text("state"), text("failure_class"))),
    }
}

#[cfg(test)]
mod incremental_log_tests {
    use super::*;
    use fleetd_land::kinds::{Change, ChangeId, Landed};
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn the_rows_the_rule_is_asked_of_hold_a_claim() {
        let root = std::env::temp_dir().join(format!("fleetd-gates-next-claims-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fleet = root.join("fleet");
        std::fs::create_dir_all(fleet.join(desk::DIR)).unwrap();
        let log = desk::log_of(&fleet, "shop");
        let oid = |c: char| -> Oid { Oid::try_from(c.to_string().repeat(40)).unwrap() };
        let tip = oid('1');
        let mut buf = String::new();
        // Written as the entries are, as the heads tests write their log: a log is mostly rows no reader wants.
        let mut entry = |seq: u64, at_ms: u64, event: log::Event| {
            buf.push_str(&serde_json::to_string(&Entry::new(seq, at_ms, event)).unwrap());
            buf.push('\n');
        };
        let tip2 = oid('2');
        let place = Place { commit: tip2.clone(), tree: tip.clone(), parent: tip.clone() };
        entry(1, 0, log::Event::Beat { tally: None, part: "behind".into(), round: 0, did: "z".repeat(200), ended: None });
        // Post-land flagged reads: Asked -> Landed -> Reading -> ReadingOver (twice) marks sil_a silent.
        entry(2, 1000, log::Event::Asked(Change { id: ChangeId("lane/silent".into()), project: "shop".into(), author: "ann".into(), author_family: "claude".into(),
            tip: tip.clone(), base: tip.clone(), asked_at_ms: 0, read: None, through: None, message: None, because: None, request: None, read_first: false, reader: None }));
        entry(3, 1000, log::Event::Landed(Landed::plain(ChangeId("lane/silent".into()), "ann".into(), place.clone(), 0)));
        entry(4, 1000, log::Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 61000 });
        entry(5, 61000, log::Event::ReadingOver { change: tip.clone(), by: "sil_a".into() });
        entry(6, 900000, log::Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 961000 });
        entry(7, 961000, log::Event::ReadingOver { change: tip.clone(), by: "sil_a".into() });
        std::fs::write(&log, &buf).unwrap();

        // What the rule is asked of holds the claim, the Asked row, and the landing in log order.
        let claims = rows_holding_claims(&log);
        assert!(claims.iter().any(|e| matches!(e.event, log::Event::Reading { .. })), "the rows hold a claim");
        assert!(claims.iter().any(|e| matches!(e.event, log::Event::Asked(_))), "the rows hold Asked");
        assert_eq!(claims.iter().filter(|e| matches!(e.event, log::Event::Reading { .. })).count(), 2, "both asks stand");
        // And on those rows the rule calls the seat that never read silent, and the ask goes to the one that can answer.
        let (silent, spoke) = stand::silent_twice(&claims);
        assert!(silent.iter().any(|s| s == "sil_a"), "the seat that ran out two post-land asks is silent: {silent:?}");
        assert!(spoke.is_empty(), "nobody said a word of its own: {spoke:?}");
        // When the change lands AFTER the pre-land asks, Asked + Landed clears sil_a because Asked is kept.
        let pre_log = desk::log_of(&fleet, "shop2");
        let mut pre_buf = String::new();
        let mut pre_entry = |seq: u64, at_ms: u64, event: log::Event| {
            pre_buf.push_str(&serde_json::to_string(&Entry::new(seq, at_ms, event)).unwrap());
            pre_buf.push('\n');
        };
        pre_entry(1, 1000, log::Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 61000 });
        pre_entry(2, 61000, log::Event::ReadingOver { change: tip.clone(), by: "sil_a".into() });
        pre_entry(3, 900000, log::Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 961000 });
        pre_entry(4, 961000, log::Event::ReadingOver { change: tip.clone(), by: "sil_a".into() });
        pre_entry(5, 970000, log::Event::Asked(Change { id: ChangeId("lane/pre".into()), project: "shop2".into(), author: "ann".into(), author_family: "claude".into(),
            tip: tip.clone(), base: tip.clone(), asked_at_ms: 0, read: None, through: None, message: None, because: None, request: None, read_first: false, reader: None }));
        pre_entry(6, 980000, log::Event::Landed(Landed::plain(ChangeId("lane/pre".into()), "ann".into(), place, 0)));
        std::fs::write(&pre_log, &pre_buf).unwrap();
        let (pre_silent, _) = stand::silent_twice(&rows_holding_claims(&pre_log));
        assert!(!pre_silent.iter().any(|s| s == "sil_a"), "pre-land asks cleared when the change lands: {pre_silent:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reread_after_two_silent_asks_reaches_the_rule() {
        let root = std::env::temp_dir().join(format!("fleetd-gates-next-reread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fleet = root.join("fleet");
        std::fs::create_dir_all(fleet.join(desk::DIR)).unwrap();
        let log = desk::log_of(&fleet, "shop");
        let oid = |c: char| -> Oid { Oid::try_from(c.to_string().repeat(40)).unwrap() };
        let tip = oid('1');
        let tip2 = oid('2');
        let place = Place { commit: tip2.clone(), tree: tip.clone(), parent: tip.clone() };
        let mut buf = String::new();
        let mut entry = |seq: u64, at_ms: u64, event: log::Event| {
            buf.push_str(&serde_json::to_string(&Entry::new(seq, at_ms, event)).unwrap());
            buf.push('\n');
        };
        entry(1, 1000, log::Event::Asked(Change { id: ChangeId("lane/silent".into()), project: "shop".into(), author: "ann".into(), author_family: "claude".into(),
            tip: tip.clone(), base: tip.clone(), asked_at_ms: 0, read: None, through: None, message: None, because: None, request: None, read_first: false, reader: None }));
        entry(2, 1000, log::Event::Landed(Landed::plain(ChangeId("lane/silent".into()), "ann".into(), place, 0)));
        entry(3, 1000, log::Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 61000 });
        entry(4, 61000, log::Event::ReadingOver { change: tip.clone(), by: "sil_a".into() });
        entry(5, 900000, log::Event::Reading { change: tip.clone(), by: "sil_a".into(), family: "gemini".into(), until_ms: 961000 });
        entry(6, 961000, log::Event::ReadingOver { change: tip.clone(), by: "sil_a".into() });
        entry(7, 970000, log::Event::Reread { area: "app".into(), commit: tip.clone(), by: "sil_a".into() });
        std::fs::write(&log, &buf).unwrap();

        let claims = rows_holding_claims(&log);
        assert!(claims.iter().any(|e| matches!(e.event, log::Event::Reread { .. })), "the rows hold Reread: {claims:?}");
        let (silent, spoke) = stand::silent_twice(&claims);
        assert!(!silent.iter().any(|s| s == "sil_a"), "an area read brings sil_a back: {silent:?}");
        assert!(spoke.iter().any(|s| s == "sil_a"), "and the rule counts that word: {spoke:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_history_reads_only_appended_delta_and_handles_rotation() {
        let root = std::env::temp_dir().join(format!("fleetd-gates-next-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fleet = root.join("fleet");
        let land_dir = fleet.join(desk::DIR);
        std::fs::create_dir_all(&land_dir).unwrap();
        let log = desk::log_of(&fleet, "shop");
        let oid = |c: char| c.to_string().repeat(40);
        let pad = "z".repeat(420);
        let tip1 = oid('1');
        let tip2 = oid('2');
        let tip3 = oid('3');
        let base = oid('a');
        let mut buf = String::new();
        buf.push_str(&json!({"seq": 1, "at_ms": 100, "event": {"asked": {
            "id": "lane/one", "project": "shop", "author": "ann", "author_family": "x",
            "tip": tip1, "base": &base, "asked_at_ms": 100
        }}}).to_string());
        buf.push('\n');
        buf.push_str(&json!({"seq": 2, "at_ms": 200, "event": {"landed": {
            "change": "lane/one", "author": "ann",
            "place": {"commit": oid('9'), "tree": oid('8'), "parent": &base},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": 100, "waited": []
        }}}).to_string());
        buf.push('\n');
        for seq in 3..=1402u64 {
            buf.push_str(&json!({"seq": seq, "at_ms": 300, "event": {"answered": {
                "check": {"test": ["crate", "suite", format!("next_t{seq}_{pad}")]},
                "place": {"commit": oid('9'), "tree": oid('8'), "parent": &base},
                "answer": "passed", "inputs": null, "runner": "box", "job": format!("nj{seq}"),
                "started_ms": 1, "ended_ms": 2, "core_ms": 1
            }}}).to_string());
            buf.push('\n');
        }
        std::fs::write(&log, &buf).unwrap();
        let file_len = std::fs::metadata(&log).unwrap().len();
        assert!(file_len > 800_000, "fixture must be >800 KB, got {file_len}");

        let history = || stand::with_lifecycle(&log, true, |rows| {
            rows.iter().filter_map(|e| {
                let log::Event::Asked(c) = &e.event else { return None };
                let ask = desk::Asked::again(c.clone(), PathBuf::new());
                Some((c.tip.as_str().to_owned(), desk::answered(rows, &ask).map(|(_, result)| matches!(result, Entered::Landed(_)))))
            }).collect::<std::collections::BTreeMap<_, _>>()
        }).unwrap();
        let cold = history();
        assert_eq!(cold.get(&tip1), Some(&Some(true)));
        assert!(!cold.contains_key(&tip2));

        // Append 1 asked row for tip2 (~220 B) and measure warm history rchar.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            writeln!(f, "{}", json!({"seq": 1403, "at_ms": 400, "event": {"asked": {
                "id": "lane/two", "project": "shop", "author": "bob", "author_family": "y",
                "tip": tip2, "base": oid('9'), "asked_at_ms": 400
            }}})).unwrap();
        }
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let warm = history();
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let warm_rchar = r1.saturating_sub(r0);
        eprintln!("task/24093 landing history warm_rchar={warm_rchar} B on file_len={file_len} B");
        assert_eq!(warm.get(&tip1), Some(&Some(true)));
        assert_eq!(warm.get(&tip2), Some(&None), "newly appended open ask must be visible");
        assert!(warm_rchar < 65_536, "warm history read {warm_rchar} B on {file_len} B log (expected delta only)");

        // Truncate/rotate to a new inode holding only tip3 -> tip1/tip2 gone, tip3 present.
        let tmp = land_dir.join("shop.jsonl.rotated");
        std::fs::write(&tmp, format!("{}\n", json!({"seq": 1, "at_ms": 500, "event": {"asked": {
            "id": "lane/three", "project": "shop", "author": "cid", "author_family": "z",
            "tip": tip3, "base": &base, "asked_at_ms": 500
        }}}))).unwrap();
        std::fs::rename(&tmp, &log).unwrap();
        let after = history();
        assert!(!after.contains_key(&tip1) && !after.contains_key(&tip2) && after.get(&tip3) == Some(&None), "{after:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: a project whose tests are its own claims tests run behind main on every landing, or an engine's answer names no undo
    #[test]
    fn behind_room_line_is_omitted_when_project_tests_are_its_own() {
        let base: Project = serde_json::from_value(json!({
            "name": "shop", "url": "https://example.invalid/shop", "trunk": "main",
            "secrets": [], "types": [], "test": [], "parts": [], "tests": [],
            "door_core_ms": 1, "chosen_core_ms": 1
        })).unwrap();
        let own = Project { tests_behind: TestsBehind::Own, ..base.clone() };
        let sha = "9".repeat(40);
        let said = ["still working".to_owned(), format!("landed {sha} on main of shop in 81 ms: lane/a~2 ({sha}) (later: fleet land where {})", &sha[..12])];
        let name = landed_name_in(&said);
        assert_eq!(behind_line(&own, true, Some("proj".into()), name), None);
        assert_eq!(
            behind_line(&base, true, Some("proj".into()), name).as_deref(),
            Some("its tests run behind it; if one turns red you hear it in proj. To undo it: fleet land undo lane/a~2 WHY")
        );
        assert_eq!(behind_line(&base, true, None, name).as_deref(), Some("To undo it: fleet land undo lane/a~2 WHY"));
        assert_eq!(behind_line(&base, false, Some("proj".into()), name), None);
        let through = [format!("in, through lane/b: lane/a ({sha}) is on main of shop by {sha}, which has all of it")];
        assert_eq!(behind_line(&base, true, Some("proj".into()), landed_name_in(&through)).as_deref(), Some("its tests run behind it; if one turns red you hear it in proj"));
    }

    /// danger: revert: stack-fab calls stack_pace every 60s; settled unchanged registry.json must not be re-read and parsed on every tick.
    #[cfg(target_os = "linux")]
    #[test]
    fn stack_pace_caches_settled_registry_lookup_and_invalidates_on_edit() {
        let root = std::env::temp_dir().join(format!(
            "fleet-gates-stack-pace-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let fleet = root.join("fleet");
        let global = fleet.join("_global");
        let land_dir = global.join("land");
        let repo = root.join("repo");
        std::fs::create_dir_all(&land_dir).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/config"), "[remote \"origin\"]\n\turl = https://example.invalid/shop.git\n").unwrap();

        let make_reg = |proj: &str| {
            let mut projects = serde_json::Map::new();
            projects.insert(
                proj.into(),
                json!({"name": proj, "kind": "git", "path": repo.to_string_lossy()}),
            );
            let pad = "p".repeat(200);
            for i in 0..400 {
                projects.insert(
                    format!("other-{i:04}"),
                    json!({"name": format!("other-{i:04}"), "kind": "git", "path": format!("/nonexistent/{i:04}"), "note": &pad}),
                );
            }
            serde_json::to_vec(&json!({"projects": projects})).unwrap()
        };
        let reg_path = global.join("registry.json");
        let reg_bytes = make_reg("shop");
        assert!(reg_bytes.len() > 80 * 1024);
        std::fs::write(&reg_path, &reg_bytes).unwrap();

        let now_s = 1_798_000_000.0;
        let at_ms = (now_s * 1000.0) as u64 - 60_000;
        let oid = |c: char| std::iter::repeat_n(c, 40).collect::<String>();
        let write_log = |name: &str, head_c: char| {
            let base = oid('a');
            let asked = json!({
                "seq": 1, "at_ms": at_ms - 10_000,
                "event": {"asked": {
                    "id": "lane/one", "project": name, "author": "ann", "author_family": "x",
                    "tip": oid(head_c), "base": &base, "asked_at_ms": at_ms - 10_000
                }}
            });
            let landed = json!({
                "seq": 2, "at_ms": at_ms,
                "event": {"landed": {
                    "change": "lane/one", "author": "ann",
                    "place": {"commit": oid(head_c), "tree": oid('8'), "parent": &base},
                    "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [],
                    "asked_at_ms": at_ms - 10_000, "waited": []
                }}
            });
            std::fs::write(land_dir.join(format!("{name}.jsonl")), format!("{asked}\n{landed}\n")).unwrap();
        };
        write_log("shop", '2');
        write_log("shop2", '3');

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let reader = stack_pace(fleet.clone(), repo.clone());
        let settings = fleetd_bones::stack_pass::layers::LayerSettings::defaults();
        let cold = reader(&settings, now_s).expect("cold stack_pace");
        assert_eq!(cold.landed_1h, 1);
        assert!(cold.source.ends_with("shop.jsonl"), "{cold:?}");

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            let warm = reader(&settings, now_s).expect("warm stack_pace");
            assert_eq!(warm.landed_1h, 1);
        }
        let warm_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(
            warm_bytes < 16 * 1024,
            "10 warm stack_pace calls on settled unchanged registry.json must read < 16 KiB (read {warm_bytes} B)"
        );

        let stage = global.join("registry.json.tmp");
        std::fs::write(&stage, make_reg("shop2")).unwrap();
        std::fs::rename(&stage, &reg_path).unwrap();
        let after = reader(&settings, now_s).expect("after registry rename");
        assert!(after.source.ends_with("shop2.jsonl"), "registry rename must invalidate stack_pace cache: {after:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// (~1.62 MiB/call on fleet) instead of checking just the few candidate OIDs through `revlist_cache::is_ancestor`.
    #[cfg(target_os = "linux")]
    #[test]
    fn unread_in_ancestors_does_not_dump_full_rev_list() {
        let root = std::env::temp_dir().join(format!(
            "fleet-gates-unread-ancestors-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git_cmd = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        git_cmd(&["init", "-b", "main"]);
        // Build 400 commits on main plus 1 side branch commit via fast-import (fast, ~16.4 KiB per full rev-list).
        let mut stream = String::new();
        for i in 1..=400usize {
            stream.push_str(&format!(
                "commit refs/heads/main\nmark :{i}\ncommitter Test <t@example.invalid> {} +0000\ndata 5\nc{i:04}\n",
                1_700_000_000 + i
            ));
            if i > 1 {
                stream.push_str(&format!("from :{}\n", i - 1));
            }
        }
        stream.push_str("commit refs/heads/side\nmark :401\ncommitter Test <t@example.invalid> 1700000999 +0000\ndata 4\nside\nfrom :1\n");
        let mut child = std::process::Command::new("git")
            .arg("-C").arg(&repo).arg("fast-import").arg("--quiet")
            .stdin(std::process::Stdio::piped())
            .spawn().unwrap();
        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(stream.as_bytes()).unwrap();
        assert!(child.wait().unwrap().success());

        let target = Oid::try_from(git_cmd(&["rev-parse", "refs/heads/main"]).trim().to_owned()).unwrap();
        let anc = Oid::try_from(git_cmd(&["rev-parse", "refs/heads/main~250"]).trim().to_owned()).unwrap();
        let side = Oid::try_from(git_cmd(&["rev-parse", "refs/heads/side"]).trim().to_owned()).unwrap();
        let need = [&anc, &side];

        let cold = unread_ancestors(&repo, "shop", &target, &need).unwrap();
        assert!(cold.contains(&anc), "ancestor must be found");
        assert!(!cold.contains(&side), "non-ancestor must not be found");

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            let got = unread_ancestors(&repo, "shop", &target, &need).unwrap();
            assert_eq!(got, cold);
        }
        let warm_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            warm_bytes < 8 * 1024,
            "5 warm unread_ancestors calls on a 400-commit repo must read < 8 KiB (read {warm_bytes} B)"
        );
    }

    /// danger: reached-people: `tell_new_dead_parts` runs on every 5s LandTold tick; re-reading both ~54 KiB readings on every
    /// unchanged tick wastes hub I/O instead of gating on settled `FileStamp`s with zero bytes read.
    #[cfg(target_os = "linux")]
    #[test]
    fn tell_new_dead_parts_reads_zero_bytes_on_settled_steady_state() {
        let root = std::env::temp_dir().join(format!(
            "fleet-gates-deadparts-steady-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let fleet = root.join("fleet");
        let fab = root.join("fab");
        let global = fleet.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&fab).unwrap();

        let big_parts: Vec<serde_json::Value> = (0..600)
            .map(|i| json!({"name": format!("fn_part_{i:04}"), "file": format!("rust/crates/x/src/f_{i:04}.rs"), "kind": "fn", "lines": 20}))
            .collect();
        let head_a = "a".repeat(40);
        let head_b = "b".repeat(40);
        let prev_doc = json!({"count": big_parts.len(), "lines": 12000, "head": head_a, "largest": big_parts}).to_string();
        let new_doc = json!({"count": big_parts.len(), "lines": 12000, "head": head_b, "largest": big_parts}).to_string();
        assert!(new_doc.len() > 48 * 1024);
        std::fs::write(global.join("dead-parts.prev.json"), &prev_doc).unwrap();
        std::fs::write(global.join("dead-parts.json"), &new_doc).unwrap();
        std::fs::write(global.join("dead-parts-named.json"), json!({"head": head_b}).to_string()).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let duty = LandDuty::with_homes(&fleet, &fab);
        assert_eq!(duty.tell_new_dead_parts(&fleet).unwrap(), 0);

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            assert_eq!(duty.tell_new_dead_parts(&fleet).unwrap(), 0);
        }
        let warm_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            warm_bytes < 4 * 1024,
            "10 warm tell_new_dead_parts calls on settled unchanged readings must read < 4 KiB (read {warm_bytes} B)"
        );
    }
}

#[cfg(test)]
mod run_each_tests {
    use super::*;

    #[test]
    fn the_asked_commit_says_what_the_merges_of_a_change_say_but_not_the_landing() {
        let log = "aa\u{1f}p q\u{1f}land lane/x\n\nLand-Record: {}\n\u{1e}\nbb\u{1f}p q\u{1f}Merge main\n\nDanger-Gone: t: why it went\n\u{1e}\ncc\u{1f}p\u{1f}fix\n\u{1e}\n";
        assert_eq!(said_by_the_change(log, "aa"), "Merge main\n\nDanger-Gone: t: why it went\n\nfix\n\n");
        // A squashed landing is its author's only commit: its words stay.
        assert_eq!(said_by_the_change("aa\u{1f}p\u{1f}fix\n\u{1e}\n", "aa"), "fix\n\n");
    }

    #[test]
    fn a_runner_that_panics_is_a_no_answer_for_one_ask_and_for_many() {
        let project: project::Now = Arc::new(|| panic!("toy: the runner itself fails"));
        let run = ByFab { fab: PathBuf::from("/nonexistent"), repo: PathBuf::from("/nonexistent"), project, over: Arc::default(), lost: Arc::default(), fleet_home: PathBuf::new(), fab_home: PathBuf::new(), places: Arc::default() };
        let oid = Oid::try_from("a".repeat(40)).unwrap();
        let ask = Ask { check: Check::Secrets, place: Place { commit: oid.clone(), tree: oid.clone(), parent: oid }, why: For::Blame, change: None, wall_ms: 1_000 };
        for n in [1, 2] {
            let asks = vec![ask.clone(); n];
            let got = Mutex::new(Vec::new());
            run.run_each(&asks, &BTreeSet::new(), false, &|some| {
                got.lock().unwrap().extend(some.into_iter().map(|(i, p)| (i, p.answer)));
                true
            });
            let mut got = got.into_inner().unwrap();
            got.sort_by_key(|(i, _)| *i);
            let want: Vec<(usize, Answer)> = (0..n).map(|i| (i, Answer::NotAnswered("the runner itself failed".into()))).collect();
            assert_eq!(got, want, "{n} ask(s)");
        }
    }
}
