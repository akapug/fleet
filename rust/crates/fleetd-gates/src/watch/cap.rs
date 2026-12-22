
use super::{holding_episodes, Binds, Conf, Held, Land, SOURCE};
use crate::keeper::mainstate::{self, Lands};
use crate::land::lander::redcap::{red_cap_door, Door};
use crate::land::lander::{redread, Lander};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::land_passes::{lands_past, JudgedRow};
use fleetd_bones::{Bones, Mounter};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const PASS: &str = "timer:pass:landmeter";
const CAP: &str = "timer:kernel:sub:landmeter-cap";
const DAY: f64 = 86_400.0;

/// The meter's pass at a checkout and an instant: None, or why it did not keep or publish (the land service's
/// `LandDuty::meter_pass`, bound by the front).
/// `ProofJob`s are this pass's Fab job read (the same the lands projection publishes), or None when it did not read.
pub type MeterPass = Arc<dyn Fn(&Path, f64, Option<&[super::lands::ProofJob]>) -> Option<String> + Send + Sync>;

struct Pass {
    land: Held,
    every: Duration,
    retain_s: f64,
    meter: MeterPass,
    proof_jobs: Option<super::lands::ProofJobsRead>,
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(self.every);
        let Some(w) = hold(&self.land).where_.clone() else { return Outcome::Unchanged };
        let now = secs(ctx.now);
        let jobs = match &self.proof_jobs {
            Some(read) => read(now - self.retain_s),
            None => Err("no Fab job reader is bound to the land meter".into()),
        };
        let meter_err = (self.meter)(&w.repo, now, jobs.as_ref().ok().map(Vec::as_slice));
        hold(&self.land).meter_published = Some(super::lands::PublishedMeter { at: now, jobs: Arc::new(jobs) });
        match meter_err {
            None => Outcome::Changed,
            Some(why) => Outcome::Failed(why),
        }
    }
}

/// Mounted with the checkout's other jobs (watch.rs `mount_land`): at once, then on each run-record row and every
/// `land.meter.every_s`. A front that binds no meter mounts none.
pub(super) fn mount_pass(m: &Mounter, land: &Held, conf: &Conf, binds: &Binds, w: &super::Where) -> Result<(), String> {
    let Some(meter) = binds.meter.clone() else { return Ok(()) };
    hold(land).meter_mounted = true;
    let body = Pass {
        land: Arc::clone(land),
        every: fleetd_infra::time::safe_duration_secs(conf.meter_every_s),
        retain_s: conf.retain_s,
        meter,
        proof_jobs: binds.proof_jobs.clone(),
    };
    let doc = "the land meter's pass over the measured checkout: its records, band filings and published report".into();
    m.mount(PASS, Mount { inputs: vec![Input::Ledger(w.land_runs.clone())], due_in: Some(Duration::ZERO), at_start: false, doc, body: Box::new(body) })
}

fn red_span(rows: &[&JudgedRow], start: f64, end: f64) -> (f64, f64) {
    let (mut red, mut covered) = (0.0, 0.0);
    for (i, v) in rows.iter().enumerate() {
        let next = rows.get(i + 1).map_or(end, |n| n.at);
        let span = (next.min(end) - v.at.max(start)).max(0.0);
        covered += span;
        if v.red > 0 {
            red += span;
        }
    }
    (red, covered)
}

fn cleared(rows: &[&JudgedRow]) -> Value {
    let Some(i) = rows.iter().rposition(|v| v.red > 0) else { return Value::Null };
    if i == rows.len() - 1 {
        return json!({"state": "red", "at": rows[i].at});
    }
    match rows[i + 1..].iter().find(|v| !v.stale && v.unread == 0 && v.red == 0) {
        Some(g) => json!({"state": "green", "at": g.at}),
        None => json!({"state": "unjudged", "at": rows[i].at}),
    }
}

struct Cap {
    land: Held,
    conf: Conf,
    binds: Binds,
    claims: Lander,
    written: Option<Value>,
    recovery: Option<(String, String, &'static str)>,
}

impl Cap {
    fn new(land: Held, conf: Conf, binds: Binds, global: &Path) -> Self {
        // The front's LandDuty binding: one global dir's book, for both.
        let claims = Lander::new(&binds.fleet_home, &binds.fab_home).with_claims_root(global);
        Self { land, conf, binds, claims, written: None, recovery: None }
    }

