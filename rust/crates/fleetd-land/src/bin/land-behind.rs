//! The standing runner as a process of its own: `land-behind SETTINGS.json [ROUNDS]`. It follows the project's main, writes
//! what landed and what each test answered to the log, and says one line a round. Without ROUNDS it goes on until stopped.

use fleetd_land::behind::{self, Standing};
use fleetd_land::behind_shop::{self, Main, Wall, Workshop};
use fleetd_land::choose;
use fleetd_land::kinds::{Fault, Project};
use fleetd_land::log::Rows;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Deserialize)]
struct Settings {
    project: Project,
    shop: behind_shop::Conf,
    behind: behind::Conf,
    log: PathBuf,
    /// The folder with the project's rules.json for the choice of tests, and its reds.json. Without it no test goes before
    /// another because of what landed.
    #[serde(default)]
    choose: Option<PathBuf>,
    /// How long it sleeps when nothing is due.
    idle_ms: u64,
}

fn go(settings: &Path, rounds: Option<u64>) -> Result<(), Fault> {
    let said = |e: String| Fault(format!("{}: {e}", settings.display()));
    let text = std::fs::read(settings).map_err(|e| said(e.to_string()))?; // fail-open-allow: the error goes out with its path
    let s: Settings = serde_json::from_slice(&text).map_err(|e| said(e.to_string()))?;
    let log = Rows::open(&s.log)?;
    let mut main = Main::new(&s.shop.dir, &s.project);
    if let Some(dir) = &s.choose {
        let (rules, before) = choose::load(dir)?;
        main.choose_by(rules, before);
    }
    let runner = Standing::new(s.behind, Workshop::open(s.shop, s.project)?);
    let mut n = 0;
    while rounds.is_none_or(|r| n < r) {
        n += 1;
        main.learn(runner.shop().known());
        // A main that does not answer now ends nothing: what is known is worked on, and the next round asks again.
        if let Err(Fault(why)) = main.follow(&log, &Wall) {
            println!("round {n}: main does not answer: {why}");
        }
        let round = match runner.round(&log, &Wall) {
            Ok(r) => r,
            Err(Fault(why)) => {
                println!("round {n}: no answer: {why}");
                std::thread::sleep(Duration::from_millis(s.idle_ms));
                continue;
            }
        };
        println!("round {n}: {round}");
        for r in &round.reds {
            let green = r.last_green.as_ref().map_or("never", |g| g.commit.as_str());
            println!("  red {}: last green {green}, first red {}, {} between", r.test, r.first_red.commit, r.between.len());
        }
        if round.due == 0 || round.proofs.is_empty() {
            std::thread::sleep(Duration::from_millis(s.idle_ms));
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = fleetd_infra::argv::process_args();
    let (Some(settings), rounds) = (args.first(), args.get(1).map(|n| n.parse::<u64>())) else {
        eprintln!("usage: land-behind SETTINGS.json [ROUNDS]");
        std::process::exit(2);
    };
    let done = match rounds {
        Some(Err(e)) => Err(Fault(format!("ROUNDS is no number: {e}"))),
        Some(Ok(n)) => go(Path::new(settings), Some(n)),
        None => go(Path::new(settings), None),
    };
    if let Err(Fault(why)) = done {
        eprintln!("land-behind: {why}");
        std::process::exit(1);
    }
}
