//! What a whole landing engine gets from the place it runs in: the five parts of `seams` stand on these.
use fleetd_land::kinds::{Change, ChangeId, Project, TestId};
use fleetd_land::log::Log;
use fleetd_land::seams::{Run, Shop, Time};
use std::path::Path;
use std::sync::mpsc::Receiver;

/// One test as the project knows it. `reads` is the DECLARED reach (paths); a few tests read more than they declare.
#[derive(Clone, Debug)]
pub struct Known {
    pub id: TestId,
    #[allow(dead_code)] // the two engines with a known answer do not choose; those that do read it
    pub reads: Vec<String>,
    pub core_ms: u64,
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
pub enum Order {
    Enter(Change),
    /// Somebody saw it in use: this change is bad, though no test says so. It goes out by its name.
    #[allow(dead_code)] // the two engines with a known answer take nothing out
    Alarm(ChangeId, TestId),
}

/// The log starts with the seed as landed and every test green there. The engine appends `Landed`, `Refused`,
/// `Line` and what else its parts read. What is on main is read from Git, not from the log.
pub struct World<'a> {
    pub project: &'a Project,
    /// A bare repository; `project.trunk` is moved by compare-and-swap. Others push there too.
    pub repo: &'a Path,
    pub tests: &'a [Known],
    pub run: &'a dyn Run,
    /// The same place, which also lists the tests of a head; what it says a test reads is what the test declares.
    #[allow(dead_code)] // for the standing runner
    pub shop: &'a dyn Shop,
    pub time: &'a dyn Time,
    pub log: &'a dyn Log,
    /// The engine's own settings, "engine" in scoreboard.json: `--set engine={...}`. What it is set to stands in every line kept.
    #[allow(dead_code)] // the two engines with a known answer have none
    pub settings: &'a serde_json::Value,
    /// True once this part ("choose", "behind", "take out", "live") is made to stop without a word. The board stops the other
    /// three itself; the chooser is the engine's own, so it asks.
    #[allow(dead_code)] // the two engines with a known answer choose nothing
    pub stopped: &'a (dyn Fn(&str) -> bool + Sync),
    /// True once the run is over: the engine returns.
    pub over: &'a (dyn Fn() -> bool + Sync),
}

pub trait Engine: Sync {
    fn name(&self) -> String;
    fn run(&self, world: &World, orders: Receiver<Order>);
}