    fn current(&mut self, l: &Land, now: f64) -> &'static str {
        let Some(last) = l.main.history.last().filter(|v| !v.gap) else { return "UNKNOWN" };
        let snapshot = l.snapshot.as_ref();
        let mut verdict = last.clone();
        if last.stale {
            let held = snapshot.and_then(|s| s.get("judged")).filter(|j| j.is_object());
            let view = held.map(|h| mainstate::view(Some(h), None, None)).unwrap_or_default();
            let stale = view.get("stale") == Some(&json!(true));
            if !stale && view.get("colour").and_then(Value::as_str) == Some("RED") {
                return "red";
            }
            if stale || view.get("colour").and_then(Value::as_str) != Some("GREEN") {
                return "UNKNOWN";
            }
            verdict.red = 0;
            verdict.unread = 0;
            verdict.at = view.get("at").and_then(Value::as_f64).unwrap_or(verdict.at);
            verdict.tip = view.get("tip").and_then(Value::as_str).map(str::to_owned);
        }
        if verdict.red == 0 {
            if verdict.unread > 0 {
                return "UNKNOWN";
            }
            let lands = match lands_past(Some(&l.lands), last) {
                Ok(n) => Lands::Count(n as u64),
                Err(why) => Lands::Unread(why),
            };
            let judged = super::freshness_judged(&l.main, &verdict);
            let bounds = crate::keeper::conf::Conf::read(&self.binds.fab_home).freshness_bounds();
            let state = mainstate::freshness(&judged, now, Some(&bounds), &lands).state;
            let running = snapshot.and_then(|s| s.get("running"));
            let grace = matches!(state, "stale" | "unknown") && mainstate::in_flight(running, verdict.tip.as_deref(), verdict.at, now);
            return if state == "fresh" || grace { "green" } else { "UNKNOWN" };
        }
        let (Some(tip), Some(snap)) = (l.current_tip.clone(), snapshot) else { return "red" };
        let identity = format!("{}|{:?}|{}|{}|{:?}", verdict.at, verdict.tip, verdict.red, verdict.unread, l.record_stamp);
        if let Some((t, id, colour)) = &self.recovery {
            if *t == tip && *id == identity {
                return colour;
            }
        }
        let colour = self.cured(l, snap, &verdict, &tip);
        if colour != "UNKNOWN" {
            self.recovery = Some((tip, identity, colour));
        }
        colour
    }

