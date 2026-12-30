//! The landing engine of a project that `fleet projects add` took in, kept by fleetd: started, started again when it ends, and
//! ended when land.next.on names the project no more. NAME.added in the folder of the landings says which projects these are
//! (`"engine": "fleetd"`); an engine that a person or a unit of their own keeps is never touched.

use super::{next, stand};
use crate::land::LandDuty;
use fleetd_infra::fs::LockGuard;
use fleetd_land::kinds::Fault;
use fleetd_land::{desk, project};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind::{NotFound, WouldBlock};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::PoisonError;
use std::time::{Duration, Instant};

/// Under "engine" in NAME.added: fleetd keeps the engine of this project.
pub const BY_FLEETD: &str = "fleetd";
/// In the environment of such an engine: the fleetd that keeps it. It ends when that one is gone, and the next one brings its own.
pub(super) const KEEPER: &str = "FLEET_LAND_KEEPER";

/// One that ends at once is started again after so long, then twice as long each time, up to [LONGEST].
const AGAIN: Duration = Duration::from_secs(5);
const LONGEST: Duration = Duration::from_secs(300);
/// One that has stood so long begins anew with [AGAIN].
const STEADY: Duration = Duration::from_secs(60);
/// Its words begin a new file past this size when it is started; the ones before stay beside it.
const WORDS_MAX: u64 = 4 << 20;

#[derive(Default)]
pub(super) struct Engine {
    child: Option<(Child, Instant)>,
    /// How often in a row it ended soon after its start, and when it is started again.
    ends: u32,
    next: Option<Instant>,
}

