//! The trunk keeper's lag (gen3 fleetd/bones/lag.py at a8e73dcfbc): past `keeper_lag.max_minutes` with main carrying a land
//! the keeper has not judged, the keeper's unit is started, and if the lag still holds the owner is pushed once.
//!
//!   tick `trunk-fetch`     every `bones.keeper_lag.fetch_every_s`: fetches the trunk ref, so a dead keeper (which fetches
//!                          nothing) never reads as no lag; the move lands in the reflog the source reads.
//!   job `ci_trunk_attribution`  every `keeper_lag.attribute_every` (its ledger/duty5.jsonl registration, gen3's
//!                          fab-ci-trunk-attribution.timer, stopped 12-09 18:38): starts the keeper's attribution unit, the one pass that converges
//!                          OPEN red episodes (keeper/converge.rs: the revert past a fix window), retries undelivered rows and
//!                          pages. The verdict pass wakes it once on a new red (keeper/wake.rs); without this clock no second
//!                          pass came, and on 12-11 the 4a1201f40c episode sat OPEN past its 09:07 window with no revert.
//!   sub `keeper-lag`       once per oldest unjudged land, `keeper_lag.max_minutes` after main took it: starts the keeper's
//!                          unit and opens `keeper-lag/<sha>`, discharged when the keeper judges past that land; on breach
//!                          (`bones.keeper_lag.page_after_min`) remedy `owner-push` starts the unit again and pushes the owner.
//!   sub `keeper-on-land`   (`bones.keeper_lag.start_on_land`) once per (main's newest move, judged tip) while the keeper has
//!                          not judged main's tip: starts the keeper's unit at once; a busy unit is asked again every
//!                          `bones.keeper_lag.on_land_retry_s`, and the land also starts the rejudge unit once.
//!
//! `bones.keeper_lag.enabled` switches off everything here that acts (off on a node).

use super::{Binds, Conf, Held, Lag, SOURCE};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::{clock_hm, secs, Answer, Breach, Obligation};
use fleetd_bones::{Bones, Mounter, Opener};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

pub const FETCH: &str = "timer:kernel:tick:trunk-fetch";
/// The registration gen3's fab-ci-trunk-attribution.timer holds in ledger/duty5.jsonl; its body is the clock's start.
pub const ATTRIBUTE: &str = "timer:ci_trunk_attribution";
pub const KEEPER_LAG: &str = "timer:kernel:sub:keeper-lag";
pub const KEEPER_ON_LAND: &str = "timer:kernel:sub:keeper-on-land";
/// gen3 BUSY: the words the keeper's wake answers when its unit is already doing a pass.
pub const BUSY: &str = "started nothing";

/// The keeper's unit started, or why not (gen3 live.py `wake`/`wake_incremental`).
pub fn wake(binds: &Binds, conf: &Conf, unit: &str, what: &str) -> String {
    if !conf.wake_enabled {
        return format!("{what} is not started here (bones.keeper.wake_enabled is off)");
    }
    (binds.wake)(unit, conf.git_timeout_s)
}

/// The trunk fetch tick.
struct Fetch {
    land: Held,
    conf: Conf,
    binds: Binds,
}

