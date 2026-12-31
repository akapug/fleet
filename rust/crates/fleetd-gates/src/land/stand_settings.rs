//! The settings of one standing process: its file, the defaults under it, and the kept read of it.

use super::keeper;
use super::boxes::Boxes;
use super::next;
use super::next::ByFab;
use super::shared;
use fleetd_infra::fabhome;
use fleetd_land::desk;
use fleetd_land::engine;
use fleetd_land::enter::Limits;
use fleetd_land::far;
use fleetd_land::kinds::Fault;
use fleetd_land::kinds::Project;
use fleetd_land::kinds::TestsBehind;
use fleetd_land::seams::Run;
use fleetd_land::project;
use fleetd_land::right;
use fleetd_store::settings::catalog::Catalog;
use fleetd_store::settings::products::Product;
use serde::Deserialize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use super::stand::*;

/// The settings of one standing process: its file, and under it [numbers] for each the file leaves out.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Kept {
    /// Its url and trunk must be those of land.next.projects, unless the url is a folder of this machine: a private copy.
    pub(crate) project: Project,
    pub(super) log: PathBuf,
    /// The job client.
    pub(super) fab: PathBuf,
    pub(super) door: Limits,
    /// The warm rooms on another box for the checks before main; {store} in the start command is where the tips are. None, or
    /// no room free: a job for each check.
    #[serde(default)]
    pub(super) rooms: Option<far::Conf>,
    pub(super) engine: engine::Conf,
    /// The boxes with a warm place for the tests, each as the job client's words that send a job there. The parts of a head go
    /// one after the other on each. None: any box, as the project's other jobs.
    #[serde(default)]
    pub(super) tests_jobs: Vec<Vec<String>>,
    pub(super) list_wall_ms: u64,
    pub(super) tests_a_job: usize,
    /// A job of tests that has not answered one after so long on its box is asked again on another one, and the first of the two
    /// counts. Its build is in this time, so it is longer than the slowest build. None: it has all of its time.
    #[serde(default)]
    pub(super) tests_first_ms: Option<u64>,
    /// So many hours after it asked for one area to be read as a whole it asks for the next (areas.rs). None: it never asks.
    #[serde(default)]
    pub(super) area_every_h: Option<u64>,
    /// All of it but the project, as it is run with, for whoever starts the process to read.
    #[serde(skip)]
    pub(super) said: String,
}

/// What a small install, one machine to a few, runs with where its file does not say. A project whose one test is
/// its whole test command gives that test the command's own time. The two reds of a proof lie half a minute apart:
/// with a quick test that pause was nearly all the time a bad change stayed on main.
pub(super) fn numbers(one_test_ms: u64) -> serde_json::Value {
    let wall_ms = one_test_ms.max(60_000);
    serde_json::json!({
        "door": {"check_ms": 600_000, "swaps": 50, "names": 200},
        "engine": {"look_ms": 5000, "again_ms": 120_000, "hunts_at_once": 1, "fall_with": 4,
            "behind": {"cores": 2, "round_ms": wall_ms.max(300_000), "longest_age_ms": 21_600_000, "keep_ms": 86_400_000, "guard_ms": 3_600_000,
                "reruns": 1, "wall_ms": wall_ms, "guess_core_ms": 500, "danger_weight": 4, "beat_ms": 60_000},
            "out": {"apart_ms": 30_000, "red_runs": 2, "green_runs": 2, "cure_runs": 2, "each_at_once": 2, "commits_a_round": 3, "ask_again": 1, "guilty_a_red": 2,
                "out_an_hour": 10, "core_ms_a_red": 600_000, "wall_ms": wall_ms}},
        "list_wall_ms": 600_000, "tests_a_job": 1000,
    })
}

/// Writes into `doc` what it lacks of `under`; what it says stays.
pub(super) fn put_under(doc: &mut serde_json::Value, under: serde_json::Value) {
    let (Some(doc), serde_json::Value::Object(under)) = (doc.as_object_mut(), under) else { return };
    for (key, value) in under {
        match doc.get_mut(&key) {
            Some(said) => put_under(said, value),
            None => drop(doc.insert(key, value)),
        }
    }
}

/// The project by where Fleet knows it: its row of land.next.projects, else one made from what `fleet projects add` wrote,
/// with the time of its one test.
pub(super) fn known_project(home: &Path, fab_home: &Path, name: &str, rows: &[String]) -> Result<(Project, u64), Fault> {
    if names_from(rows).iter().any(|named| named == name) {
        return Ok((project::named(name, rows)?, 0));
    }
    let unknown = |why: String| Fault(format!("{why}. No project {name} is registered. Next: fleet projects add CHECKOUT --name {name} --test COMMAND --apply"));
    let root = with_facts_in(home, fab_home, |facts| right::checkout(name, facts)).map_err(unknown)?;
    let (remote, branch) = shared::trunk_of(&root).map_err(Fault)?;
    let ran = super::git::run(&root, &["remote", "get-url", "--push", "--", &remote], Duration::from_secs(10), &[]);
    if !ran.ok() {
        return Err(Fault(format!("{}: the address of {remote} is not known: {}. Next: git -C {0} remote -v", root.display(), ran.said(200))));
    }
    let entry = right::Entry { project: Some(name.into()), lane: root.clone(), root, remote, branch, url: ran.out.trim().to_owned(), handed_row: None };
    with_facts_in(home, fab_home, |facts| super::alone::engine_project(name, &entry, home, facts))
}