fn book(home: &Path, name: &str) -> std::io::Result<bool> {
    match std::fs::read(home.join(desk::DIR).join(format!("{name}.added"))) { // fail-open-allow: not there is none, any other error goes out
        Ok(raw) => Ok(serde_json::from_slice::<serde_json::Value>(&raw)?["engine"] == BY_FLEETD),
        Err(e) if e.kind() == NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether fleetd keeps the engine of this project. A book that does not read names none.
pub fn keeps(home: &Path, name: &str) -> bool {
    book(home, name).unwrap_or(false)
}

/// Where its words go.
fn words_at(home: &Path, name: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{name}.engine.log"))
}

/// Whether an engine of this project stands now: somebody holds its log. A log that does not open is held by nobody.
pub fn stands(home: &Path, name: &str) -> bool {
    LockGuard::try_existing(&desk::log_of(home, name)).is_err_and(|e| e.kind() == WouldBlock)
}

/// What is said while no engine of this project stands. None: fleetd does not keep it, so nothing is known of it here.
pub fn comes_back(home: &Path, name: &str) -> Option<String> {
    keeps(home, name).then(|| {
        let at = words_at(home, name);
        let said = std::fs::read_to_string(&at).unwrap_or_default(); // fail-open-allow: only its last words
        let last = said.lines().rev().find(|l| !l.trim().is_empty()).map_or_else(String::new, |l| format!(" It last said: {}.", l.trim().chars().take(400).collect::<String>().trim_end_matches('.')));
        format!("no landing engine stands for {name} at this moment, and fleetd starts it again by itself, after five minutes at most.{last} All its words: {}", at.display())
    })
}

struct Kept {
    names: BTreeSet<String>,
    unreadable: BTreeSet<String>,
    failed: Option<String>,
}

/// The projects whose engine fleetd keeps. One corrupt or unreadable book neither blocks other projects nor ends its own engine.
fn kept(home: &Path) -> std::io::Result<Kept> {
    let files = match std::fs::read_dir(home.join(desk::DIR)) {
        Ok(files) => files,
        Err(e) if e.kind() == NotFound => return Ok(Kept { names: BTreeSet::new(), unreadable: BTreeSet::new(), failed: None }),
        Err(e) => return Err(e),
    };
    let (mut names, mut unreadable, mut failed) = (BTreeSet::new(), BTreeSet::new(), None);
    for file in files {
        if let Some(name) = file?.file_name().to_str().and_then(|f| f.strip_suffix(".added")) {
            match book(home, name) {
                Ok(true) => { names.insert(name.to_owned()); }
                Ok(false) => {}
                Err(e) => {
                    unreadable.insert(name.to_owned());
                    failed = failed.or(Some(format!("{name}.added: {e}")));
                }
            }
        }
    }
    Ok(Kept { names, unreadable, failed })
}

fn start(program: &Path, home: &Path, name: &str) -> std::io::Result<Child> {
    let at = words_at(home, name);
    if at.metadata().is_ok_and(|m| m.len() > WORDS_MAX) {
        std::fs::rename(&at, at.with_extension("log.before"))?;
    }
    let words = std::fs::OpenOptions::new().create(true).append(true).open(&at)?; // fail-open-allow: the error goes out
    let mut cmd = Command::new(program);
    cmd.arg("--home").arg(home).args(["run", name]).env(KEEPER, std::process::id().to_string());
    // It speaks for no seat, and pushes with the git settings of its user.
    cmd.env_remove("FLEET_CHAT_NAME").env_remove("GIT_CONFIG_GLOBAL");
    cmd.stdin(Stdio::null()).stdout(words.try_clone()?).stderr(words);
    fleetd_infra::proc::spawn_new_session(&mut cmd)
}

impl LandDuty {
    /// One pass: starts what should stand and does not, ends what should not. How many it did something to.
    pub(super) fn keep_engines(&self) -> Result<usize, String> {
        let home = self.fleet_home();
        let mut engines = self.engines.lock().unwrap_or_else(PoisonError::into_inner);
        let Kept { names, unreadable, mut failed } = kept(home).map_err(|e| format!("which projects have an engine kept by fleetd: {e}"))?;
        if names.is_empty() && engines.is_empty() {
            return failed.map_or(Ok(0), Err);
        }
        let fleet = self.next_settings();
        let read = |key: &str| next::words_of(&fleet, key).map_err(|Fault(why)| why);
        let (on, rows) = (read(project::ON)?, stand::names_from(&read(project::PROJECTS)?));
        let all: BTreeSet<String> = names.iter().chain(engines.keys()).filter(|n| !unreadable.contains(*n)).cloned().collect();
        let mut did = 0;
        for name in all {
            let wanted = names.contains(&name) && !rows.contains(&name) && on.iter().any(|n| n.trim() == name);
            match keep(&mut engines, home, &name, wanted, engine_program()) {
                Ok(done) => did += usize::from(done),
                Err(why) => failed = failed.or(Some(format!("the landing engine of {name}: {why}"))),
            }
        }
        failed.map_or(Ok(did), Err)
    }
}

/// The engine's program: the one beside this fleetd, so a new release runs its own.
fn engine_program() -> Option<PathBuf> {
    let own = fleetd_infra::proc::own_program().ok()?; // fail-open-allow: said as a fault where one is to start
    Some(Path::new(&own).with_file_name("fleet-land")).filter(|p| p.is_file())
}

fn keep(engines: &mut BTreeMap<String, Engine>, home: &Path, name: &str, wanted: bool, program: Option<PathBuf>) -> Result<bool, String> {
    let engine = engines.entry(name.to_owned()).or_default();
    if let Some((child, since)) = &mut engine.child {
        match child.try_wait().map_err(|e| e.to_string())? {
            None if wanted => return Ok(false),
            // The order to stop is for whoever stands. Ours may wait still for another engine to end: that one is not ours to
            // stop, and ours ends by itself or is asked on a later pass.
            None if !stands(home, name) || stand::stood_by(home, name) != Some(child.id()) => return Ok(false),
            None => {
                stand::ask_stop(home, name).map_err(|Fault(why)| why)?;
                return Ok(true);
            }
            Some(_) => {
                engine.ends = if since.elapsed() >= STEADY { 0 } else { engine.ends.saturating_add(1) };
                engine.next = Some(Instant::now() + LONGEST.min(AGAIN * 2u32.saturating_pow(engine.ends.saturating_sub(1).min(10))));
                engine.child = None;
            }
        }
    }
    if !wanted {
        engines.remove(name);
        return Ok(false);
    }
    // One that somebody started by hand stands as well as ours.
    if engine.next.is_some_and(|at| at > Instant::now()) || stands(home, name) {
        return Ok(false);
    }
    let program = program.ok_or("this release has no bin/fleet-land. Next: install a whole release")?;
    match start(&program, home, name) {
        Ok(child) => {
            engine.child = Some((child, Instant::now()));
            Ok(true)
        }
        Err(e) => {
            engine.ends = engine.ends.saturating_add(1);
            engine.next = Some(Instant::now() + LONGEST);
            Err(format!("{}: {e}", program.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: refusal: fleetd ends an engine that somebody runs by hand, because its own waits behind it, and no change lands then
    #[test]
    fn an_order_to_stop_is_only_for_its_own_engine() {
        let home = std::env::temp_dir().join(format!("fleet-keeper-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let orders = stand::orders_of(&home, "shop");
        std::fs::create_dir_all(&orders).unwrap();
        let log = desk::log_of(&home, "shop");
        std::fs::write(&log, "").unwrap();
        assert!(!stands(&home, "shop"));
        let held = LockGuard::try_exclusive(&log).unwrap();
        assert!(stands(&home, "shop"));
        let child = Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        let ours = child.id();
        let mut engines = BTreeMap::from([("shop".to_owned(), Engine { child: Some((child, Instant::now())), ..Engine::default() })]);
        let mut asked = |who: u32| {
            std::fs::write(orders.join(stand::STOOD), who.to_string()).unwrap();
            keep(&mut engines, &home, "shop", false, None).unwrap();
            orders.join(stand::STOP).exists()
        };
        assert!(!asked(ours + 1), "another one stands");
        assert!(asked(ours), "its own one stands");
        drop(held);
        let (mut child, _) = engines.remove("shop").unwrap().child.unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn corrupt_added_book_does_not_block_healthy_projects() {
        let home = std::env::temp_dir().join(format!("fleet-keeper-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let land = home.join(desk::DIR);
        std::fs::create_dir_all(&land).unwrap();
        std::fs::write(land.join("broken.added"), "").unwrap();
        std::fs::write(land.join("healthy.added"), r#"{"engine":"fleetd"}"#).unwrap();
        std::fs::write(land.join("other.added"), r#"{"engine":"before"}"#).unwrap();
        let got = kept(&home).expect("one corrupt .added must not fail kept()");
        assert!(got.names.contains("healthy") && !got.names.contains("other"), "{:?}", got.names);
        assert!(got.unreadable.contains("broken"), "{:?}", got.unreadable);
        assert!(got.failed.as_deref().is_some_and(|w| w.contains("broken.added")), "{:?}", got.failed);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
