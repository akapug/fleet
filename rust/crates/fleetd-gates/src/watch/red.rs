//! Main red -> an obligation on its owner -> the keeper's revert (gen3 fleetd/bones/land.py `mount` at a8e73dcfbc).
//!
//!   sub `red-episode`    each OPEN keeper episode opens `fix-red/<culprit>@<routed_at>` on the episode's seat, due at its fix
//!                        window's end plus `bones.red.keeper_grace_min`, discharged when the keeper closes it; on breach
//!                        remedy `keeper` wakes the keeper's attribution unit (the pass whose converge reverts; the verdict
//!                        unit has no converge) and pages the escalation seat, once.
//!   sub `main-red`       main red for `bones.red.after_min` with no OPEN episode: an episode the keeper closed is named in one
//!                        keyed post; none opens `attribute-red/<tip>` on the escalation seat (remedy `page`) and posts it.
//!   sub `main-unknown`   main's own verdict UNKNOWN for `bones.unknown.after_min`: one keyed page per UNKNOWN run.
//!
//! Each fires once per new key of the fold (gen3 kernel `_evaluate`: a key equal to the last one fired fires nothing), and
//! is re-read at the instant its key comes due.

use super::{deliver, escalation, open_episodes, run_episodes, Binds, Conf, Held, Land, OPEN, SOURCE};
use crate::keeper::mainstate::{self, Lands};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::{clock_hm, secs, Answer, Breach, Obligation};
use fleetd_bones::land_passes::{lands_past, main_green, main_red_run, main_unknown_run};
use fleetd_bones::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;

pub const RED_EPISODE: &str = "timer:kernel:sub:red-episode";
pub const MAIN_RED: &str = "timer:kernel:sub:main-red";
pub const MAIN_UNKNOWN: &str = "timer:kernel:sub:main-unknown";

fn short(s: &str) -> String {
    s.chars().take(12).collect()
}