impl Body for Fetch {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(crate::safe_duration_secs(self.conf.fetch_every_s));
        if !self.conf.lag_enabled {
            return Outcome::Unchanged;
        }
        let Some(w) = hold(&self.land).where_.clone() else { return Outcome::Unchanged };
        match (self.binds.fetch)(&w.repo, &w.trunk_ref, self.conf.git_timeout_s) {
            Ok(()) => Outcome::Unchanged,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// The attribution tick: the keeper's attribution unit started every `keeper_lag.attribute_every`; a unit already doing a
/// pass answers BUSY and starts nothing.
struct Attribute {
    conf: Conf,
    binds: Binds,
}

impl Body for Attribute {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(crate::safe_duration_secs(self.conf.attribute_every_s));
        if !self.conf.lag_enabled {
            return Outcome::Unchanged;
        }
        let woke = wake(&self.binds, &self.conf, &self.conf.attribution_unit, "the keeper's attribution unit");
        // A start or a busy unit is the tick doing its job; a refusal is the one answer that needs a reader.
        if woke.starts_with("REFUSED") { Outcome::Failed(woke) } else { Outcome::Unchanged }
    }
}

/// Mounted by the deferred `lag` once the checkout resolves (the hub, which holds the keeper): the fetch runs at once,
/// then every `fetch_every_s`; the attribution tick first runs one `attribute_every` after the mount.
pub(super) fn mount_ticks(m: &Mounter, land: &Held, conf: &Conf, binds: &Binds, _w: &super::Where) -> Result<(), String> {
    let body = Fetch { land: Arc::clone(land), conf: conf.clone(), binds: binds.clone() };
    m.mount(FETCH, Mount { inputs: Vec::new(), due_in: Some(Duration::ZERO), at_start: false, doc: "fetch the trunk ref every bones.keeper_lag.fetch_every_s".into(), body: Box::new(body) })?;
    let every = crate::safe_duration_secs(conf.attribute_every_s);
    let body = Attribute { conf: conf.clone(), binds: binds.clone() };
    m.mount(ATTRIBUTE, Mount { inputs: Vec::new(), due_in: Some(every), at_start: false, doc: "start the keeper's attribution unit (its converge reverts) every keeper_lag.attribute_every".into(), body: Box::new(body) })
}

fn short(s: &str) -> String {
    s.chars().take(12).collect()
}

/// `keeper-lag`.
struct LagSub {
    land: Held,
    conf: Conf,
    binds: Binds,
    opener: Opener,
    key: Option<String>,
}

impl Body for LagSub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let (key, since, unjudged) = {
            let l = hold(&self.land);
            if !self.conf.lag_enabled {
                return Outcome::Unchanged;
            }
            let Some((since, key, _)) = l.lag.behind() else {
                // gen3 kernel._evaluate clears the key when the predicate names none, so the same land pages again
                // if it is unjudged again after the keeper catches up.
                self.key = None;
                return Outcome::Unchanged;
            };
            let due = since + self.conf.max_minutes * 60.0;
            if now < due {
                ctx.wake_in(crate::safe_duration_secs(due - now + 0.001));
                self.key = None;
                return Outcome::Unchanged;
            }
            (key, since, l.lag.unjudged())
        };
        if self.key.as_ref() == Some(&key) {
            return Outcome::Unchanged;
        }
        self.key = Some(key.clone());
        let woke = wake(&self.binds, &self.conf, &self.conf.keeper_unit, "the keeper's unit");
        let (land, k) = (Arc::clone(&self.land), key.clone());
        let ob = Obligation {
            id: format!("keeper-lag/{}", short(&key)),
            owner: "trunk keeper".into(),
            deadline: crate::safe_system_time(now + self.conf.page_after_min * 60.0),
            remedy: "owner-push".into(),
            args: json!({"since": since, "key": key}),
            why: format!("main took {} at {} and the keeper has not judged it (keeper_lag.max_minutes {}); {woke}{unjudged}",
                short(&key), clock_hm(Some(since)), self.conf.max_minutes as i64),
            keep_breached: false,
            revisable: None,
            inputs: vec![Input::Job(SOURCE.into())],
            discharge: Box::new(move |_| {
                let l = hold(&land);
                Ok(match l.lag.behind() {
                    Some((_, now_key, _)) if now_key == k => None,
                    _ => Some(format!("the keeper judged {}", l.lag.judged.as_deref().map_or("?".into(), short))),
                })
            }),
        };
        match self.opener.obligate(ob) {
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// `keeper-on-land`: a land starts the keeper at once.
struct OnLand {
    land: Held,
    conf: Conf,
    binds: Binds,
    key: Option<String>,
    /// (newest move, judged tip) -> (asks that found the unit busy, when to ask again).
    busy: HashMap<String, (u64, f64)>,
    /// The keys whose land the rejudge unit already took.
    rejudged: HashSet<String>,
}

impl OnLand {
    fn due(&mut self, lag: &Lag, now: f64) -> (Option<String>, Option<f64>) {
        if !self.conf.lag_enabled || !self.conf.start_on_land || lag.behind().is_none() {
            self.busy.clear();
            return (None, None);
        }
        let base = format!("{}/{}", lag.moves.last().map_or("", |m| m.1.as_str()), lag.judged.as_deref().unwrap_or("nothing"));
        let (tries, again) = self.busy.get(&base).copied().unwrap_or((0, 0.0));
        if again > 0.0 && now < again {
            return (None, Some(again));
        }
        (Some(format!("{base}#{tries}")), None)
    }
}

impl Body for OnLand {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let (key, again) = {
            let land = Arc::clone(&self.land);
            let l = hold(&land);
            self.due(&l.lag, now)
        };
        if let Some(a) = again {
            ctx.wake_in(crate::safe_duration_secs((a - now).max(0.0) + 0.001));
        }
        // Same as keeper-lag: a predicate that names no key forgets the last one (gen3 kernel._evaluate).
        let Some(key) = key else {
            self.key = None;
            return Outcome::Unchanged;
        };
        if self.key.as_ref() == Some(&key) {
            return Outcome::Unchanged;
        }
        self.key = Some(key.clone());
        let (base, tries) = key.rsplit_once('#').unwrap_or((key.as_str(), "0"));
        let woke = wake(&self.binds, &self.conf, &self.conf.keeper_unit, "the keeper's unit");
        self.busy.clear();
        if woke.contains(BUSY) {
            if self.conf.incremental_on_land && !self.rejudged.contains(base) {
                let again = wake(&self.binds, &self.conf, &self.conf.incremental_unit, "the keeper's rejudge unit");
                if !again.contains(BUSY) {
                    self.rejudged.clear();
                    self.rejudged.insert(base.to_string());
                }
            }
            let next = now + self.conf.on_land_retry_s;
            self.busy.insert(base.to_string(), (tries.parse::<u64>().unwrap_or(0) + 1, next));
            ctx.wake_in(crate::safe_duration_secs(self.conf.on_land_retry_s));
        }
        ctx.emit("rule.fired", &key, json!({"key": key, "woke": woke}));
        Outcome::Changed
    }
}

/// gen3 `owner_push`.
fn owner_push(binds: &Binds, conf: &Conf, b: &Breach) -> Answer {
    if !conf.lag_enabled {
        return Answer::Done("nothing started and the owner not pushed: bones.keeper_lag.enabled is off here".into());
    }
    let woke = wake(binds, conf, &conf.keeper_unit, "the keeper's unit");
    let since = b.args.get("since").and_then(Value::as_f64).unwrap_or(0.0);
    let now = secs(fleetd_bones::clock::utc_to_system_time(fleetd_bones::clock::now_utc()));
    let text = format!("The trunk keeper has not judged main for {} min ({}). {woke}.", ((now - since) / 60.0) as i64, b.why);
    Answer::Done(format!("{woke}; owner {}", if (binds.push)(&text) { "pushed" } else { "NOT pushed (no channel took it)" }))
}

pub(super) fn mount(bones: &Bones, land: &Held, conf: &Conf, binds: &Binds) -> Result<(), String> {
    let (pb, pc) = (binds.clone(), conf.clone());
    bones.remedy("owner-push", false, Box::new(move |b: &Breach| owner_push(&pb, &pc, b)))?;
    let lag = LagSub { land: Arc::clone(land), conf: conf.clone(), binds: binds.clone(), opener: bones.opener(), key: None };
    bones.mount(KEEPER_LAG, Mount { inputs: vec![Input::Job(SOURCE.into())], due_in: None, at_start: false, doc: "the oldest land the keeper has not judged, past keeper_lag.max_minutes, starts it and opens keeper-lag/<sha>".into(), body: Box::new(lag) })?;
    let on = OnLand { land: Arc::clone(land), conf: conf.clone(), binds: binds.clone(), key: None, busy: HashMap::new(), rejudged: HashSet::new() };
    bones.mount(KEEPER_ON_LAND, Mount { inputs: vec![Input::Job(SOURCE.into())], due_in: None, at_start: false, doc: "a land main took that the keeper has not judged starts the keeper's unit at once".into(), body: Box::new(on) })
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use crate::watch::Land;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Instant;

    fn mk_binds(root: &Path) -> Binds {
        Binds {
            tell: Arc::new(|_: &str, _: &str, _: &str| Ok(())),
            push: Arc::new(|_: &str| true),
            wake: Arc::new(|u: &str, _: u64| format!("started {u}")),
            fetch: Arc::new(|_: &Path, _: &str, _: u64| Ok(())),
            meter: None,
            proof_jobs: None,
            fleet_home: root.to_path_buf(),
            fab_home: root.join("fab"),
            release_root: None,
        }
    }

    fn run_once(tag: &str, job_id: &str, mk_body: impl FnOnce(&Bones, &Path) -> Box<dyn Body>) -> Outcome {
        let root = std::env::temp_dir().join(format!("fleetd-gates-lag-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bones = Bones::start(&root).unwrap();
        bones
            .remedy("owner-push", false, Box::new(|_: &Breach| Answer::Done("ok".into())))
            .unwrap();
        let body = mk_body(&bones, &root);
        bones
            .mount(
                job_id,
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: true,
                    doc: "hardening test".into(),
                    body,
                },
            )
            .unwrap();
        let began = Instant::now();
        let outcome = loop {
            if let Some(last) = bones.job(job_id).and_then(|j| j.last) {
                break last.outcome;
            }
            assert!(began.elapsed() < Duration::from_secs(5), "{job_id} did not run");
            std::thread::sleep(Duration::from_millis(10));
        };
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        outcome
    }

    #[test]
    fn lag_sub_does_not_panic_on_huge_move_timestamp() {
        let outcome = run_once("huge-move", KEEPER_LAG, |bones, root| {
            let mut l = Land::default();
            l.lag.pushed(1e30, &"a".repeat(40));
            Box::new(LagSub {
                land: Arc::new(Mutex::new(l)),
                conf: Conf::read(&|_| None),
                binds: mk_binds(root),
                opener: bones.opener(),
                key: None,
            })
        });
        assert_eq!(outcome, Outcome::Unchanged);
    }

    #[test]
    fn lag_sub_does_not_panic_on_overflowing_obligation_deadline() {
        let outcome = run_once("huge-deadline", KEEPER_LAG, |bones, root| {
            let mut l = Land::default();
            l.lag.pushed(100.0, &"b".repeat(40));
            let mut conf = Conf::read(&|_| None);
            conf.page_after_min = 1e19;
            Box::new(LagSub {
                land: Arc::new(Mutex::new(l)),
                conf,
                binds: mk_binds(root),
                opener: bones.opener(),
                key: None,
            })
        });
        assert_eq!(outcome, Outcome::Changed);
    }

    #[test]
    fn on_land_does_not_panic_on_huge_retry_deadline() {
        let outcome = run_once("on-land-huge", KEEPER_ON_LAND, |_bones, root| {
            let sha = "c".repeat(40);
            let mut l = Land::default();
            l.lag.pushed(100.0, &sha);
            let mut busy = HashMap::new();
            busy.insert(format!("{sha}/nothing"), (1, 1e30));
            Box::new(OnLand {
                land: Arc::new(Mutex::new(l)),
                conf: Conf::read(&|_| None),
                binds: mk_binds(root),
                key: None,
                busy,
                rejudged: HashSet::new(),
            })
        });
        assert_eq!(outcome, Outcome::Unchanged);
    }

    #[test]
    fn fetch_does_not_panic_on_infinite_interval() {
        let outcome = run_once("fetch-inf", FETCH, |_bones, root| {
            let mut conf = Conf::read(&|_| None);
            conf.lag_enabled = false;
            conf.fetch_every_s = f64::INFINITY;
            Box::new(Fetch {
                land: Arc::new(Mutex::new(Land::default())),
                conf,
                binds: mk_binds(root),
            })
        });
        assert_eq!(outcome, Outcome::Unchanged);
    }

    /// ledger/duty5.jsonl timer:ci_trunk_attribution: the attribution pass runs on a clock of its own
    /// (keeper_lag.attribute_every), never only when a verdict pass happens to wake it; a refused start reads Failed.
    #[test]
    fn the_attribution_tick_starts_the_attribution_unit_on_its_clock() {
        let conf = Conf::read(&|k| (k == "keeper_lag.attribute_every").then(|| json!("2m")));
        assert_eq!(conf.attribute_every_s, 120.0);
        assert_eq!(Conf::read(&|k| (k == "keeper_lag.attribute_every").then(|| json!("bogus"))).attribute_every_s, 300.0);
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&asked);
        let outcome = run_once("attribute", ATTRIBUTE, move |_bones, root| {
            let mut binds = mk_binds(root);
            binds.wake = Arc::new(move |u: &str, _: u64| {
                seen.lock().unwrap().push(u.to_owned());
                format!("started the keeper unit {u}")
            });
            Box::new(Attribute { conf: Conf::read(&|_| None), binds })
        });
        assert_eq!(outcome, Outcome::Unchanged);
        assert_eq!(*asked.lock().unwrap(), [crate::keeper::wake::ATTRIBUTION_SERVICE]);
        let refused = run_once("attribute-refused", ATTRIBUTE, |_bones, root| {
            let mut binds = mk_binds(root);
            binds.wake = Arc::new(|u: &str, _: u64| format!("REFUSED: starting {u}: no such unit"));
            Box::new(Attribute { conf: Conf::read(&|_| None), binds })
        });
        assert!(matches!(refused, Outcome::Failed(ref why) if why.contains("REFUSED")), "{refused:?}");
    }
}