    fn cured(&self, l: &Land, snap: &Map<String, Value>, verdict: &JudgedRow, tip: &str) -> &'static str {
        let Some(judged) = snap.get("judged").filter(|j| j.is_object()) else { return "red" };
        let ids: Option<Vec<&str>> = judged.get("red").and_then(Value::as_array).and_then(|a| a.iter().map(|t| t.as_str().filter(|s| !s.is_empty())).collect());
        let prefix = verdict.tip.as_deref().unwrap_or("");
        let unread = judged.get("unread").is_some_and(|u| u.as_array().is_some_and(|a| !a.is_empty()) || u.as_u64().is_some_and(|n| n > 0));
        let Some(ids) = ids.filter(|ids| !unread && ids.len() as u64 == verdict.red && judged.get("sha").and_then(Value::as_str).is_some_and(|s| s.starts_with(prefix))) else {
            return "red";
        };
        let ids: std::collections::BTreeSet<&str> = ids.into_iter().collect();
        if ids.len() as u64 != verdict.red {
            return "red";
        }
        let mut by_test: std::collections::BTreeMap<&str, &Map<String, Value>> = std::collections::BTreeMap::new();
        let routed = |e: &Map<String, Value>| e.get("routed_at").and_then(Value::as_f64).unwrap_or(0.0);
        for e in l.episodes.values() {
            for t in e.get("tests").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                if ids.contains(t) && by_test.get(t).is_none_or(|have| routed(e) >= routed(have)) {
                    by_test.insert(t, e);
                }
            }
        }
        let closed_after = |e: &Map<String, Value>| e.get("closed_at").and_then(Value::as_f64).is_some_and(|c| c >= verdict.at);
        if by_test.len() != ids.len() || by_test.values().any(|e| e.get("state").and_then(Value::as_str) != Some("FIXED") || !closed_after(e)) {
            return "red";
        }
        let fixes: std::collections::BTreeSet<&str> = by_test.values().map(|e| e.get("fixed_on").and_then(Value::as_str).unwrap_or("")).collect();
        let hex = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !fixes.iter().all(|s| hex(s)) || !hex(tip) {
            return "red";
        }
        let Some(w) = l.where_.as_ref() else { return "UNKNOWN" };
        let not_tip = format!("^{tip}");
        let mut args: Vec<&str> = vec!["rev-list"];
        args.extend(fixes.iter().copied());
        args.push(&not_tip);
        let ran = crate::land::git::run(&w.repo, &args, Duration::from_secs(self.conf.git_timeout_s), &[]);
        match (ran.ok(), ran.out.trim().is_empty()) {
            (false, _) => "UNKNOWN",
            (true, true) => "cured on main",
            (true, false) => "red",
        }
    }

    fn judge(&mut self, now: f64) -> Option<Value> {
        let land = Arc::clone(&self.land);
        let l = hold(&land);
        let w = l.where_.clone()?;
        let repo = crate::land::lander::project_identity(&w.repo);
        let limit = self.conf.red_cap;
        let mut rows: Vec<&JudgedRow> = l.main.published.iter().filter(|v| !v.gap && v.published_at.is_some()).collect();
        rows.sort_by(|a, b| a.at.total_cmp(&b.at));
        let (red_s, covered_s) = red_span(&rows, now - DAY, now);
        let covered_days = covered_s / DAY;
        let mins = (covered_days > 0.0).then(|| (red_s / 60.0 / covered_days.max(1.0) * 10.0).round() / 10.0);
        let day_breached = mins.map(|m| m > limit as f64);
        let current = if day_breached == Some(true) { self.current(&l, now) } else { "not over cap" };
        let breached = if day_breached == Some(true) && matches!(current, "green" | "cured on main") { Some(false) } else { day_breached };
        let why = match mins {
            None => l.why.clone().unwrap_or_else(|| "no trunk keeper publication for this repo in the keeper's record or verdict ledger".into()),
            Some(m) => format!(
                "main red {m:.0} min in the last 24 h ({:.1} h covered) on {repo}, cap land.red_minutes_cap_per_day {limit}; current keeper: {current}",
                covered_s / 3600.0
            ),
        };
        let episodes: Vec<Value> = if breached == Some(true) {
            let mut eps: Vec<Value> = holding_episodes(&l).into_iter().map(|e| Value::Object(e.clone())).collect();
            let judged = l.snapshot.as_ref().and_then(|s| s.get("judged")).and_then(Value::as_object);
            eps.extend(redread::owed_episode(judged, &eps));
            eps
        } else {
            Vec::new()
        };
        let (unread, enrolled) = if breached != Some(true) || l.snapshot.is_some() {
            (None, true)
        } else {
            let path = w.keeper_record.display();
            if w.keeper_record.exists() { (Some(format!("the keeper record {path} has not read yet")), true) } else { (Some(format!("no keeper record at {path}")), false) }
        };
        let cleared = cleared(&rows);
        drop(l);
        let owners = redread::claim_owners(&episodes, &self.claims, Some(&w.repo));
        let visible = if owners.is_empty() { &episodes } else { &owners };
        let refs: Vec<&Value> = visible.iter().collect();
        let Door { halts, word, reason, owned } = red_cap_door(breached, &refs, unread.as_deref(), enrolled, Some(&repo));
        let owned: Vec<String> = owned
            .iter()
            .map(|e| {
                let culprit: String = e.get("culprit").and_then(Value::as_str).filter(|c| !c.is_empty()).unwrap_or("?").chars().take(12).collect();
                format!("{culprit} @{}", e.get("seat").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| e.get("seat").map(Value::to_string).unwrap_or_default()))
            })
            .collect();
        let last_min = self.conf.meter_last_min as i64;
        let last = if last_min % 60 == 0 { format!("{}h", last_min / 60) } else { format!("{last_min}m") };
        let mut cap = Map::new();
        for (k, v) in [
            ("breached", json!(breached)),
            ("red_min", json!(mins)),
            ("cap", json!(limit)),
            ("at", json!(now)),
            ("why", json!(why)),
            ("repo", json!(repo)),
            ("current", json!(current)),
            ("measured_at", json!(now)),
            ("halts", json!(halts)),
            ("door", json!(word)),
            ("door_why", json!(reason)),
            ("owned", json!(owned)),
            ("cleared", cleared),
            ("last", json!(last)),
        ] {
            cap.insert(k.into(), v);
        }
        Some(Value::Object(cap))
    }
}