/// Whether an engine stands, or stood, or is kept by fleetd, for this project with a row that nobody wrote: it has neither a row,
/// also not one that does not read, nor a file that names it.
pub(super) fn made(home: &Path, name: &str, rows: &[String]) -> bool {
    if names_from(rows).iter().any(|named| named == name) {
        return false;
    }
    let file = std::fs::read(home.join(desk::DIR).join(format!("{name}.json"))); // fail-open-allow: no file names no project, and one that does not read refuses at its engine
    let names = file.is_ok_and(|text| serde_json::from_slice::<serde_json::Value>(&text).map_or(true, |doc| doc.get("project").is_some()));
    !names && (stood(home, name) || keeper::keeps(home, name))
}

/// Where the engine of a project without a file keeps its log, and its trunk; or why none could start.
pub(crate) fn without_file(home: &Path, name: &str) -> Result<(PathBuf, String), Fault> {
    kept(home, name).map(|kept| (kept.log, kept.project.trunk))
}

impl Kept {
    /// These settings with the commands and the words for the jobs of the newer ones. None: they are the same.
    pub(super) fn with_commands_of(&self, new: &Self) -> Result<Option<Self>, Fault> {
        let (old, new_) = (&self.project, &new.project);
        if [(&old.secrets, &new_.secrets), (&old.types, &new_.types), (&old.lints, &new_.lints), (&old.tests, &new_.tests)].iter().any(|(a, b)| a.is_empty() != b.is_empty()) {
            return Err(Fault("a kind of check came or went, and that counts from the next start".into()));
        }
        let Project { secrets, types, lints, test, proof, tests, tests_parts, job, jobs, .. } = new_.clone();
        let next = Self { project: Project { secrets, types, lints, test, proof, tests, tests_parts, job, jobs, ..old.clone() }, tests_jobs: new.tests_jobs.clone(), ..self.clone() };
        Ok((next.project != self.project || next.tests_jobs != self.tests_jobs).then_some(next))
    }
}

/// The settings while the process stands. Its commands and the words for their jobs are read again before each use, so a change
/// of them needs no other process; all else is as it was at the start.
pub(super) struct Follows {
    pub(super) home: PathBuf,
    pub(super) name: String,
    /// And what was said last of settings that are not taken.
    pub(super) now: Mutex<(Arc<Kept>, String)>,
}

impl Follows {
    pub(super) fn now(&self) -> Arc<Kept> {
        let mut held = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        let (now, said) = &mut *held;
        match kept(&self.home, &self.name).and_then(|new| now.with_commands_of(&new)) {
            Ok(new) => {
                said.clear();
                if let Some(new) = new {
                    say("its settings have changed: the commands and the words for their jobs count from now, all else from the next start");
                    *now = Arc::new(new);
                }
            }
            Err(Fault(why)) if *said != why => {
                say(&format!("its settings are not taken, and the ones before go on: {why}"));
                *said = why;
            }
            Err(_) => {}
        }
        Arc::clone(now)
    }

    pub(super) fn jobs(self: &Arc<Self>, store: &Path, over: &Arc<AtomicBool>) -> ByFab {
        let (now, all) = (self.now(), Arc::clone(self));
        ByFab { fab: now.fab.clone(), repo: store.to_owned(), fleet_home: self.home.clone(), fab_home: fabhome::beside(&self.home), project: Arc::new(move || Arc::new(all.now().project.clone())), over: Arc::clone(over), lost: Arc::default(), places: Arc::default() }
    }

    pub(super) fn boxes(self: &Arc<Self>, store: &Path, over: &Arc<AtomicBool>) -> Boxes {
        let (now, all) = (self.now(), Arc::clone(self));
        let mut boxes = Boxes::new(self.jobs(store, over), Box::new(move || all.now().tests_jobs.clone()), now.list_wall_ms, now.tests_a_job, now.tests_first_ms);
        boxes.apart_ms = now.engine.out.apart_ms;
        // The GLOBAL folder, not the fleet home: `fleet q dead-parts` reads `<global>/dead-parts.json`
        // (fleetd-console/src/lib.rs dead_parts_answer), so a reading written to the home lands where nobody reads it.
        boxes.estate = Some(self.home.join("_global"));
        boxes
    }

    /// Where the chosen tests of a danger run beside its type check: one job builds them once.
    pub(super) fn beside(self: &Arc<Self>, store: &Path, over: &Arc<AtomicBool>) -> Option<Arc<dyn Run>> {
        (!self.now().project.tests.is_empty()).then(|| Arc::new(self.boxes(store, over)) as _)
    }
}

