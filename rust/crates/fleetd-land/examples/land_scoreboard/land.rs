//! The landing system itself on the toy: `fleetd_land::engine` over the toy's repository, runner, clock and log.
use crate::engine::{Engine, Known, Order, World};
use fleetd_land::enter::{Door, Limits, Others};
use fleetd_land::engine;
use fleetd_land::enter_merge::{Merger, Repo};
use fleetd_land::kinds::{Place, Project, TestId, Touched};
use fleetd_land::seams::{Choice, Choose, Past, Picked};
use fleetd_land::take_out::Reach;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;

#[derive(Clone, Deserialize)]
pub struct Land {
    door: Limits,
    engine: engine::Conf,
    /// True: what goes wrong and what each hunt found is said.
    say: bool,
}

/// What each test says it reads.
struct Says<'a> {
    by_path: HashMap<&'a str, Vec<&'a Known>>,
    stopped: &'a (dyn Fn(&str) -> bool + Sync),
}
impl Choose for Says<'_> {
    fn choose(&self, _: &Place, touched: &Touched, _: &Past, core_ms: u64) -> Choice {
        if (self.stopped)("choose") {
            return Choice::default();
        }
        let mut tests: Vec<&Known> = touched.paths.iter().filter_map(|p| self.by_path.get(p.as_str())).flatten().copied().collect();
        tests.sort_by(|a, b| (a.core_ms, &a.id).cmp(&(b.core_ms, &b.id)));
        tests.dedup_by(|a, b| a.id == b.id);
        let (mut choice, mut left) = (Choice::default(), core_ms);
        for t in tests {
            if t.core_ms > left {
                choice.left_out += 1;
                continue;
            }
            left -= t.core_ms;
            choice.tests.push(Picked { test: t.id.clone(), core_ms: t.core_ms, why: "it reads a changed file".into() });
        }
        choice
    }
}
impl Reach for Says<'_> {
    fn reaches(&self, test: &TestId, touched: &Touched) -> Option<bool> {
        Some(touched.paths.iter().filter_map(|p| self.by_path.get(p.as_str())).flatten().any(|k| k.id == *test))
    }
}

impl Engine for Land {
    fn name(&self) -> String {
        "land".into()
    }
    fn run(&self, w: &World, orders: Receiver<Order>) {
        let git = Merger::new(Repo { store: w.repo.to_owned(), remote: None, trunk: w.project.trunk.clone(), joins: Default::default(), name: "toy".into(), email: "toy@example.invalid".into(), swaps: self.door.swaps, guard: None });
        let mut says = Says { by_path: HashMap::new(), stopped: w.stopped };
        for k in w.tests {
            k.reads.iter().for_each(|p| says.by_path.entry(p.as_str()).or_default().push(k));
        }
        let others = Others { run: Arc::new(w.run), beside: None, choose: Arc::new(&says), log: Arc::new(w.log), time: Arc::new(w.time) };
        let project = Project { url: w.repo.display().to_string(), ..w.project.clone() };
        let door = Door::open(project, w.repo, self.door.clone(), others).expect("the door opens");
        let follow = || door.follow();
        let say = |what: &str| if self.say { eprintln!("{:>8} s: {what}", w.time.now_ms() / 1000) };
        let engine = engine::Engine { conf: self.engine.clone(), enter: &door, follow: &follow, shop: w.shop, types: w.run, types_wall_ms: self.door.check_ms, lints: !w.project.lints.is_empty(), trees: &git, reach: &says, log: w.log, time: w.time, over: w.over, say: &say };
        let (tell, hear) = channel();
        std::thread::scope(|s| {
            s.spawn(move || {
                for o in orders {
                    let o = match o {
                        Order::Enter(c) => engine::Order::Enter(Box::new(c)),
                        Order::Alarm(change, seen) => engine::Order::Out { change, by: "an alarm".to_string().try_into().expect("an alarm is no name of the machine"), why: seen.to_string(), read_first: false },
                    };
                    if tell.send(o).is_err() {
                        break;
                    }
                }
            });
            engine.run(&hear);
            drop(hear);
        });
    }
}