impl Body for Cap {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(self.conf.meter_every_s));
        self.keep(secs(ctx.now))
    }
}

impl Cap {
    /// One pass at `now`: the answer judged and kept in land-red-cap.json.
    fn keep(&mut self, now: f64) -> Outcome {
        let Some(cap) = self.judge(now) else { return Outcome::Unchanged };
        let fact = |c: &Value| ["breached", "red_min", "cap", "repo", "current", "halts"].map(|k| c.get(k).cloned().unwrap_or(Value::Null));
        let same = self.written.as_ref().is_some_and(|w| fact(w) == fact(&cap));
        let path = self.binds.fleet_home.join("_global").join(".state").join("land-red-cap.json");
        let bytes = fleetd_infra::pyjson::dumps_value(&cap, None, true);
        let kept = path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| e.to_string()).and_then(|()| {
            fleetd_infra::fs::replace_atomic(&path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).map_err(|e| e.to_string())
        });
        match kept {
            Ok(()) => {
                self.written = Some(cap);
                if same { Outcome::Unchanged } else { Outcome::Changed }
            }
            Err(why) => Outcome::Failed(format!("{}: {why}", path.display())),
        }
    }
}

pub(super) fn mount(bones: &Bones, land: &Held, conf: &Conf, binds: &Binds) -> Result<(), String> {
    let body = Cap::new(Arc::clone(land), conf.clone(), binds.clone(), bones.state_root());
    let doc = "land.red_minutes_cap_per_day judged from the keeper's verdicts, written to land-red-cap.json each pass".into();
    bones.mount(CAP, Mount { inputs: vec![Input::Job(SOURCE.into())], due_in: None, at_start: false, doc, body: Box::new(body) })
}