/// A local folder as url: a private copy, from which nothing gets out.
pub(super) fn private(project: &Project) -> bool {
    project.url.starts_with('/')
}

pub(super) fn settings(home: &Path) -> Product {
    settings_in(home, &fabhome::beside(home))
}

pub(super) fn settings_in(home: &Path, fab_home: &Path) -> Product {
    Product::fleet(&home.join("_global"), Some(fab_home), Catalog::shipped_fleet_arc())
}

/// Whether an engine that starts now would take its settings; else its own words why not.
pub(crate) fn starts_with(home: &Path, name: &str, text: &[u8], projects: Result<&[String], &str>) -> Result<(), Fault> {
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    kept_from(home, &fabhome::beside(home), name, &path, Some(text), projects).map(drop)
}

pub(crate) fn kept(home: &Path, name: &str) -> Result<Kept, Fault> {
    kept_in(home, &fabhome::beside(home), name)
}

/// The duty knows both homes; only the standalone runner needs to infer its Fab home.
pub(super) fn kept_in(home: &Path, fab_home: &Path, name: &str) -> Result<Kept, Fault> {
    let path = home.join(desk::DIR).join(format!("{name}.json"));
    let text = match std::fs::read(&path) { // fail-open-allow: only a file that is not there is passed over
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io(&path)(e)), // fail-open-allow: the error goes out with its path
    };
    let projects = next::words_of(&settings_in(home, fab_home), project::PROJECTS);
    let rows = projects.as_deref().map_err(|Fault(why)| why.as_str());
    kept_from(home, fab_home, name, &path, text.as_deref(), rows)
}

/// The settings that this text and this home give. None: the project has no file, and all comes from the home.
pub(super) fn kept_from(home: &Path, fab_home: &Path, name: &str, path: &Path, text: Option<&[u8]>, projects: Result<&[String], &str>) -> Result<Kept, Fault> {
    let unread = |e: serde_json::Error| Fault(format!("{}: {e}", path.display()));
    let mut doc: serde_json::Value = text.map_or_else(|| Ok(serde_json::json!({})), serde_json::from_slice).map_err(unread)?;
    let made = doc.is_object() && doc.get("project").is_none();
    let mut one_test_ms = 0;
    if made {
        let rows = projects.map_err(|why| Fault(why.to_owned()))?;
        let (project, ms) = known_project(home, fab_home, name, rows)?;
        one_test_ms = ms;
        doc["project"] = serde_json::to_value(project).map_err(unread)?;
    }
    let mut under = numbers(one_test_ms);
    under["log"] = serde_json::json!(desk::log_of(home, name));
    // The job client of the release that runs for this home, else that of the release this program is of.
    let own = home.join("_global/artifacts/fleet/runtime/live/entry-points/fab");
    let fab = if own.exists() { Some(own) } else { crate::land::shared::release_fab() };
    under["fab"] = serde_json::json!(fab);
    // With no file the tests a change is taken for are those under tests/**; a file that leaves a number out gets the default.
    if text.is_none() {
        under["engine"]["out"]["tests_at"] = serde_json::json!(["tests/**"]);
    }
    put_under(&mut doc, under);
    let mut kept: Kept = serde_json::from_value(doc.clone()).map_err(unread)?;
    if let Some(all) = doc.as_object_mut() {
        all.remove("project");
    }
    kept.said = doc.to_string();
    if kept.project.name != name || kept.log != desk::log_of(home, name) {
        return Err(Fault(format!("{}: it must name project {name} and the log {}", path.display(), desk::log_of(home, name).display())));
    }
    if !made && !private(&kept.project) {
        let rows = projects.map_err(|why| Fault(why.to_owned()))?;
        if project::named(name, rows)? != kept.project {
            return Err(Fault(format!("{}: its project is not the row of {name} in {}. Next: make the two the same", path.display(), project::PROJECTS)));
        }
    }
    project::check_tests_parts(&kept.project.tests_parts)?;
    // Each of these ends a part for good while every beat goes on.
    let engine = &kept.engine;
    let runs_none = engine.behind.cores == 0 && kept.project.tests_behind == TestsBehind::Engine;
    for (zero, key, ends) in [(engine.out.out_an_hour == 0, "out.out_an_hour", "takes no red change out"), (engine.hunts_at_once == 0, "hunts_at_once", "hunts no red"), (runs_none, "behind.cores", "runs no test behind main")] {
        if zero {
            return Err(Fault(format!("{}: engine.{key} is 0, and with it the engine {ends}. Next: write 1 or more there", path.display())));
        }
    }
    Ok(kept)
}

/// A private copy under a home of its own, which has no projects and no teams: there is no right to ask. Under a home that
/// has them a local address is a project's like any other.
pub(super) fn rehearsal(home: &Path, project: &Project) -> bool {
    private(project) && matches!(home.join("_global/registry.json").try_exists(), Ok(false))
}