fn s(e: &Map<String, Value>, k: &str) -> String {
    e.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// gen3 `current_green`: the newest verdict when it is green and the one owner grades it fresh, else None.
pub fn current_green(land: &Land, fab_home: &Path, now: f64) -> Option<String> {
    let row = main_green(&land.main)?;
    let bounds = crate::keeper::conf::Conf::read(fab_home).freshness_bounds();
    let lands = match lands_past(Some(&land.lands), row) {
        Ok(n) => Lands::Count(n as u64),
        Err(why) => Lands::Unread(why),
    };
    let judged = super::freshness_judged(&land.main, row);
    (mainstate::freshness(&judged, now, Some(&bounds), &lands).state == "fresh").then(|| row.tip.clone().unwrap_or_default())
}

/// What every sub here shares: the fold, the settings, the binds and the key it last fired.
struct Sub {
    land: Held,
    conf: Conf,
    binds: Binds,
    opener: Opener,
    key: Option<String>,
    /// The main timeline `main-red` last evaluated. An episode-only fold leaves it unchanged, so that
    /// subscription does not take a new phase key (gen3 subscribes it to `main` alone).
    main_stamp: Option<String>,
    which: Which,
}

/// Identity of the published timeline. Episode folds do not touch it.
fn main_stamp(l: &Land) -> String {
    match l.main.published.last() {
        Some(r) => format!("{}:{}:{}:{}:{}", l.main.published.len(), r.at.to_bits(), r.red, r.colour, r.tip.as_deref().unwrap_or("")),
        None => "0".into(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Episode,
    Red,
    Unknown,
}

impl Sub {
    /// (key, when to look again) of this sub's predicate (gen3 `open_ids`, `red_for`, `unknown_for`).
    fn due(&self, l: &Land, now: f64) -> (Option<String>, Option<f64>) {
        match self.which {
            Which::Episode => {
                let ids: Vec<String> = open_episodes(l).iter().map(|e| s(e, "id")).collect();
                ((!ids.is_empty()).then(|| ids.join(" ")), None)
            }
            Which::Red => {
                let Some((since, tip)) = main_red_run(&l.main) else { return (None, None) };
                let due = since + self.conf.red_after_min * 60.0;
                if now < due {
                    return (None, Some(due));
                }
                let tip = tip.unwrap_or_default();
                let covered = run_episodes(l, since, &tip);
                let phase = if covered.iter().any(|e| s(e, "state") == OPEN) { "open" } else if covered.is_empty() { "none" } else { "closed" };
                (Some(format!("{tip}/{phase}")), None)
            }
            Which::Unknown => {
                let Some((since, _, _)) = main_unknown_run(&l.main) else { return (None, None) };
                let Some(after) = self.conf.unknown_after_min else { return (None, None) };
                let due = since + after as f64 * 60.0;
                if now >= due { (Some(format!("{}", since as i64)), None) } else { (None, Some(due)) }
            }
        }
    }

    fn fire(&self, l: &Land, key: &str, now: f64) -> Result<(), String> {
        match self.which {
            Which::Episode => self.obligate_open(l, now),
            Which::Red => self.red(l, key, now),
            Which::Unknown => self.unknown(l, key, now),
        }
    }

    /// gen3 `obligate_open`.
    fn obligate_open(&self, l: &Land, now: f64) -> Result<(), String> {
        let seat = escalation(&self.binds.fab_home);
        let mut failed = Vec::new();
        for e in open_episodes(l) {
            let (eid, culprit) = (s(e, "id"), s(e, "culprit"));
            let deadline = e.get("deadline").and_then(Value::as_f64).filter(|d| d.is_finite() && *d != 0.0).unwrap_or(now);
            let tests: Vec<&str> = e.get("tests").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            let subject = Some(s(e, "subject")).filter(|x| !x.is_empty()).unwrap_or_else(|| short(&culprit));
            let claim = e.get("claim_key").and_then(Value::as_str).filter(|c| !c.is_empty());
            let owner = e.get("seat").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_owned);
            let (land, id) = (Arc::clone(&self.land), eid.clone());
            let ob = Obligation {
                id: format!("fix-red/{}", eid.replacen(&culprit, &short(&culprit), 1)),
                owner: owner.clone().or_else(|| seat.clone()).unwrap_or_else(|| "unowned".into()),
                deadline: crate::safe_system_time(deadline + self.conf.red_grace_min * 60.0),
                remedy: "keeper".into(),
                args: json!({"episode": eid, "seat": seat, "owner": owner, "row": claim}),
                why: format!("{} red from {subject}; the keeper's window ends {}{}", tests.join(" "), clock_hm(Some(deadline)),
                    claim.map_or(String::new(), |c| format!("; row {c}"))),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(SOURCE.into())],
                discharge: Box::new(move |_| Ok(closed(&hold(&land), &id))),
            };
            if let Err(why) = self.opener.obligate(ob) {
                failed.push(why);
            }
        }
        if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
    }

    /// gen3 `fire` of `main-red`.
    fn red(&self, l: &Land, key: &str, now: f64) -> Result<(), String> {
        let tip = key.split('/').next().unwrap_or_default().to_string();
        let Some((since, _)) = main_red_run(&l.main) else { return Ok(()) };
        let covered = run_episodes(l, since, &tip);
        let seat = escalation(&self.binds.fab_home);
        let who = seat.clone().unwrap_or_else(|| "None".into());
        if !covered.is_empty() {
            if covered.iter().any(|e| s(e, "state") == OPEN) {
                return Ok(());
            }
            let mut seats: Vec<String> = covered.iter().map(|e| Some(s(e, "seat")).filter(|x| !x.is_empty()).unwrap_or_else(|| "-".into())).collect();
            seats.sort();
            seats.dedup();
            let named: Vec<String> = covered.iter().map(|e| format!("{}@{}", short(&Some(s(e, "culprit")).filter(|c| !c.is_empty()).unwrap_or_else(|| "?".into())), Some(s(e, "seat")).filter(|x| !x.is_empty()).unwrap_or_else(|| "-".into()))).collect();
            let ended = covered.iter().map(|e| e.get("deadline").and_then(Value::as_f64).filter(|d| d.is_finite() && *d != 0.0).unwrap_or(now)).fold(f64::MIN, f64::max);
            let claim = covered.last().and_then(|e| e.get("curing")).filter(|c| c.is_object())
                .map(|c| format!(", claim {}", short(c.get("sha").and_then(Value::as_str).unwrap_or("?")))).unwrap_or_default();
            let text = format!("[ACT] @{who} {} main is still red since {} (first red verdict {}) and the keeper attributed it to {} (its window ended {}){claim}. No culprit is missing: read the recorded episode, do not open a second cure. fleet q episodes",
                seats.join(" "), clock_hm(Some(since)), short(&tip), named.join(" "), clock_hm(Some(ended)));
            return deliver(&self.binds.tell, seat.as_deref(), &text, &format!("bones/main-red/{tip}"));
        }
        let deadline = since + self.conf.unattributed_after_min * 60.0;
        let (land, fab) = (Arc::clone(&self.land), self.binds.fab_home.clone());
        let id = format!("attribute-red/{}", short(&tip));
        let ob = Obligation {
            id: id.clone(),
            owner: seat.clone().unwrap_or_else(|| "unowned".into()),
            deadline: crate::safe_system_time(deadline),
            remedy: "page".into(),
            args: json!({"tip": tip, "seat": seat}),
            why: format!("main red since {} at {}, not attributed", clock_hm(Some(since)), short(&tip)),
            keep_breached: false,
            revisable: None,
            inputs: vec![Input::Job(SOURCE.into())],
            discharge: Box::new(move |t| Ok(attributed(&hold(&land), &fab, secs(t)))),
        };
        self.opener.obligate(ob)?;
        let text = format!("[ACT] @{who} main has been red since {} (first red verdict {}) and the keeper has named no culprit. Obligation {id}: green or attributed by {}, else a page. fleet q main / fleet q episodes",
            clock_hm(Some(since)), short(&tip), clock_hm(Some(deadline)));
        deliver(&self.binds.tell, seat.as_deref(), &text, &format!("bones/main-red/{tip}"))
    }

    /// gen3 `unknown_fire`.
    fn unknown(&self, l: &Land, key: &str, now: f64) -> Result<(), String> {
        let Some((since, tip, why)) = main_unknown_run(&l.main) else { return Ok(()) };
        let seat = escalation(&self.binds.fab_home);
        let text = format!("[ACT] @{} main has read UNKNOWN since {} ({}, past one trunk keeper cycle, bones.unknown.after_min {}) on {}: {}. The keeper's verdict did not end green or red within one extra run, so the release waits on the keeper, not on release lag. fab ci trunk",
            seat.as_deref().unwrap_or("None"), clock_hm(Some(since)), fleetd_infra::time::pk_span(now - since), self.conf.unknown_after_min.unwrap_or(0),
            short(tip.as_deref().unwrap_or("?")), why.unwrap_or_else(|| "no reason recorded".into()));
        deliver(&self.binds.tell, seat.as_deref(), &text, &format!("bones/main-unknown/{key}"))
    }
}

/// gen3 `closed`: the keeper's words for an episode it closed, or None while it is OPEN.
fn closed(l: &Land, id: &str) -> Option<String> {
    let cur = l.episodes.get(id)?;
    let clip = |k: &str, n: usize| s(cur, k).chars().take(n).collect::<String>();
    let or_q = |k: &str| Some(s(cur, k)).filter(|x| !x.is_empty()).map_or("?".into(), |x| short(&x));
    match cur.get("state").and_then(Value::as_str) {
        None | Some(OPEN) => None,
        Some("FIXED") => Some(format!("the keeper read it fixed on main {}", or_q("fixed_on"))),
        Some("REVERTED") => Some(format!("the keeper reverted it as {}", or_q("revert"))),
        Some("GONE") => Some(format!("the keeper found its tests deleted from the tree, not fixed: {}", clip("why", 160))),
        Some("UNKNOWN") => Some(format!("the keeper no longer saw its reds; {}", clip("why", 160))),
        Some(st) => Some(format!("the keeper closed it {st} and handed it to @{}: {}", cur.get("seat").and_then(Value::as_str).unwrap_or("None"), clip("why", 160))),
    }
}

/// gen3 `discharged` of `attribute-red`: a current green, or the keeper attributing the run.
fn attributed(l: &Land, fab_home: &Path, now: f64) -> Option<String> {
    if let Some(tip) = current_green(l, fab_home, now) {
        return Some(format!("main green at {}", short(&tip)));
    }
    let (since, tip) = main_red_run(&l.main)?;
    run_episodes(l, since, tip.as_deref().unwrap_or_default()).last().map(|e| format!("the keeper attributed it to {}", short(&s(e, "culprit"))))
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let land = Arc::clone(&self.land);
        let l = hold(&land);
        let stamp = main_stamp(&l);
        let (key, wake) = self.due(&l, now);
        if let Some(w) = wake {
            ctx.wake_in(crate::safe_duration_secs((w - now).max(0.0) + 0.001));
        }
        // gen3 land.py:1690-1691: main-red is on the `main` projection. A close with no new verdict folds
        // `episodes` and does not re-evaluate, so the phase key must not move on an episode-only source run.
        if self.which == Which::Red && self.key.is_some() && self.main_stamp.as_deref() == Some(stamp.as_str()) {
            return Outcome::Unchanged;
        }
        // gen3 kernel._evaluate: a predicate that names no key forgets the last one, so the same key fires
        // again after the condition goes false (a green, then red at the same tip).
        let Some(key) = key else {
            self.key = None;
            if self.which == Which::Red {
                self.main_stamp = Some(stamp);
            }
            return Outcome::Unchanged;
        };
        if self.key.as_ref() == Some(&key) {
            return Outcome::Unchanged;
        }
        self.key = Some(key.clone());
        if self.which == Which::Red {
            self.main_stamp = Some(stamp);
        }
        ctx.emit("rule.fired", &key, json!({"key": key}));
        match self.fire(&l, &key, now) {
            Ok(()) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// gen3 `page`: the escalation seat told an `attribute-red` obligation breached.
fn page(tell: &super::Tell, b: &Breach) -> Answer {
    let seat = b.args.get("seat").and_then(Value::as_str);
    let text = format!("[ACT] @{} {} breached ({}): main is still not green.", seat.unwrap_or("None"), b.id, b.why);
    Answer::Done(match deliver(tell, seat, &text, &format!("bones/breach/{}", b.id)) {
        Ok(()) => format!("paged {}", seat.unwrap_or("None")),
        Err(why) => format!("page undelivered: {why}"),
    })
}

/// gen3 `keeper`: wake the keeper's converge pass and page the escalation seat once. gen3 woke keeper_lag.unit, the
/// verdict pass, which converges nothing: on 12-11 this breach (09:27:38) started fab-ci-trunk.service, it read "nothing
/// owed" and the 4a1201f40c episode stayed OPEN. The attribution unit is the pass that converges.
fn keeper(binds: &Binds, conf: &Conf, b: &Breach) -> Answer {
    let woke = super::lag::wake(binds, conf, &conf.attribution_unit, "the keeper's attribution unit");
    let (seat, owner) = (b.args.get("seat").and_then(Value::as_str), b.args.get("owner").and_then(Value::as_str));
    let also = owner.filter(|o| Some(*o) != seat).map_or(String::new(), |o| format!(" @{o}"));
    let text = format!("[ACT] @{}{also} {}: the keeper's red episode is still OPEN past its fix window and grace ({}). {woke}. fleet q episodes",
        seat.unwrap_or("None"), b.id, b.why);
    let said = match deliver(&binds.tell, seat, &text, &format!("bones/breach/{}", b.id)) {
        Ok(()) => format!("paged {}", seat.unwrap_or("None")),
        Err(why) => format!("page undelivered: {why}"),
    };
    Answer::Done(format!("{woke}; {said}"))
}

pub(super) fn mount(bones: &Bones, land: &Held, conf: &Conf, binds: &Binds) -> Result<(), String> {
    let tell = Arc::clone(&binds.tell);
    bones.remedy("page", true, Box::new(move |b: &Breach| page(&tell, b)))?;
    let (kb, kc) = (binds.clone(), conf.clone());
    bones.remedy("keeper", true, Box::new(move |b: &Breach| keeper(&kb, &kc, b)))?;
    for (id, which, doc) in [
        (RED_EPISODE, Which::Episode, "each OPEN keeper episode opens fix-red/<episode> on its seat"),
        (MAIN_RED, Which::Red, "main red past bones.red.after_min with no OPEN episode opens attribute-red/<tip>"),
        (MAIN_UNKNOWN, Which::Unknown, "main UNKNOWN past bones.unknown.after_min pages the escalation seat once per run"),
    ] {
        let body = Sub { land: Arc::clone(land), conf: conf.clone(), binds: binds.clone(), opener: bones.opener(), key: None, main_stamp: None, which };
        bones.mount(id, Mount { inputs: vec![Input::Job(SOURCE.into())], due_in: None, at_start: false, doc: doc.into(), body: Box::new(body) })?;
    }
    Ok(())
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use fleetd_bones::land_passes::JudgedRow;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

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

    fn open_episode(id: &str, culprit: &str, deadline: f64) -> Map<String, Value> {
        json!({
            "id": id,
            "state": OPEN,
            "culprit": culprit,
            "deadline": deadline,
            "tests": ["t1"],
            "seat": "alice",
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn obligate_open_does_not_panic_on_extreme_episode_deadlines() {
        let root = std::env::temp_dir().join(format!("fleetd-gates-red-ob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bones = Bones::start(&root).unwrap();
        bones
            .remedy("keeper", true, Box::new(|_: &Breach| Answer::Done("ok".into())))
            .unwrap();
        let mut l = Land::default();
        l.episodes.insert("ep1@1".into(), open_episode("ep1@1", &"a".repeat(40), 1e19));
        l.episodes.insert("ep2@2".into(), open_episode("ep2@2", &"b".repeat(40), 1e30));
        let held = Arc::new(Mutex::new(Land::default()));
        let mut sub = Sub {
            land: Arc::clone(&held),
            conf: Conf::read(&|_| None),
            binds: mk_binds(&root),
            opener: bones.opener(),
            key: None,
            main_stamp: None,
            which: Which::Episode,
        };
        assert!(sub.obligate_open(&l, 1_700_000_000.0).is_ok());

        let mut l_inf = Land::default();
        l_inf.episodes.insert("ep3@3".into(), open_episode("ep3@3", &"c".repeat(40), 1_700_000_000.0));
        sub.conf.red_grace_min = f64::INFINITY;
        assert!(sub.obligate_open(&l_inf, 1_700_000_000.0).is_ok());

        let mut l_nan = Land::default();
        l_nan.episodes.insert("ep4@4".into(), open_episode("ep4@4", &"d".repeat(40), 1_700_000_000.0));
        sub.conf.red_grace_min = f64::NAN;
        assert!(sub.obligate_open(&l_nan, 1_700_000_000.0).is_ok());

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn main_red_sub_does_not_panic_on_huge_wake_delay() {
        let root = std::env::temp_dir().join(format!("fleetd-gates-red-wake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bones = Bones::start(&root).unwrap();
        let mut l = Land::default();
        l.main.published.push(JudgedRow {
            at: 1e30,
            published_at: Some(1e30),
            tip: Some("a".repeat(40)),
            main_tip: None,
            colour: "RED".into(),
            provenance: None,
            modules: Some(1),
            red: 1,
            unread: 0,
            stale: false,
            gap: false,
            why: None,
            run_since: Some(1e30),
            run_tip: None,
            reds: Vec::new(),
            charge: None,
        });
        let sub = Sub {
            land: Arc::new(Mutex::new(l)),
            conf: Conf::read(&|_| None),
            binds: mk_binds(&root),
            opener: bones.opener(),
            key: None,
            main_stamp: None,
            which: Which::Red,
        };
        bones
            .mount(
                MAIN_RED,
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: true,
                    doc: "hardening test".into(),
                    body: Box::new(sub),
                },
            )
            .unwrap();
        let began = Instant::now();
        let outcome = loop {
            if let Some(last) = bones.job(MAIN_RED).and_then(|j| j.last) {
                break last.outcome;
            }
            assert!(began.elapsed() < Duration::from_secs(5), "{MAIN_RED} did not run");
            std::thread::sleep(Duration::from_millis(10));
        };
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(outcome, Outcome::Unchanged);
    }

    /// 12-11 09:27:38: the fix-red breach of the 4a1201f40c episode woke fab-ci-trunk.service, the verdict pass, which
    /// converges nothing; it read "nothing owed" and the episode stayed OPEN. The remedy wakes the pass that converges.
    #[test]
    fn the_fix_red_breach_wakes_the_attribution_unit_whose_converge_reverts() {
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut binds = mk_binds(&std::env::temp_dir());
        let seen = Arc::clone(&asked);
        binds.wake = Arc::new(move |u: &str, _: u64| {
            seen.lock().unwrap().push(u.to_owned());
            format!("started {u}")
        });
        let args = json!({"seat": "cred-steward-seat-next"});
        let breach = Breach { id: "fix-red/4a1201f40ca9@1797008246", owner: "cred-steward-seat-next", args: &args, why: "past window" };
        let Answer::Done(said) = keeper(&binds, &Conf::read(&|_| None), &breach) else { panic!("the keeper remedy answered no Done") };
        assert_eq!(*asked.lock().unwrap(), [crate::keeper::wake::ATTRIBUTION_SERVICE]);
        assert!(said.contains("fab-ci-trunk-attribution.service"), "{said}");
    }
}