pub(super) fn checkout(land: &Held, conf: &Conf, release_root: Option<&Path>) -> Result<fleetd_bones::land_passes::Checkout, String> {
    let l = hold(land);
    let Some(w) = l.where_.clone() else { return Err(l.why.clone().unwrap_or_else(|| "the measured checkout has not resolved".into())) };
    let state = w.keeper_record.parent().map(Path::to_path_buf).unwrap_or_default();
    let landfast: PathBuf = w.land_runs.parent().map(Path::to_path_buf).unwrap_or_default();
    let release = release_root.and_then(Path::file_name).and_then(|n| n.to_str()).filter(|n| n.len() == 40 && n.bytes().all(|b| b.is_ascii_hexdigit()));
    let (repo, timeout) = (w.repo.clone(), Duration::from_secs(conf.read_timeout_s));
    Ok(fleetd_bones::land_passes::Checkout {
        repo: w.repo.clone(),
        trunk_ref: w.trunk_ref.clone(),
        present_ref: release.map_or_else(|| w.trunk_ref.clone(), str::to_owned),
        keeper_logs: state.join("trunk-keeper"),
        land_ledger: landfast.join("lands.jsonl"),
        git: Arc::new(move |args: &[&str]| {
            let ran = crate::land::git::run(&repo, args, timeout, &[]);
            Ok(fleetd_bones::land_passes::GitAnswer { code: ran.code, out: ran.out, err: ran.err })
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_revert_keeps_the_cap_holding() {
        let dir = std::env::temp_dir().join(format!("fleet-cap-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_797_300_000.0;
        let main_sha = "f044f7a2e25f7939e013eb0b88cab1df982aa1b2";
        let red = "tests.sample::red_a";
        let row = |at: f64| JudgedRow {
            at, published_at: Some(at), tip: Some(main_sha.into()), main_tip: Some(main_sha.into()), colour: "RED".into(),
            provenance: None, modules: Some(1), red: 1, unread: 0, stale: false, gap: false, why: None, run_since: None,
            run_tip: None, reds: vec![red.into()], charge: None,
        };
        let binds = || Binds {
            tell: Arc::new(|_, _, _| Ok(())), push: Arc::new(|_| true), wake: Arc::new(|_, _| String::new()),
            fetch: Arc::new(|_, _, _| Ok(())), meter: None, proof_jobs: None, fleet_home: dir.join("fleet"),
            fab_home: dir.join("fab"), release_root: None,
        };
        for (state, halts, door) in [("CONFLICT", true, "BREACHED"), ("NO_CURE", true, "BREACHED"), ("OPEN", true, "BREACHED"), ("FIXED", false, "BREACHED, unowned")] {
            let ep = json!({"state": state, "seat": "seat-red", "culprit": main_sha, "tests": [red], "routed_at": now - 600.0});
            let mut land = Land {
                where_: Some(super::super::Where {
                    repo: dir.join("repo"), trunk_ref: "refs/remotes/origin/main".into(), reflog: dir.join("reflog"),
                    keeper_record: dir.join("trunk-keeper.json"), land_runs: dir.join("land_runs.jsonl"),
                }),
                snapshot: json!({"judged": {"sha": main_sha, "green": false, "red": [red], "new": [red]}, "converge": {"episodes": [ep]}})
                    .as_object()
                    .cloned(),
                ..Default::default()
            };
            land.episodes.insert("e".into(), ep.as_object().unwrap().clone());
            land.episode_order.push("e".into());
            land.main.published = vec![row(now - 3600.0), row(now - 60.0)];
            let mut conf = Conf::read(&|_| None);
            conf.red_cap = 1;
            let mut cap = Cap::new(Arc::new(std::sync::Mutex::new(land)), conf, binds(), &dir.join("fleet/_global"));
            let ans = cap.judge(now).expect("cap judges");
            assert_eq!(ans["breached"], json!(true), "{state}: {ans}");
            assert_eq!((ans["halts"].clone(), ans["door"].clone()), (json!(halts), json!(door)), "{state}: {ans}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn published_red_opens_owed_episode_in_cap_meter() {
        let dir = std::env::temp_dir().join(format!("fleet-cap-4228-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_797_300_000.0;
        let main_sha = "f044f7a2e25f7939e013eb0b88cab1df982aa1b2";
        let row = |at: f64| JudgedRow {
            at,
            published_at: Some(at),
            tip: Some(main_sha.into()),
            main_tip: Some(main_sha.into()),
            colour: "RED".into(),
            provenance: None,
            modules: Some(1),
            red: 1,
            unread: 0,
            stale: false,
            gap: false,
            why: None,
            run_since: None,
            run_tip: None,
            reds: vec!["tests.sample::red_a".into()],
            charge: None,
        };
        let mut land = Land {
            where_: Some(super::super::Where {
                repo: dir.join("repo"),
                trunk_ref: "refs/remotes/origin/main".into(),
                reflog: dir.join("reflog"),
                keeper_record: dir.join("trunk-keeper.json"),
                land_runs: dir.join("land_runs.jsonl"),
            }),
            snapshot: json!({
                "judged": {
                    "sha": main_sha,
                    "green": false,
                    "red": ["tests.sample::red_a"],
                    "new": ["tests.sample::red_a"],
                    "attribution": {"state": "OWED"}
                },
                "converge": {"episodes": []}
            })
            .as_object()
            .cloned(),
            ..Default::default()
        };
        land.main.published = vec![row(now - 3600.0), row(now - 60.0)];
        let held = Arc::new(std::sync::Mutex::new(land));
        let mut conf = Conf::read(&|_| None);
        conf.red_cap = 1;
        let binds = Binds {
            tell: Arc::new(|_, _, _| Ok(())),
            push: Arc::new(|_| true),
            wake: Arc::new(|_, _| String::new()),
            fetch: Arc::new(|_, _, _| Ok(())),
            meter: None,
            proof_jobs: None,
            fleet_home: dir.join("fleet"),
            fab_home: dir.join("fab"),
            release_root: None,
        };
        let mut cap = Cap::new(Arc::clone(&held), conf, binds, &dir.join("fleet/_global"));
        let ans = cap.judge(now).expect("cap judges");
        assert_eq!(ans["breached"], json!(true), "{ans}");
        assert_eq!(ans["halts"], json!(false), "owed episode names no owner so halts must be false: {ans}");
        assert_eq!(
            ans["door"],
            json!("BREACHED, unowned"),
            "published RED with OWED attribution must open an owed episode rather than reporting no open episode: {ans}"
        );

        // The same published episode has no routed seat, but its cure lane can own it.
        let key = crate::land::lander::redread::run_key(main_sha, now);
        hold(&held).snapshot.as_mut().unwrap().get_mut("judged").unwrap()["red_run"] = json!({"tip": main_sha, "at": now});
        let common = dir.join("repo/.git");
        let chat = dir.join("fleet/_global/chat");
        std::fs::create_dir_all(&common).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::write(common.join("config"), format!(
            "[branch \"lane/{key}\"]\n\tfabLeaseHolder = seat-a\n\tfabLeaseId = abcd1234\n\tfabLeaseGeneration = 1\n"
        )).unwrap();
        let grant = |expiry: i64| {
            let book = json!({(format!("worktree:repo:{key}")): {
                "holder": "seat-a", "lease": "abcd1234-test", "generation": 1, "fence": 1,
                "repo": common, "exp_wall": expiry
            }});
            std::fs::write(chat.join(".claims.json"), book.to_string()).unwrap();
        };
        grant(4_102_444_800);
        let owned = cap.judge(now).unwrap();
        assert_eq!(owned["halts"], true, "a live cure lease owns the owed red: {owned}");
        assert_eq!(owned["owned"], json!(["? @seat-a"]));
        grant(1);
        let expired = cap.judge(now).unwrap();
        assert_eq!(expired["halts"], false);
        assert_eq!(expired["door"], "BREACHED, unowned");

        // A GREEN publish opens no owed episode.
        {
            let mut l = hold(&held);
            l.snapshot = json!({
                "judged": {"sha": main_sha, "green": true, "red": [], "new": []},
                "converge": {"episodes": []}
            })
            .as_object()
            .cloned();
        }
        let judged_green = hold(&held)
            .snapshot
            .as_ref()
            .and_then(|s| s.get("judged"))
            .and_then(Value::as_object)
            .cloned();
        assert!(crate::land::lander::redread::owed_episode(judged_green.as_ref(), &[]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// land-red-cap.json is the land path's answer and front_read's freshness (scripts/land land.front.cap_max_age_min): a
    /// steady fact must still move measured_at each pass, or the front reads a held reading as stale and falls wide forever.
    #[test]
    fn steady_red_cap_refreshes_measured_at_each_pass() {
        let dir = std::env::temp_dir().join(format!("fleet-cap-steady-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let land = Land {
            where_: Some(super::super::Where {
                repo: dir.join("repo"),
                trunk_ref: "refs/remotes/origin/main".into(),
                reflog: dir.join("reflog"),
                keeper_record: dir.join("trunk-keeper.json"),
                land_runs: dir.join("land_runs.jsonl"),
            }),
            snapshot: json!({"converge": {"episodes": []}}).as_object().cloned(),
            ..Default::default()
        };
        let held = Arc::new(std::sync::Mutex::new(land));
        let binds = Binds {
            tell: Arc::new(|_, _, _| Ok(())),
            push: Arc::new(|_| true),
            wake: Arc::new(|_, _| String::new()),
            fetch: Arc::new(|_, _, _| Ok(())),
            meter: None,
            proof_jobs: None,
            fleet_home: dir.join("fleet"),
            fab_home: dir.join("fab"),
            release_root: None,
        };
        let mut cap = Cap::new(held, Conf::read(&|_| None), binds, &dir.join("fleet/_global"));
        let file = dir.join("fleet/_global/.state/land-red-cap.json");
        let stamp = || -> f64 {
            let v: Value = serde_json::from_slice(&std::fs::read(&file).expect("land-red-cap.json written")).unwrap();
            v["measured_at"].as_f64().expect("measured_at is a number")
        };
        let now = 1_797_300_000.0;
        assert!(matches!(cap.keep(now), Outcome::Changed), "the first answer is a change");
        assert_eq!(stamp(), now);
        let later = now + 3_600.0;
        assert!(matches!(cap.keep(later), Outcome::Unchanged), "the same fact is no change");
        assert_eq!(stamp(), later, "the same fact an hour on is measured an hour on, never left at its first stamp");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
