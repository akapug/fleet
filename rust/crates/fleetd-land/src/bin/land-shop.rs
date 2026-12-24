//! One standing warm place for tests on this box, for a runner that stands elsewhere: a project's `tests` command.
//!
//! `land-shop SETTINGS.json PLACE` prints a line for each test of the commit checked out here: {"test","danger","reads"}.
//! `land-shop SETTINGS.json PLACE --run ROUNDS NAMES...` runs the named ones (files that hold JSON lists) and prints {"test","passed","reads",
//! "core_ms"} for each, as soon as it is there; a red one is preceded by what it said. One without a line has no answer.
//! PLACE keeps a checkout, what was built in it, and what each test read. Whoever comes second waits.

use fleetd_infra::fs::LockGuard;
use fleetd_land::behind_shop::{git, Conf, Workshop};
use fleetd_land::kinds::{Answer, Check, Fault, Oid, Place, Project, Proof, TestId};
use fleetd_land::seams::{Ask, For, Shop};
use serde::Deserialize;
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Deserialize)]
struct Settings {
    /// Builds the place's checkout and prints a line for every single test with the command that runs it alone.
    tests: Vec<String>,
    /// How the output of a test that ran and passed says so, as in `Project`.
    proof: String,
    /// The tracer, as in `behind_shop::Conf`.
    watch: Vec<String>,
    ignore: Vec<PathBuf>,
    list_wall_ms: u64,
    /// Over this one test is stopped.
    wall_ms: u64,
}

fn go(args: &[String]) -> Result<(), Fault> {
    let (settings, place, more) = match args {
        [s, p, more @ ..] => (Path::new(s), Path::new(p), more),
        _ => return Err(Fault("usage: land-shop SETTINGS.json PLACE [--run ROUNDS NAMES...]".into())),
    };
    let said = |e: String| Fault(format!("{}: {e}", settings.display()));
    let text = std::fs::read(settings).map_err(|e| said(e.to_string()))?; // fail-open-allow: the error goes out with its path
    let s: Settings = serde_json::from_slice(&text).map_err(|e| said(e.to_string()))?;
    let here = std::fs::canonicalize(".").map_err(|e| Fault(e.to_string()))?;
    let ids = git(&here, &["rev-parse", "HEAD", "HEAD^{tree}"])?;
    let mut ids = ids.lines().map(|l| Oid::try_from(l.to_string()).map_err(Fault));
    let mut id = || ids.next().unwrap_or_else(|| Err(Fault("no commit is checked out here".into())));
    let commit = id()?;
    let at = Place { tree: id()?, parent: commit.clone(), commit };
    std::fs::create_dir_all(place).map_err(|e| Fault(format!("{}: {e}", place.display())))?;
    let _alone = LockGuard::exclusive_until(&place.join("place"), Instant::now() + Duration::from_millis(s.list_wall_ms), Duration::from_millis(200)).map_err(|e| Fault(format!("{}: {e}", place.display())))?;
    let project = json!({
        "name": "", "url": here, "trunk": "", "secrets": [], "types": [], "test": [], "parts": [], "tests": s.tests, "proof": s.proof,
        "door_core_ms": 0, "chosen_core_ms": 0
    });
    let project: Project = serde_json::from_value(project).map_err(|e| Fault(e.to_string()))?;
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let conf = Conf { dir: place.join("tree"), state: place.join("state"), runner: String::new(), cores, watch: s.watch, ignore: s.ignore, list_wall_ms: s.list_wall_ms };
    let shop = Workshop::open(conf, project)?;
    let listed = shop.list(&at)?;
    let ["--run", rounds, names @ ..] = &*more.iter().map(String::as_str).collect::<Vec<_>>() else {
        listed.iter().for_each(|l| println!("{}", json!({"test": l.test, "danger": l.danger, "reads": l.reads})));
        return Ok(());
    };
    let rounds: usize = rounds.parse().map_err(|e| Fault(format!("ROUNDS is no number: {e}")))?;
    let mut asks = Vec::new();
    for list in names {
        let text = std::fs::read(list).map_err(|e| Fault(format!("{list}: {e}")))?; // fail-open-allow: the error goes out with its path
        let tests: Vec<TestId> = serde_json::from_slice(&text).map_err(|e| Fault(format!("{list}: {e}")))?;
        asks.extend(tests.into_iter().map(|t| Ask { check: Check::Test(t), place: at.clone(), why: For::Behind, change: None, wall_ms: s.wall_ms }));
    }
    for _ in 0..rounds {
        let print = |proof: &Proof| {
            let Check::Test(test) = &proof.check else { return true };
            let passed = match &proof.answer {
                Answer::Passed => true,
                Answer::Failed => false,
                Answer::NotAnswered(why) => {
                    println!("no answer from {test}: {why}");
                    return true;
                }
            };
            let mut out = std::io::stdout().lock();
            // fail-open-allow: what it said is for the reader; the answer stands without it
            let text = if passed { String::new() } else { std::fs::read_to_string(&proof.job).unwrap_or_default() };
            let row = json!({"test": test, "passed": passed, "reads": proof.inputs, "core_ms": proof.core_ms});
            let text: String = text.lines().map(|l| format!("| {l}\n")).collect();
            writeln!(out, "{text}{row}").is_ok()
        };
        shop.each(&asks, &|some| some.iter().all(print));
    }
    Ok(())
}

fn main() {
    if let Err(Fault(why)) = go(&fleetd_infra::argv::process_args()) {
        eprintln!("land-shop: {why}");
        std::process::exit(1);
    }
}
