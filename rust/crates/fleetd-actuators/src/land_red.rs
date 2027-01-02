
use crate::fire::{FireHome, ScopePolicy};
use crate::fire_cure::Fab;
use crate::resident::{hold, now_system_time, Setting, Tell};
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_infra::json::truthy as py_truthy;
use fleetd_land::desk::branch_of;
use fleetd_land::heads::{told, OpenRed};
use fleetd_land::kinds::{Answer, Because, Change, ChangeId, Check, Landed, Oid, Proof, Refusal, TestId};
use fleetd_land::log::{Ending, Entry, Event};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The lane of a red of main itself begins with this, and its test follows; no branch can have such a name.
pub(crate) const MAIN: &str = "main: ";
/// And of a change that was taken out for its reds, by the engine or by a person: its author cures it on its own commits.
pub(crate) const OUT: &str = "main: went out: ";

/// And of a test that was red twice while the engine still looks for the change behind it; the commit its reds began on follows.
const HUNTED: &str = "main: still hunted since ";

/// Whether this cure begins before a change is named. Naming one took 212 to 2,078 s from the second red run on,
/// 799 at the middle, and all four authors with a proven patch that day had begun their own cure by then.
pub(crate) fn early(red: &LandRed) -> bool {
    red.lane.starts_with(HUNTED)
}

/// The lane of the cure for what is red since this commit, before a change is named.
fn hunted_since(commit: &str) -> String {
    format!("{HUNTED}{}", commit.get(..12).unwrap_or(commit))
}

/// More tests than this red on one commit are a box or a load: of 22 such cures 2 would have been of a red that got
/// a name.
const HEAP: usize = 20;

/// Every run a test was red in: the job, the commit and when.
type Runs<'a> = HashMap<&'a TestId, Vec<(&'a str, &'a Oid, u64)>>;

/// The commit on which the reds of a test that last until `until_ms` began, and when it was red the second time.
fn began<'a>(runs: &[(&str, &'a Oid, u64)], until_ms: u64) -> Option<(&'a Oid, u64)> {
    let runs = &runs[..runs.partition_point(|r| r.2 <= until_ms)];
    let from = (1..runs.len()).rev().find(|&k| runs[k].2.saturating_sub(runs[k - 1].2) >= RED_BEFORE_MS).unwrap_or(0);
    Some((runs.get(from)?.1, runs.get(from + 1).or(runs.get(from))?.2))
}

/// A test that was red so shortly before a change came in is not taken for that change's own red.
const RED_BEFORE_MS: u64 = 2 * 3_600_000;

/// How often the landing engine's log is looked at while it grows: a red's helper is due in minutes.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// The reds in the engine's log that owe a cure. Main's open true reds, one a test, or one for all tests a known change
/// broke: red on main when asked again alone, and nothing went out for it. The engine's own reader judges that; what is shaky, cured or without an answer is not in its list.
/// The tip is the first red head, the base the last green one, the seat the author of the change behind it, or of the first red
/// where none was found. And each change that did not compile on its way in, or went out for its reds, by the engine's hand or a person's, and is not in again. A secret is its author's alone to take out.
fn reds_in(open: Vec<OpenRed>, log: &[Entry], seat_of: &mut dyn FnMut(&str, &str) -> String) -> Vec<LandRed> {
    reds_in_since(open, log, None, seat_of)
}

fn reds_in_since(
    open: Vec<OpenRed>,
    log: &[Entry],
    since: Option<i64>,
    seat_of: &mut dyn FnMut(&str, &str) -> String,
) -> Vec<LandRed> {
    let entered = |is: &dyn Fn(&Landed) -> bool| log.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { is(l).then_some(l) } else { None });
    // The engine says behind a name how sure it is of it.
    let name = |author: &str| author.split(" (").next().unwrap_or_default().to_owned();
    // Defer `seat_of` (which spawns `git log -1`) until after relanded rows are removed and `since` filtering runs.
    let mut reds: Vec<(LandRed, Option<(String, String)>)> = Vec::new();
    // Which landing brought each commit of main, and each test's reds there.
    let line: HashMap<&Oid, usize> = log.iter().filter_map(|e| if let Event::Landed(l) = &e.event { Some(&l.place.commit) } else { None }).enumerate().map(|(k, c)| (c, k)).collect();
    let mut on_main: Runs<'_> = HashMap::new();
    let mut heap: HashMap<&Oid, HashSet<&TestId>> = HashMap::new();
    for e in log {
        if let Event::Answered(Proof { check: Check::Test(t), answer: Answer::Failed, place, job, .. }) = &e.event {
            if line.contains_key(&place.commit) {
                on_main.entry(t).or_default().push((job, &place.commit, e.at_ms));
                heap.entry(&place.commit).or_default().insert(t);
            }
        }
    }
    let since_of = |test: &TestId, until_ms: u64| on_main.get(test).and_then(|runs| began(runs, until_ms));
    for red in open {
        // Red twice and still hunted: it does not wait for a name.
        if red.ended.is_none() && red.fails >= 2 {
            let Some((from, twice_ms)) = since_of(&red.test, u64::MAX).filter(|(from, _)| heap.get(from).is_none_or(|tests| tests.len() <= HEAP)) else { continue };
            let (id, lane, at) = (id_of(&red.test), hunted_since(from.as_str()), (twice_ms / 1000) as i64);
            let one = (id.clone(), red.job.clone(), at);
            if let Some((same, _)) = reds.iter_mut().find(|(r, _)| r.lane == lane) {
                same.each.push(one);
                same.ids.push(id);
                // Where all of them are red: the newest of the commits they were first red on.
                if line.get(&red.first_red) > line.iter().find(|(c, _)| c.as_str() == same.tip).map(|(_, k)| k) {
                    same.tip = red.first_red.as_str().to_owned();
                }
                continue;
            }
            reds.push((
                LandRed {
                    lane, tip: red.first_red.as_str().to_owned(), job: red.job, base: red.last_green.map(|g| g.as_str().to_owned()).unwrap_or_default(),
                    ids: vec![id], at, there: true, each: vec![one], since: from.as_str().to_owned(), ..Default::default()
                },
                None,
            ));
            continue;
        }
        let Some((Ending::NoChange | Ending::Held, ended_ms)) = red.ended else { continue };
        let since = since_of(&red.test, ended_ms).map_or_else(String::new, |(from, _)| from.as_str().to_owned());
        let guilty = red.guilty.as_ref().and_then(|g| entered(&|l| l.change == *g));
        let behind = guilty.map_or(&red.first_red, |l| &l.place.commit);
        let author = entered(&|l| l.place.commit == *behind).map_or_else(String::new, |l| name(&l.author));
        let id = id_of(&red.test);
        // One change breaks many tests at once: one patch, one proof and one message for them all.
        let lane = guilty.map_or_else(|| format!("{MAIN}{}", <[String; 3]>::from(red.test).join(" ")), |l| format!("{MAIN}broken by {}", l.change.0));
        if let Some((same, _)) = reds.iter_mut().find(|(r, _)| r.lane == lane && r.tip == red.first_red.as_str()) {
            same.each.push((id.clone(), red.job, (ended_ms / 1000) as i64));
            same.ids.push(id);
            continue;
        }
        let at = (ended_ms / 1000) as i64;
        let each = vec![(id.clone(), red.job.clone(), at)];
        reds.push((
            LandRed {
                lane, tip: red.first_red.as_str().to_owned(), job: red.job,
                seat: String::new(),
                guilty: guilty.map_or_else(String::new, |l| l.place.commit.as_str().to_owned()),
                base: red.last_green.map(|g| g.as_str().to_owned()).unwrap_or_default(), ids: vec![id], at, there: true, each, since, ..Default::default()
            },
            Some((behind.as_str().to_owned(), author)),
        ));
    }
    let mut asked: HashMap<&ChangeId, &Change> = HashMap::new();
    let mut landed: HashMap<&ChangeId, (&Landed, u64)> = HashMap::new();
    // Every run each test was red in, where and when, in the log's order.
    let mut failed: Runs<'_> = HashMap::new();
    for e in log {
        let at = (e.at_ms / 1000) as i64;
        match &e.event {
            Event::Asked(c) => drop(asked.insert(&c.id, c)),
            Event::Landed(l) => {
                landed.insert(&l.change, (l, e.at_ms));
                // It is in, or in again: its author waits for no cure any more. What went out comes back whole with the next
                // landing of its branch, whatever number that one has.
                let in_again = |change: &str| branch_of(&ChangeId(change.to_owned())) == branch_of(&l.change);
                reds.retain(|(r, _)| r.lane.strip_prefix(OUT).map_or(r.lane != l.change.0, |change| !in_again(change)));
            }
            Event::Answered(Proof { check: Check::Test(t), answer: Answer::Failed, place, job, .. }) => {
                failed.entry(t).or_default().push((job, &place.commit, e.at_ms));
            }
            // The change its author handed in has had its cure, and he has its patch.
            Event::Refused { change, .. } if change.0.starts_with(crate::cure_land::LANES) => {}
            Event::Refused { change, author, why: Refusal::Red(proof), .. } => {
                let (Check::Types(parts), Some(c)) = (&proof.check, asked.get(change)) else { continue };
                reds.push((
                    LandRed {
                        lane: change.0.clone(), tip: c.tip.as_str().to_owned(), job: proof.job.clone(), seat: name(author), guilty: String::new(), base: proof.place.parent.as_str().to_owned(),
                        ids: parts.iter().map(|p| format!("types:{p}")).collect(), at, judged: proof.place.commit.as_str().to_owned(), ..Default::default()
                    },
                    None,
                ));
            }
            Event::TakenOut { change, because, reds: beside, .. } => {
                let Some((l, in_at)) = landed.get(change) else { continue };
                // The engine takes a change out for one test. A person says why in words, and the engine writes beside them the
                // tests that were red then and may be of this change; with none there, the reason was another one.
                let mut tests: Vec<&TestId> = match because {
                    Because::Test(test) => vec![test],
                    Because::Word { .. } => beside.iter().collect(),
                };
                // Of several, one that was red shortly before this change came may be another's, and no patch here would turn it.
                // A red of hours ago says nothing: 644 tests were red together that morning.
                let runs = |t: &TestId| failed.get(t).map_or(&[][..], Vec::as_slice);
                let new: Vec<&TestId> = tests.iter().copied().filter(|t| !runs(t).iter().any(|(_, _, at_ms)| (in_at.saturating_sub(RED_BEFORE_MS)..*in_at).contains(at_ms))).collect();
                if !new.is_empty() {
                    tests = new;
                }
                // A cure reads the words of one run: the one that shows most of these reds, the landing's own before a later
                // head's, then the newest. The reds that run does not show are asked when the change comes back.
                let mut shown: HashMap<&str, (BTreeSet<&TestId>, bool, u64)> = HashMap::new();
                for test in &tests {
                    for (job, commit, at_ms) in runs(test).iter().filter(|(_, _, at_ms)| at_ms >= in_at) {
                        let run = shown.entry(job).or_default();
                        run.0.insert(test);
                        run.1 |= **commit == l.place.commit;
                        run.2 = run.2.max(*at_ms);
                    }
                }
                let best = shown.into_iter().max_by_key(|(job, (reds, own, at_ms))| (reds.len(), *own, *at_ms, *job));
                let (job, own) = best.map_or_else(Default::default, |(job, (reds, own, _))| {
                    tests.retain(|t| reds.contains(t));
                    (job.to_owned(), own)
                });
                if tests.is_empty() {
                    continue;
                }
                reds.push((
                    LandRed {
                        lane: format!("{OUT}{}", change.0), tip: l.place.commit.as_str().to_owned(), there: own, job,
                        seat: String::new(), guilty: l.place.commit.as_str().to_owned(),
                        base: l.place.parent.as_str().to_owned(), ids: tests.iter().map(|t| id_of(t)).collect(), at,
                        since: tests.first().and_then(|t| since_of(t, e.at_ms)).map_or_else(String::new, |(from, _)| from.as_str().to_owned()), ..Default::default()
                    },
                    Some((l.place.commit.as_str().to_owned(), name(&l.author))),
                ));
            }
            _ => {}
        }
    }
    // What has a name, or stands at the door, goes first.
    reds.sort_by_key(|(r, _)| early(r));
    reds.into_iter()
        .filter(|(r, _)| since.is_none_or(|cutoff| r.at >= cutoff))
        .map(|(mut r, lookup)| {
            if let Some((sha, author)) = lookup {
                r.seat = seat_of(&sha, &author);
            }
            r
        })
        .collect()
}

/// Who is behind a commit, by the commit and the name it entered under: each is asked of git once.
pub(crate) fn asked_once(repo: &Path) -> impl FnMut(&str, &str) -> String + '_ {
    static SEATS: Mutex<BTreeMap<(PathBuf, String, String), String>> = Mutex::new(BTreeMap::new());
    move |sha, author| {
        let of = (repo.to_owned(), sha.to_owned(), author.to_owned());
        if let Some(seat) = hold(&SEATS).get(&of) {
            return seat.clone();
        }
        let seat = crate::fire_cure::seat_of(repo, sha, author);
        hold(&SEATS).insert(of, seat.clone());
        seat
    }
}

/// How a red row names a test.
pub(crate) fn id_of(test: &fleetd_land::kinds::TestId) -> String {
    let [part, program, name]: [String; 3] = test.clone().into();
    let file = if program == part.replace('-', "_") { "src/lib.rs".to_owned() } else { format!("rust/crates/{part}/tests/{program}.rs") };
    format!("{program}:{file}::{name}")
}

/// Whether none of this red's tests is red on main any more, or the change that went out for one, or did not compile, is in. How a hunt ended is no such word: "green once" ends a hunt, and the
/// red stays open. A log that does not read, or none, is no such word either.
fn red_over(red: &LandRed, home: &FireHome, setting: &Setting) -> bool {
    let repo = PathBuf::from(text_setting(setting, "fire.repo"));
    let Some(fleet_home) = home.root().parent().and_then(Path::parent) else { return false };
    let logs = engine_logs(fleet_home, setting, &repo);
    let (mut open, mut out, mut inside) = (Vec::new(), false, false);
    for path in &logs {
        let Ok(Some(log)) = told(path, None) else { return false };
        open.extend(log.open.iter().map(|r| id_of(&r.test)));
        inside |= log.rows.iter().any(|e| (e.at_ms / 1000) as i64 >= red.at && matches!(&e.event, Event::Landed(l) if l.change.0 == red.lane));
        out |= reds_in(Vec::new(), &log.rows, &mut |_, _| String::new()).iter().any(|r| r.lane == red.lane);
    }
    if red.lane.starts_with(OUT) {
        return !logs.is_empty() && !out;
    }
    if !red.lane.starts_with(MAIN) {
        return inside;
    }
    !logs.is_empty() && !red.ids.iter().any(|id| open.contains(id))
}

/// The landing engine's logs of the projects that are checked out at `repo`.
pub(crate) fn engine_logs(fleet_home: &Path, setting: &Setting, repo: &Path) -> Vec<PathBuf> {
    let rows = setting(fleetd_land::project::PROJECTS);
    let rows: Vec<String> = rows.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    fleetd_land::desk::logs_at(fleet_home, &rows, repo)
}


/// The ledger id this trigger mounts under (ledger/duty5.jsonl).
pub const LAND_RED_SUB: &str = "timer:kernel:sub:fire-cure-red-land";

/// One RESULT red for one lane (fire_cure.rs owns its shape).
pub use crate::fire_cure::LandRed;

/// One red, one trajectory id, keyed on the WHOLE lane and tip.
///
/// fire's own ids hold no `/` or `.` (`FireHome::validate_id`), which a hex digest satisfies.
pub fn land_red_trajectory_id(lane: &str, tip: &str) -> String {
    format!(
        "land-{}",
        &fleetd_infra::crypto::sha256_hex(format!("{lane}\n{tip}").as_bytes())[..16]
    )
}

/// The id of this very cure of its red: the red's own for the first, one more for each after it.
fn cure_id(red: &LandRed) -> String {
    let tip = if early(red) { &red.since } else { &red.tip };
    match red.nth {
        0 => land_red_trajectory_id(&red.lane, tip),
        n => land_red_trajectory_id(&format!("{}\n{n}", red.lane), tip),
    }
}

/// Whether a cure's goal names this test.
fn goal_names(goal: &str, test: &str) -> bool {
    [", ", "; run "].iter().any(|end| goal.contains(&format!("{test}{end}")))
}

/// The cure of these very tests that began before their change was named.
fn before_the_name(red: &LandRed, home: &FireHome) -> Option<String> {
    if red.since.is_empty() || early(red) {
        return None;
    }
    let of = |nth| cure_id(&LandRed { lane: hunted_since(&red.since), nth, since: red.since.clone(), ..Default::default() });
    (0..CURES_A_CHANGE).map(of).find(|id| home.read_record(id).ok().flatten().is_some_and(|r| red.ids.iter().all(|test| goal_names(&r.goal, test))))
}

/// Whether that cure is on its way still. One that a restart cut is not begun again, for its red has another name now.
fn still_runs(home: &FireHome, id: &str) -> bool {
    let young = |r: crate::fire::TrajectoryRecord| r.created_ts + crate::fire_cure::ANSWER_S + crate::fire_cure::LATE_S + 60 > crate::now_secs();
    cure_due(home, id) && home.read_record(id).ok().flatten().is_some_and(young)
}

/// The kind of the row that says a cure begins with the patch of the one before its change was named.
const HANDED: &str = "handed_on";

fn hand_on(red: &LandRed, id: &str, home: &FireHome, setting: &Setting, main: Option<(PathBuf, String)>) {
    let events = |id: &str| home.log_ledger(id).verify_and_read().unwrap_or_default(); // fail-open-allow: a record that does not read hands nothing on
    let Some(from) = before_the_name(red, home).filter(|_| !events(id).iter().any(|e| e.kind == HANDED)) else { return };
    let Some(patch) = events(&from).iter().rev().find(|e| e.kind == "cure_red").and_then(|e| e.payload["patch"].as_str().map(str::to_owned)) else { return };
    let (dir, had) = (home.traj_dir(id).join("files"), home.traj_dir(&from).join("files"));
    let (new, there) = (dir.join("handed.diff"), dir.join("patch.diff"));
    if std::fs::create_dir_all(&dir).is_err() || crate::atomic_write(&new, patch.as_bytes(), true).is_err() {
        return;
    }
    if !crate::fire_cure::still_fits(red, &PathBuf::from(text_setting(setting, "fire.repo")), &new, &dir, main, std::ffi::OsStr::new("git")) {
        return;
    }
    let _ = std::fs::copy(had.join("reason.txt"), dir.join("reason.txt")); // fail-open-allow: a patch without its reason is proven all the same
    if std::fs::rename(&new, &there).is_ok() {
        let _ = home.record_event(id, HANDED, json!({"of": from}), crate::now_secs());
    }
}

/// Who hears of a proven patch before a change is named.
enum Hears {
    /// A change is named by now: its author, from the cure under that name.
    TheNamed,
    /// The author of this one, the newest on main since the last green that touched a file of the patch.
    Likely { seat: String, change: String },
    TheKeeper,
}

/// Of 16 patches this loop proved before their change was named the newest that shares a file was the named one 12
/// times, another once, and none 3 times. The newest that touched the test's crate, or one it builds against, was
/// right on none of those, and wrong 11 times of 13 over all reds without one that shares a file: it is not asked.
fn hears(red: &LandRed, patch: &str, home: &FireHome, setting: &Setting) -> Hears {
    let Some(fleet_home) = home.root().parent().and_then(Path::parent) else { return Hears::TheKeeper };
    let repo = PathBuf::from(text_setting(setting, "fire.repo"));
    let files: HashSet<&str> = patch.lines().filter_map(|l| l.strip_prefix("--- a/").or_else(|| l.strip_prefix("+++ b/"))).collect();
    let mut likely = Hears::TheKeeper;
    for path in engine_logs(fleet_home, setting, &repo) {
        // fail-open-allow: a log that does not read names nobody, and the keeper hears.
        let Some(log) = told(&path, None).ok().flatten() else { continue };
        let open: Vec<&OpenRed> = log.open.iter().filter(|r| red.ids.contains(&id_of(&r.test))).collect();
        if open.iter().any(|r| r.guilty.is_some()) {
            return Hears::TheNamed;
        }
        let shares = |l: &&Landed| l.undoes.is_none() && open.iter().any(|r| r.suspects.contains(&l.change)) && l.touched.paths.iter().any(|p| files.contains(p.as_str()));
        if let Some(l) = log.rows.iter().rev().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None }).find(shares) {
            let seat = asked_once(&repo)(l.place.commit.as_str(), &l.author);
            if !seat.is_empty() {
                likely = Hears::Likely { seat, change: l.change.0.clone() };
            }
        }
    }
    likely
}

/// How many cures one change on main gets.
const CURES_A_CHANGE: usize = 3;

fn owing(reds: &[LandRed], home: &FireHome) -> Vec<LandRed> {
    let next = |red: &LandRed| -> Option<LandRed> {
        let mut left = red.each.clone();
        for nth in 0..CURES_A_CHANGE {
            let ids: Vec<String> = left.iter().map(|(id, ..)| id.clone()).collect();
            let this = match left.iter().max_by_key(|(_, _, at)| at) {
                Some((_, job, at)) if nth > 0 => LandRed { nth, ids, job: job.clone(), at: *at, ..red.clone() },
                Some(_) => red.clone(),
                None => return None,
            };
            let id = cure_id(&this);
            let Ok(Some(record)) = home.read_record(&id) else { return Some(this) };
            let had: Vec<(String, String, i64)>;
            (had, left) = left.into_iter().partition(|(id, ..)| goal_names(&record.goal, id));
            if cure_due(home, &id) {
                // Begun and not at its end: it goes on with the tests it began with.
                let (_, job, at) = had.iter().max_by_key(|(_, _, at)| at)?.clone();
                let ids = had.into_iter().map(|(id, ..)| id).collect();
                return Some(if nth > 0 { LandRed { ids, job, at, ..this } } else { LandRed { ids, ..this } });
            }
        }
        None
    };
    reds.iter().filter_map(|red| if red.each.is_empty() { Some(red.clone()) } else { next(red) }).collect()
}

/// The cure's goal, as its record carries it: the red, its gate job, the arm it asks and what makes a patch an offer.
/// The context the model reads is built when the step runs (fire_cure.rs `build_context`) and kept beside the record
/// as `files/context.txt`.
pub fn land_red_goal(red: &LandRed, model: &str) -> String {
    let (reds, job) = (red.ids.join(", "), &red.job);
    format!(
        "cure-a-red: the landing engine says red of lane {} at tip {} ({reds}; run {job}). \
         Ask the local Qwen4 (model {model}) with the failing job's failure lines, the lane's diff and the files the \
         reds name, and the looks it asks for; a patch is offered to its author only when a Fab job reruns the reds green on the \
         tip plus the patch and red on the tip alone. No patch may weaken or skip a test. This cure lands nothing but what \
         fire.land_classes opens and what a seat takes with one word, and holds no checkout.",
        red.lane, red.tip
    )
}

/// The model a cure's request names: the one `fire.cure_model` gives, else the local Qwen4. Never `fire.default_model`: that
/// is a trajectory's paid arm, and an endpoint that honours names would bill it.
pub fn cure_arm(setting: &Setting) -> String {
    let route = text_setting(setting, "fire.cure_model");
    route.splitn(3, ':').nth(2).map(str::trim).filter(|model| !model.is_empty()).unwrap_or(crate::fire::LOCAL_MODEL_ARM).to_owned()
}

pub fn cure_bridge(setting: &Setting, fire_root: &Path) -> Result<PathBuf, String> {
    let named = match setting("fire.bridge_path") {
        Value::String(s) => s,
        _ => String::new(),
    };
    crate::fire_cure::bridge_path(&named, fire_root)
}

/// Core speed floor passed to `fab test --min-core-speed` for the fast second proof run.
pub(crate) fn fast_speed(_setting: &Setting) -> String {
    "0.5".to_owned()
}

pub(crate) fn text_setting(setting: &Setting, key: &str) -> String {
    match setting(key) {
        Value::String(s) => s.trim().to_owned(),
        _ => String::new(),
    }
}

/// How young a red must be for the mounted trigger to cure it: the criterion's answer is due within 10 minutes, so a
/// red the trigger first sees later than this (a box that was off, a 4 MiB tail full of yesterday) is history.
pub const CURE_FRESH_S: i64 = 1800;

/// How many cures run at once beside the clock: each is one model step and two Fab jobs, and a burst of reds queues
/// behind these rather than all asking the local model and Fab together.
pub const CURES_IN_FLIGHT: usize = 3;

/// The ledger kind of the row that says a cure's time is over and its proof still runs.
const LATE: &str = "late";

/// The ledger kind of the first word to a red's author: `by` is when the answer is due.
const BEGUN: &str = "begun";
/// The ledger kinds that end a cure: its verdict told to the author, or a box that could not cure (told to nobody).
const CURE_DONE: [&str; 3] = ["told", "cure_unready", "declined"];

/// Whether red `id` still owes its cure: no record yet, or a record whose ledger holds no end (a cure a restart cut).
pub(crate) fn cure_due(home: &FireHome, id: &str) -> bool {
    match home.read_record(id) {
        Ok(None) => true,
        Ok(Some(_)) => home
            .log_ledger(id)
            .verify_and_read()
            .map(|events| !events.iter().any(|e| CURE_DONE.contains(&e.kind.as_str())))
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// `since` (the mounted trigger's: now less [`CURE_FRESH_S`]) keeps only reds written since then, and of those only
/// each lane's newest: a lane that handed in a new tip has moved past its older red.
pub fn due(reds: &[LandRed], home: &FireHome, setting: &Setting, since: Option<i64>) -> Vec<(String, LandRed)> {
    if !py_truthy(&setting("fire.cure_red")) {
        return Vec::new();
    }
    let (mut newest, mut out) = (HashSet::new(), Vec::<(String, LandRed)>::new());
    for red in owing(reds, home).into_iter().rev() {
        if since.is_some_and(|since| red.at < since || !newest.insert(red.lane.clone())) {
            continue;
        }
        let id = cure_id(&red);
        // Begun before the name and not at its end: what comes of that is this one's answer, sooner than a second cure's.
        let begun = before_the_name(&red, home).is_some_and(|before| still_runs(home, &before));
        if !begun && cure_due(home, &id) && out.iter().all(|(had, _)| *had != id) {
            out.push((id, red));
        }
    }
    out.reverse();
    out
}

/// A red's record, started once (its goal names the red and the arm). The mounted body starts it on the clock thread
/// before the cure's own thread runs.
pub fn start_cure_record(red: &LandRed, id: &str, home: &FireHome, setting: &Setting) -> Result<(), String> {
    match home.read_record(id) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => home
            .start(id, &land_red_goal(red, &cure_arm(setting)), ScopePolicy::default(), crate::now_secs())
            .map(|_| ())
            .map_err(|e| format!("{id}: {e}")),
        Err(e) => Err(format!("{id}: {e}")),
    }
}

/// How long the word on a refused tip is kept.
const WORD_KEPT: Duration = Duration::from_secs(7 * 86_400);

/// One line on a refused tip's cure, where the landing engine reads it: <engine>/PROJECT.cures/TIP.txt, which it
/// shows as the last line of the refusal each time that tip is asked again. The seat or helper that works on the
/// lane reads that, while our row goes to its lead. The last word stands; old ones go. A red of main has no refused
/// tip, so it leaves none.
fn leave_word(red: &LandRed, id: &str, home: &FireHome, setting: &Setting, word: &str) {
    if red.lane.starts_with(MAIN) || red.tip.len() != 40 || !red.tip.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let Some(fleet_home) = home.root().parent().and_then(Path::parent) else { return };
    let line: String = word.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(400).collect();
    for log in engine_logs(fleet_home, setting, &PathBuf::from(text_setting(setting, "fire.repo"))) {
        let cures = log.with_extension("cures");
        if let Err(e) = crate::atomic_write(&cures.join(format!("{}.txt", red.tip)), format!("{line}\n").as_bytes(), false) {
            let _ = home.record_event(id, "word_unwritten", json!({"at": cures.display().to_string(), "error": e.to_string()}), crate::now_secs());
        }
        for old in std::fs::read_dir(&cures).into_iter().flatten().flatten() {
            let aged = old.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age > WORD_KEPT));
            if aged && old.path().extension().is_some_and(|x| x == "txt") {
                let _ = std::fs::remove_file(old.path());
            }
        }
    }
}

/// Main as it is now, and the store that has it. What lands last is main: a take-out lands too.
pub(crate) fn main_now(logs: &[PathBuf]) -> Option<(PathBuf, String)> {
    logs.iter().find_map(|path| {
        let log = told(path, None).ok()??;
        let head = log.rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { Some(l.place.commit.as_str().to_owned()) } else { None })?;
        Some((path.with_extension(""), head))
    })
}

pub fn cure_and_tell(red: &LandRed, id: &str, home: &FireHome, setting: &Setting, fab: &dyn Fab, tell: &Tell) -> Option<Result<String, String>> {
    if let Err(e) = start_cure_record(red, id, home, setting) {
        return Some(Err(e));
    }
    // Before a name nothing is said but the one row of a patch.
    let (aloud, silent): (&Tell, Tell) = (tell, Arc::new(|_, _, _| Ok(())));
    let tell = if early(red) { &silent } else { aloud };
    let logs = home.root().parent().and_then(Path::parent).map_or_else(Vec::new, |fleet_home| engine_logs(fleet_home, setting, &PathBuf::from(text_setting(setting, "fire.repo"))));
    let main = || main_now(&logs);
    let events = home.log_ledger(id).verify_and_read().unwrap_or_default();
    // A verdict a restart cut before its tell is told, not cured again.
    let kept = events.iter().rev().find_map(|e| match e.kind.as_str() {
        "cure_red" => Some(crate::fire_cure::Verdict::Patch {
            patch: e.payload["patch"].as_str().unwrap_or_default().to_owned(),
            job: e.payload["job"].as_str().unwrap_or_default().to_owned(),
            red_job: e.payload["red_job"].as_str().unwrap_or_default().to_owned(),
            on: e.payload["on"].as_str().unwrap_or_default().to_owned(),
        }),
        "cure_no" => Some(crate::fire_cure::Verdict::No(e.payload["why"].as_str().unwrap_or_default().to_owned())),
        _ => None,
    });
    let over = || red_over(red, home, setting);
    // The word given to the author once, before the model is asked: a restart keeps it, a cure that was held gives a new one.
    let no = |why: &str| crate::fire_cure::verdict_text(red, &crate::fire_cure::Verdict::No(why.to_owned()), Path::new("")).unwrap_or_default();
    let promised = || {
        let events = home.log_ledger(id).verify_and_read().unwrap_or_default();
        events.iter().rev().find(|e| e.kind == BEGUN || e.kind == crate::fire_cure::HELD).filter(|e| e.kind == BEGUN).and_then(|e| e.payload["by"].as_u64())
    };
    let promised_once = || home.log_ledger(id).verify_and_read().unwrap_or_default().iter().any(|e| e.kind == BEGUN);
    let begin = || promised().unwrap_or_else(|| {
        let now = crate::now_secs();
        let by = now + crate::fire_cure::ANSWER_S;
        leave_word(red, id, home, setting, &format!("a cure is being tried, answer by {}", crate::fire_cure::clock_of(by)));
        let told = if red.seat.is_empty() { Err("the red's row names no seat to tell".to_owned()) } else { tell(&red.seat, &crate::fire_cure::begun_text(red, by), &format!("{id}-begun-{now}")) };
        let _ = home.record_event(id, BEGUN, json!({"by": by, "seat": red.seat, "ok": told.is_ok(), "error": told.err()}), now);
        by
    });
    let late = || {
        if home.log_ledger(id).verify_and_read().unwrap_or_default().iter().any(|e| e.kind == LATE) { // fail-open-allow: told twice is better than not at all
            return;
        }
        let (now, path) = (crate::now_secs(), home.traj_dir(id).join("files/patch.diff"));
        let by = promised().unwrap_or(now) + crate::fire_cure::LATE_S;
        leave_word(red, id, home, setting, &format!("a patch is written and UNPROVEN, its proof still runs: {}", path.display()));
        // Before a name nobody was promised anything.
        let told = if early(red) || red.seat.is_empty() { Ok(()) } else { tell(&red.seat, &crate::fire_cure::late_text(red, &path, by), &format!("{id}-late")) };
        let _ = home.record_event(id, LATE, json!({"by": by, "ok": told.is_ok(), "error": told.err()}), now);
    };
    let verdict = match kept {
        Some(v) => v,
        None => {
            if !over() {
                hand_on(red, id, home, setting, main());
            }
            let env = crate::fire_cure::CureEnv {
                repo: text_setting(setting, "fire.repo"),
                // The fire home sits under fleet's own folder, and the seats' records beside it.
                door: match (text_setting(setting, "fire.cure_model"), home.root().parent()) {
                    (route, Some(global)) if !route.is_empty() => crate::superfan::seat_door(global, &global.join("fleetd-front"), &route),
                    _ => Err("it is empty".into()),
                },
                bridge: cure_bridge(setting, home.root()),
                cfg: {
                    let mut cfg = crate::fire::FireConfig::read(|key| setting(key));
                    if early(red) {
                        // Some 95 a day begin so: a quarter of the day's cures stays for what is named or stands at the door.
                        cfg.cures_per_day = cfg.cures_per_day / 4 * 3;
                    }
                    cfg
                },
                fab,
                // On unless it says off.
                fast: fast_speed(setting),
                rooms: setting("fire.prove_in_rooms") != json!(false),
                home,
                stores: logs.iter().map(|log| log.with_extension("")).collect(),
                main: &main,
                begin: &begin,
                over: &over,
                late: &late,
                on: &|| py_truthy(&setting("fire.cure_red")),
            };
            let mut verdict = crate::fire_cure::cure(red, id, &env);
            if let crate::fire_cure::Verdict::Patch { job, .. } = &verdict {
                if over() {
                    verdict = crate::fire_cure::Verdict::No(format!("{} (its patch was proven by {})", crate::fire_cure::TOO_LATE, crate::fire_cure::run_name(job)));
                }
            }
            // Held is no end: the red is due again once fire.cure_red is on. An author who was promised an answer is told of it.
            if verdict == crate::fire_cure::Verdict::Held {
                if promised_once() {
                    leave_word(red, id, home, setting, "no patch for this red: cures were switched off");
                }
                if !red.seat.is_empty() && promised_once() {
                    let _ = tell(&red.seat, &no("cures were switched off; do not wait for it"), &format!("{id}-held-{}", crate::now_secs()));
                }
                return None;
            }
            let ts = crate::now_secs();
            let recorded = match &verdict {
                crate::fire_cure::Verdict::Patch { patch, job, red_job, on } => {
                    home.record_event(id, "cure_red", json!({"note": "a proven patch", "patch": patch, "job": job, "red_job": red_job, "on": on}), ts)
                }
                crate::fire_cure::Verdict::No(why) => home.record_event(id, "cure_no", json!({"why": why, "open": crate::cure_land::opened(setting)}), ts),
                crate::fire_cure::Verdict::Unready(why) => home.record_event(id, "cure_unready", json!({"why": why}), ts),
                crate::fire_cure::Verdict::Held => return None,
            };
            if let Err((_, why)) = recorded {
                return Some(Err(format!("{id}: the verdict did not record: {why}")));
            }
            verdict
        }
    };
    if let crate::fire_cure::Verdict::Unready(why) = &verdict {
        // A box's fault says nothing about the red and is told to nobody, but to an author who was promised an answer.
        if promised().is_some() {
            leave_word(red, id, home, setting, &format!("no patch for this red: {why}"));
            if !red.seat.is_empty() {
                let _ = tell(&red.seat, &no(why), id);
            }
        }
        return Some(Err(format!("{id}: {why}")));
    }
    let patch_path = home.traj_dir(id).join("files/patch.diff");
    // What its class lets in goes in here, before anybody is told of it.
    let went = match &verdict {
        crate::fire_cure::Verdict::Patch { patch, job, .. } if !over() => crate::cure_land::by_itself(&crate::cure_land::Case { red, id, home, setting, fab, logs: &logs }, patch, job),
        _ => None,
    };
    if let Some((reader, text)) = went.as_ref().and_then(|w| w.reader.as_ref()) {
        let _ = tell(reader, text, &format!("{id}-landed"));
    }
    let in_main = went.as_ref().and_then(|w| w.in_main.as_ref());
    let finding = match &verdict {
        crate::fire_cure::Verdict::Patch { patch, .. } if in_main.is_none() => crate::cure_land::finding(&PathBuf::from(text_setting(setting, "fire.repo")), red, patch),
        _ => None,
    };
    match &verdict {
        _ if in_main.is_some() => {
            let (lane, main) = in_main.cloned().unwrap_or_default();
            leave_word(red, id, home, setting, &format!("it is on main as {lane} at {main}, with a cure for what did not compile: do not enter it again"));
        }
        crate::fire_cure::Verdict::Patch { job, .. } => leave_word(red, id, home, setting, &format!("a proven patch for this red: {}, proof {job}{}", patch_path.display(), finding.as_ref().map_or_else(String::new, |f| format!("; read it first, {}", f.why)))),
        crate::fire_cure::Verdict::No(why) => leave_word(red, id, home, setting, &format!("no patch for this red: {why}")),
        _ => {}
    }
    // Before a name there is one row at most, of a patch: to the author of the likely change, else to the seat that keeps main.
    let (mut red, mut kept_quiet, mut likely, mut change) = (red.clone(), None, String::new(), red.lane.strip_prefix("main: broken by ").unwrap_or_default().to_owned());
    if early(&red) {
        match &verdict {
            crate::fire_cure::Verdict::Patch { patch, .. } => match hears(&red, patch, home, setting) {
                Hears::TheNamed => kept_quiet = Some("a change is named by now".to_owned()),
                Hears::Likely { seat, change: newest } => {
                    change = newest;
                    likely = format!("\nTo you because {change} is the newest on main since the last green that touched a file of this patch; no change is named yet. If another is, you hear it.");
                    red.seat = seat;
                }
                Hears::TheKeeper => {}
            },
            _ => kept_quiet = Some("no patch, and no change is named".to_owned()),
        }
    }
    // Whose lines it takes is known better than who is likely: he is asked.
    if let Some(f) = finding.as_ref().filter(|f| !f.author.is_empty() && kept_quiet.is_none()) {
        let does = if f.rewrites { format!("writes a line of {} in another way", f.change) } else { format!("takes a part of {} back", f.change) };
        likely = format!("\nTo you because the patch {does}; no change is named yet. If another is, you hear it.");
        change.clone_from(&f.change);
        red.seat.clone_from(&f.author);
    }
    let red = &red;
    let mut text = crate::fire_cure::verdict_text(red, &verdict, &patch_path).unwrap_or_default();
    let (mut read_first, mut row, mut closed) = (None, None, None);
    if let crate::fire_cure::Verdict::Patch { patch, job, .. } = &verdict {
        let repo = PathBuf::from(text_setting(setting, "fire.repo"));
        let at = crate::fire_cure::cured_at(&repo, red);
        read_first = crate::fire_cure::read_first(patch, &|path| crate::fire_cure::text_at(&repo, at, path));
        if let Some(f) = &finding {
            read_first = Some(f.why.clone());
            text = text.replacen("cure-a-red: ", &format!("cure-a-red: {}", f.head), 1);
        }
        text.push_str(&likely);
        text.push_str(&crate::fire_cure::reading(read_first.as_deref()));
        match (in_main, &went) {
            (Some(there), went) => text = crate::cure_land::landed_text(red, there, patch) + went.as_ref().map_or("", |w| &w.line),
            (None, Some(went)) => text.push_str(&went.line),
            _ => {}
        }
        let rewrites = finding.as_ref().is_some_and(|f| f.rewrites);
        if in_main.is_none() && (finding.is_none() || rewrites) && kept_quiet.is_none() {
            match crate::cure_up::offer(red, id, home, setting, (patch, job), (&change, &likely), (read_first.as_deref(), rewrites)) {
                crate::cure_up::Offer::Told => {}
                crate::cure_up::Offer::Closed(why) => closed = Some(why),
                crate::cure_up::Offer::Quiet(why) => kept_quiet = Some(why),
                crate::cure_up::Offer::Row(offer) => row = Some(offer),
            }
        }
    }
    let said = match &verdict {
        crate::fire_cure::Verdict::Patch { job, .. } if in_main.is_some() => format!("patch proven by {job}, and it is on main"),
        crate::fire_cure::Verdict::Patch { job, .. } => format!("patch proven by {job}"),
        crate::fire_cure::Verdict::No(why) => format!("no: {why}"),
        crate::fire_cure::Verdict::Unready(why) => why.clone(),
        crate::fire_cure::Verdict::Held => return None,
    };
    // Chat keeps the newest row under one head (fleetd-chat delivery.rs STATE_HEADS): the one sent before the name is brought up to date.
    let head = format!("[main red {}]", red.since.get(..12).unwrap_or(&red.since));
    let first = before_the_name(red, home).and_then(|before| {
        // fail-open-allow: a record that does not read has told nobody.
        let rows = home.log_ledger(&before).verify_and_read().unwrap_or_default();
        let to = rows.iter().find(|e| e.kind == "told" && e.payload["ok"] == true && e.payload["quiet"].is_null())?.payload["seat"].as_str()?.to_owned();
        Some((before, to))
    });
    let told = if kept_quiet.is_some() {
        Ok(())
    } else if red.seat.is_empty() {
        Err("the red's row names no seat to tell".to_owned())
    } else if let Some(row) = row {
        // Its own row, not brought up to date under the head: its hash says which patch it asks for.
        let sent = aloud(&red.seat, &row.text, id);
        if let Some(why) = sent.is_ok().then(|| crate::cure_up::offered(*row, home).err()).flatten() {
            eprintln!("{id}: a word for its patch will not be heard: {why}");
        }
        sent
    } else if early(red) {
        aloud(&red.seat, &format!("{head} {text}"), id)
    } else if first.as_ref().is_some_and(|(_, to)| *to == red.seat) {
        tell(&red.seat, &format!("{head} {text}"), id)
    } else {
        tell(&red.seat, &text, id)
    };
    let lead = closed.and_then(|why| Some((fleetd_infra::duties::parse(Some(&setting(fleetd_infra::duties::SETTING))).remove("cure-a-red")?, why)));
    if let Some((lead, why)) = lead {
        let key = fleetd_infra::crypto::sha256_hex(why.as_bytes());
        let _ = aloud(&lead, &format!("[ACT] @{lead} cure-a-red: no patch for a red of main can be taken with one word now: {why}, once you have looked at what was wrong."), &format!("take-closed-{}", &key[..12]));
    }
    if let Some((before, to)) = first.filter(|(_, to)| told.is_ok() && *to != red.seat) {
        let _ = tell(&to, &format!("{head} [FYI] cure-a-red: the change is named now, {}, and @{} has the word. Nothing to do here.", red.lane, red.seat), &format!("{before}-named"));
    }
    let _ = home.record_event(id, "told", json!({"seat": red.seat, "ok": told.is_ok(), "error": told.as_ref().err(), "verdict": said, "read_first": read_first, "against": finding.map(|f| f.head), "quiet": kept_quiet}), crate::now_secs());
    Some(told.map(|_| format!("{id}: {said}")).map_err(|e| format!("{id}: {said}; the tell failed: {e}")))
}

/// Shared state between the bones clock tick and the background land-log scanner (`fire-cure-red-scan`),
/// so cold or delta scans of multi-hundred-MB landing logs never block the single-threaded bones clock.
#[derive(Default)]
pub(crate) struct LandRedScan {
    reds: Vec<LandRed>,
    read: BTreeMap<PathBuf, (u64, Vec<LandRed>)>,
    looked: Option<std::time::Instant>,
    strange: bool,
    scanning: bool,
    last_err: Option<String>,
}

/// `timer:kernel:sub:fire-cure-red-land`'s body: the landing engine's reds in, each owed cure run beside the
/// clock (at most [`CURES_IN_FLIGHT`] at once), never on it: a cure is a model step and Fab jobs, minutes long, and the
/// clock thread runs every other job.
pub(crate) struct LandRedSubBody {
    pub(crate) fleet_home: PathBuf,
    pub(crate) home: Arc<FireHome>,
    pub(crate) setting: Setting,
    pub(crate) poll: Duration,
    pub(crate) fab: Arc<dyn Fab>,
    pub(crate) tell: Tell,
    pub(crate) desk: crate::cure_up::Desk,
    /// When the rows of the reds that went up were looked at last, and whether a look is under way.
    pub(crate) looked_up: (Option<std::time::Instant>, Arc<AtomicBool>),
    /// The reds whose cure runs now: a pass starts none of these again.
    pub(crate) inflight: Arc<Mutex<HashSet<String>>>,
    /// The engine's reds as last read off the clock thread, by log with the entry that comes next there.
    pub(crate) scan: Arc<(Mutex<LandRedScan>, std::sync::Condvar)>,
}

impl LandRedSubBody {
    /// Schedules an off-thread refresh of the landing engine's reds when due and returns immediately on the clock
    /// thread. Returns `Ok(true)` while a background scan is in flight so the caller can re-wake promptly once done.
    fn read_reds(&mut self) -> Result<bool, String> {
        let repo = PathBuf::from(text_setting(&self.setting, "fire.repo"));
        if repo.as_os_str().is_empty() {
            return Ok(false);
        }
        let mut scan = hold(&self.scan.0);
        if let Some(why) = scan.last_err.take() {
            return Err(why);
        }
        if scan.scanning {
            return Ok(true);
        }
        if scan.looked.is_some_and(|at| at.elapsed() < LOG_EVERY) {
            return Ok(false);
        }
        scan.scanning = true;
        let prev_read: BTreeMap<PathBuf, u64> = scan.read.iter().map(|(p, (seq, _))| (p.clone(), *seq)).collect();
        let prev_strange = scan.strange;
        drop(scan);

        let fleet_home = self.fleet_home.clone();
        let setting = Arc::clone(&self.setting);
        let shared = Arc::clone(&self.scan);
        let spawned = std::thread::Builder::new().name("fire-cure-red-scan".into()).spawn(move || {
            fleetd_infra::dutyio::fold("fire-cure-red-scan", || {
                let paths = engine_logs(&fleet_home, &setting, &repo);
                let since = crate::now_secs() as i64 - CURE_FRESH_S;
                let (mut strange, mut unread) = (prev_strange, None);
                let mut updated: Vec<(PathBuf, u64, Vec<LandRed>)> = Vec::new();
                for path in &paths {
                    let log = match told(path, prev_read.get(path).copied()) {
                        Ok(Some(log)) => log,
                        Ok(None) => continue,
                        Err(why) => {
                            unread = Some(why.0);
                            continue;
                        }
                    };
                    // Said when the first one comes, not again with every row after it.
                    if let Some(passed) = log.strange.filter(|_| !std::mem::replace(&mut strange, true)) {
                        eprintln!("{}: {passed}", path.display());
                    }
                    updated.push((
                        path.clone(),
                        log.next_seq,
                        reds_in_since(log.open, &log.rows, Some(since), &mut asked_once(&repo)),
                    ));
                }
                let mut scan = hold(&shared.0);
                scan.read.retain(|path, _| paths.contains(path));
                for (path, next_seq, reds) in updated {
                    scan.read.insert(path, (next_seq, reds));
                }
                scan.strange = strange;
                scan.reds = paths.iter().filter_map(|p| scan.read.get(p)).flat_map(|r| r.1.iter().cloned()).collect();
                scan.looked = Some(std::time::Instant::now());
                scan.last_err = unread;
                scan.scanning = false;
                shared.1.notify_all();
            });
        });
        match spawned {
            Ok(_) => Ok(true),
            Err(e) => {
                hold(&self.scan.0).scanning = false;
                self.scan.1.notify_all();
                Err(format!("a land-red scan thread did not start: {e}"))
            }
        }
    }
}

impl Body for LandRedSubBody {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(self.poll);
        self.look_up();
        self.cures(ctx)
    }
}

impl LandRedSubBody {
    /// The open rows of the reds that went up, off the clock thread, once a minute.
    fn look_up(&mut self) {
        let (at, busy) = &mut self.looked_up;
        if at.is_some_and(|at| at.elapsed() < LOG_EVERY) || !crate::cure_up::any(&self.home) || busy.swap(true, Ordering::SeqCst) {
            return;
        }
        *at = Some(std::time::Instant::now());
        let (home, setting, desk, tell, fab, done) = (Arc::clone(&self.home), Arc::clone(&self.setting), self.desk.clone(), Arc::clone(&self.tell), Arc::clone(&self.fab), Arc::clone(busy));
        let spawned = std::thread::Builder::new().name("fire-cure-up".into()).spawn(move || {
            fleetd_infra::dutyio::fold("fire-cure-up", || {
                if let Err(why) = crate::cure_up::look(&home, &setting, &desk, &tell) {
                    eprintln!("a row of a red that went up: {why}");
                }
                // The next look does not wait for a landing.
                done.store(false, Ordering::SeqCst);
                if let Err(why) = crate::cure_up::land_taken(&home, &setting, &desk, fab.as_ref(), &tell) {
                    eprintln!("a patch that was taken: {why}");
                }
            });
            done.store(false, Ordering::SeqCst);
        });
        if spawned.is_err() {
            busy.store(false, Ordering::SeqCst);
        }
    }

    fn cures(&mut self, ctx: &mut Ctx) -> Outcome {
        if !py_truthy(&(self.setting)("fire.cure_red")) {
            return Outcome::Unchanged;
        }
        let scanning = match self.read_reds() {
            Ok(scanning) => scanning,
            Err(why) => return Outcome::Failed(format!("main's reds did not read: {why}")),
        };
        if scanning {
            ctx.wake_in(self.poll.min(Duration::from_millis(50)));
        }
        let reds = hold(&self.scan.0).reds.clone();
        let since = secs(ctx.now) as i64 - CURE_FRESH_S;
        let mut started = 0;
        for (id, mut red) in due(&reds, &self.home, &self.setting, Some(since)) {
            let mut inflight = hold(&self.inflight);
            // One whose proof runs on asks no model, and holds no place that a new red needs; it has an end by itself.
            let waits = |id: &&String| self.home.log_ledger(id).verify_and_read().unwrap_or_default().iter().any(|e| e.kind == LATE); // fail-open-allow: one that does not read holds its place
            let busy = inflight.iter().filter(|id| !waits(id)).count();
            if busy >= CURES_IN_FLIGHT {
                break;
            }
            if inflight.contains(&id) {
                continue;
            }
            // One place stays free for what has a name or stands at the door.
            if early(&red) && busy + 1 >= CURES_IN_FLIGHT {
                continue;
            }
            if let Err(e) = start_cure_record(&red, &id, &self.home, &self.setting) {
                return Outcome::Failed(e);
            }
            inflight.insert(id.clone());
            drop(inflight);
            let (home, setting, fab, tell, inflight) =
                (Arc::clone(&self.home), Arc::clone(&self.setting), Arc::clone(&self.fab), Arc::clone(&self.tell), Arc::clone(&self.inflight));
            let (id_owned, desk) = (id.clone(), self.desk.clone());
            let spawned = std::thread::Builder::new().name("fire-cure-red".into()).spawn(move || {
                fleetd_infra::dutyio::fold("fire-cure-red", || {
                    if early(&red) {
                        red.seat = (desk.keeper)().unwrap_or_default();
                    }
                    let _ = cure_and_tell(&red, &id_owned, &home, &setting, fab.as_ref(), &tell);
                    if let Some(Err(why)) = crate::cure_up::hand_up(&red, &id_owned, &home, &setting, &desk, &tell) {
                        eprintln!("{id_owned}: a red without a patch was given to nobody: {why}");
                    }
                });
                hold(&inflight).remove(&id_owned);
            });
            match spawned {
                Ok(_) => started += 1,
                Err(e) => {
                    hold(&self.inflight).remove(&id);
                    return Outcome::Failed(format!("a cure thread did not start: {e}"));
                }
            }
        }
        if started == 0 { Outcome::Unchanged } else { Outcome::Changed }
    }
}

pub(crate) struct StepinsQuery {
    pub(crate) path: PathBuf,
    pub(crate) setting: Setting,
}

impl Body for StepinsQuery {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn answer(&self, args: &[String]) -> Option<Result<Vec<String>, String>> {
        if args.iter().any(|a| a == "-h" || a == "--help") {
            return Some(Ok(vec![
                "usage: fleet q stepins [--json]".into(),
                "  Per-day and last-7-day counts of the owner's messages, corrections, repeats, already-agreed, and 3 newest record ids from .state/second-time.jsonl (no words).".into(),
            ]));
        }
        let mut as_json = false;
        for arg in args {
            if arg == "--json" {
                as_json = true;
            } else {
                return Some(Err(format!("unknown argument {arg}; usage: fleet q stepins [--json]")));
            }
        }
        let bytes = match fleetd_infra::filecache::read_bounded(&self.path, fleetd_infra::stepins::MAX_BYTES) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Some(Ok(if as_json {
                    vec![json!({"state": "absent", "note": fleetd_infra::stepins::JUDGE_NOTE}).to_string()]
                } else {
                    vec![
                        format!("step-ins: no record yet ({} absent)", fleetd_infra::stepins::LEDGER_REL),
                        format!("note: {}", fleetd_infra::stepins::JUDGE_NOTE),
                    ]
                }));
            }
            Err(e) => return Some(Err(format!("second-time.jsonl does not read: {e}"))),
        };
        let zone_setting = (self.setting)("clock.zone");
        let (zone_name, zone) = fleetd_infra::stepins::owner_zone(zone_setting.as_str());
        let report = fleetd_infra::stepins::fold(&bytes, &zone_name, &zone, secs(now_system_time()));
        Some(Ok(if as_json {
            vec![report.to_json().to_string()]
        } else {
            report.format_lines()
        }))
    }
}


#[cfg(test)]
mod red_over_cache_tests {
    use super::*;
    use std::io::Write;

    fn seed_4mb_beat_log(log_path: &Path) {
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        let mut buf = String::with_capacity(4_500_000);
        let pad_msg = "x".repeat(80);
        for seq in 1..=30_000u64 {
            let entry = Entry::new(
                seq,
                1_700_000_000_000 + seq,
                Event::Beat { tally: None, part: "engine".into(), round: seq, did: pad_msg.clone(), ended: None },
            );
            buf.push_str(&serde_json::to_string(&entry).unwrap());
            buf.push('\n');
        }
        assert!(buf.len() > 4 * 1024 * 1024, "seeded land log must exceed 4 MiB, got {}", buf.len());
        std::fs::write(log_path, &buf).unwrap();
    }

    /// danger: reached-people: red_over re-reading the entire 218 MB landing log on every cure check burns >450 MB per red cure; shared incremental RedLog must read only appended deltas and still surface new rows immediately.
    #[test]
    fn red_over_reuses_incremental_red_log_and_sees_appended_land() {
        let root = std::env::temp_dir().join(format!("red-over-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fleet_home = root.join("fleet");
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(repo.join(".git/config"), "[remote \"origin\"]\n\turl = https://example.com/org/proj.git\n").unwrap();
        let home = FireHome::open(fleet_home.join("experts/fire")).unwrap();
        let log_path = fleetd_land::desk::log_of(&fleet_home, "proj");
        seed_4mb_beat_log(&log_path);

        let repo_str = repo.to_string_lossy().into_owned();
        let proj_row = r#"proj={"url":"https://example.com/org/proj.git","trunk":"main","secrets":[],"types":[],"test":[],"parts":[],"door_core_ms":1,"chosen_core_ms":1}"#;
        fleetd_land::project::named("proj", &[proj_row.to_string()]).expect("seeded proj row must parse");
        let setting: Setting = Arc::new(move |key: &str| match key {
            "fire.repo" => json!(repo_str),
            k if k == fleetd_land::project::PROJECTS => json!([proj_row]),
            _ => Value::Null,
        });
        assert!(!engine_logs(&fleet_home, &setting, &repo).is_empty(), "engine_logs must resolve seeded proj log");
        let red = LandRed {
            lane: "lane/example-fix".into(),
            tip: "a".repeat(40),
            each: vec![],
            nth: 0,
            since: String::new(),
            job: "job_1".into(),
            seat: "fleet-demopc".into(),
            guilty: String::new(),
            base: "b".repeat(40),
            ids: vec!["lib:src/lib.rs::t".into()],
            at: 1_700_000_050,
            there: true,
            judged: String::new(),
        };

        // Cold call populates the incremental cache.
        assert!(!red_over(&red, &home, &setting));

        #[cfg(target_os = "linux")]
        {
            let rchar = || {
                std::fs::read_to_string("/proc/thread-self/io")
                    .unwrap()
                    .lines()
                    .find_map(|l| l.strip_prefix("rchar: ")?.parse::<u64>().ok())
                    .unwrap()
            };
            let before = rchar();
            assert!(!red_over(&red, &home, &setting));
            assert!(!red_over(&red, &home, &setting));
            let warm_delta = rchar().saturating_sub(before);
            assert!(
                warm_delta < 32_768,
                "warm red_over calls must not re-read the entire 4+ MiB land log; read {warm_delta} B"
            );

            // Append a Landed event for the lane: red_over must flip to true reading only the delta.
            let landed = Entry::new(
                30_001,
                1_700_000_060_000,
                Event::Landed(Landed::plain(ChangeId("lane/example-fix".into()), "fleet-demopc".into(), fleetd_land::kinds::Place {
                        commit: Oid::try_from("a".repeat(40)).unwrap(),
                        tree: Oid::try_from("b".repeat(40)).unwrap(),
                        parent: Oid::try_from("c".repeat(40)).unwrap(),
                    }, 1_700_000_055_000)),
            );
            let mut f = std::fs::OpenOptions::new().append(true).open(&log_path).unwrap();
            writeln!(f, "{}", serde_json::to_string(&landed).unwrap()).unwrap();
            drop(f);

            let before_land = rchar();
            assert!(red_over(&red, &home, &setting), "appended Landed row must mark red_over true");
            let append_delta = rchar().saturating_sub(before_land);
            assert!(
                append_delta < 32_768,
                "incremental red_over after append must read only delta; read {append_delta} B"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_test_that_shows_after_its_changes_cure_has_one_of_its_own() {
        let root = std::env::temp_dir().join(format!("actuators-owing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = FireHome::open(root.join("fire")).unwrap();
        let setting: Setting = Arc::new(|key: &str| if key == "fire.cure_red" { json!(true) } else { Value::Null });
        let broke = |tests: &[&str]| {
            let each: Vec<_> = tests.iter().enumerate().map(|(k, t)| (format!("suite:t.rs::{t}"), format!("job_{t}"), k as i64 + 1)).collect();
            LandRed { lane: "main: broken by lane/x".into(), tip: "t".into(), job: each[0].1.clone(), ids: each.iter().map(|e| e.0.clone()).collect(), at: 1, each, ..Default::default() }
        };
        let told = |red: &LandRed| home.record_event(&cure_id(red), "told", json!({}), 1).unwrap();
        let names = |red: &LandRed| (red.nth, red.job.clone(), red.ids.iter().map(|i| i.rsplit(':').next().unwrap().to_owned()).collect::<Vec<_>>().join(" "));
        let mut seen = vec!["a", "b"];
        for (nth, later) in ["c", "d", "e"].into_iter().enumerate() {
            let owed = owing(&[broke(&seen)], &home);
            let [red] = owed.as_slice() else { panic!("{owed:?}") };
            start_cure_record(red, &cure_id(red), &home, &setting).unwrap();
            // What shows while it runs waits for its end, and it goes on with its own.
            let new = if nth == 0 { "a b".to_owned() } else { (*seen.last().unwrap()).to_owned() };
            seen.push(later);
            let job = format!("job_{}", &new[..1]);
            assert_eq!(names(&owing(&[broke(&seen)], &home)[0]), (nth, job, new));
            assert_eq!(due(&[broke(&seen)], &home, &setting, None)[0].0, cure_id(red));
            told(red);
        }
        assert_eq!(owing(&[broke(&seen)], &home), [], "a fourth cure of one change");
        assert_eq!(owing(&[broke(&["a", "b", "c", "d"])], &home), []);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The cure of a red of main begins at its second red run and keeps one name while the first red commit moves; what
    /// the hunt ends in later says that it is the same red.
    #[test]
    fn a_red_of_main_has_its_cure_at_the_second_red_run_and_is_the_same_red_when_its_change_is_named() {
        use fleetd_land::log::{Log, Rows};
        let root = std::env::temp_dir().join(format!("actuators-early-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("toy.jsonl");
        let log = Rows::open(&path).unwrap();
        let oid = |c: char| Oid::try_from(c.to_string().repeat(40)).unwrap();
        let place = |c: char, p: char| fleetd_land::kinds::Place { commit: oid(c), tree: oid(c), parent: oid(p) };
        let test = |name: &str| TestId::try_from(["fleetd-toy", "suite", name].map(String::from)).unwrap();
        let mut at = 1_000_000;
        let mut add = |event: Event| { at += 1000; log.append(at, event).unwrap(); };
        let landed = |c, p| Event::Landed(Landed::plain(ChangeId(format!("lane/{c}")), "seat-a".into(), place(c, p), 1));
        let ran = |name: &str, c, p, answer| Event::Answered(Proof { check: Check::Test(test(name)), place: place(c, p), answer, inputs: None, runner: "box".into(), job: format!("job_{c}"), started_ms: 1, ended_ms: 1, core_ms: 1 , tests_ms: 0});
        let reds = || { let t = told(&path, None).unwrap().unwrap(); reds_in(t.open, &t.rows, &mut |_, a| a.to_owned()) };
        let said = |r: &LandRed| (r.lane.clone(), r.tip.chars().next().unwrap(), r.ids.len(), early(r));
        for (c, p) in [('a', 'f'), ('b', 'a'), ('c', 'b'), ('d', 'c')] { add(landed(c, p)); }
        add(ran("one", 'a', 'f', Answer::Passed));
        add(ran("one", 'd', 'c', Answer::Failed));
        assert_eq!(reds(), [], "one red run may be chance");
        add(ran("one", 'd', 'c', Answer::Failed));
        let lane = format!("main: still hunted since {}", "d".repeat(12));
        let first = reds();
        assert_eq!(first.iter().map(said).collect::<Vec<_>>(), [(lane.clone(), 'd', 1, true)]);
        assert_eq!((first[0].base.as_str(), first[0].seat.as_str()), ("a".repeat(40).as_str(), ""), "the changes since its last green are the candidates");
        // The hunt asks an older one, and a second test shows.
        add(ran("one", 'c', 'b', Answer::Failed));
        for _ in 0..2 { add(ran("two", 'd', 'c', Answer::Failed)); }
        let now = reds();
        assert_eq!(now.iter().map(said).collect::<Vec<_>>(), [(lane, 'd', 2, true)], "on the commit where both are red");
        assert_eq!(cure_id(&now[0]), cure_id(&first[0]), "one red, one cure");
        add(Event::Hunted { test: test("one"), first_red: oid('c'), end: Ending::Held, guilty: Some(ChangeId("lane/c".into())), why: None });
        let named = reds();
        assert_eq!(named.iter().map(|r| r.lane.as_str()).collect::<Vec<_>>(), ["main: broken by lane/c", &format!("main: still hunted since {}", "d".repeat(12))], "what has a name goes first");
        assert_eq!(named[0].since, "d".repeat(40));
        add(Event::TakenOut { change: ChangeId("lane/d".into()), commit: oid('e'), because: Because::Test(test("two")), reds: vec![] });
        let out = reds().into_iter().find(|r| r.lane.starts_with(OUT)).unwrap();
        assert_eq!(out.since, "d".repeat(40));
        // A box that fails has a heap of tests red at once.
        for n in 0..=HEAP { for _ in 0..2 { add(ran(&format!("heap{n}"), 'b', 'a', Answer::Failed)); } }
        assert_eq!(reds().iter().filter(|r| early(r)).flat_map(|r| &r.ids).count(), 1, "a heap has no cure");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: fire-cure-red-land cold-scanning a multi-MB landing log on the bones clock thread stalls every clock job and blows bones clock job/cpu bars; relanded TakenOut rows must not spawn git seat_of subprocesses.
    #[test]
    fn land_red_sub_cold_scan_runs_off_clock_thread_and_skips_relanded_seat_lookups() {
        let root = std::env::temp_dir().join(format!("land-red-speed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fleet_home = root.join("fleet");
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(repo.join(".git/config"), "[remote \"origin\"]\n\turl = https://example.com/org/proj.git\n").unwrap();
        let home = Arc::new(FireHome::open(fleet_home.join("experts/fire")).unwrap());
        let log_path = fleetd_land::desk::log_of(&fleet_home, "proj");

        // 1) Relanded TakenOut row must NOT call seat_of (avoids spawning git log -1 for historical rows).
        let place = fleetd_land::kinds::Place {
            commit: Oid::try_from("a".repeat(40)).unwrap(),
            tree: Oid::try_from("b".repeat(40)).unwrap(),
            parent: Oid::try_from("c".repeat(40)).unwrap(),
        };
        let landed_ev = |seq: u64, at_ms: u64| {
            Entry::new(
                seq,
                at_ms,
                Event::Landed(Landed::plain(ChangeId("lane/relanded-fix".into()), "author-a".into(), place.clone(), at_ms.saturating_sub(1000))),
            )
        };
        let test_id = TestId::try_from(["toy-crate", "suite", "calc::t"].map(String::from)).unwrap();
        let relanded_entries = vec![
            landed_ev(1, 1_700_000_000_000),
            Entry::new(
                2,
                1_700_000_010_000,
                Event::TakenOut {
                    change: ChangeId("lane/relanded-fix".into()),
                    commit: Oid::try_from("d".repeat(40)).unwrap(),
                    because: Because::Test(test_id),
                    reds: Vec::new(),
                },
            ),
            landed_ev(3, 1_700_000_020_000),
        ];
        let mut seat_calls = 0usize;
        let out = reds_in(Vec::new(), &relanded_entries, &mut |_, _| {
            seat_calls += 1;
            "author-a".into()
        });
        assert!(out.is_empty(), "relanded change must not appear in reds_in: {out:?}");
        assert_eq!(seat_calls, 0, "relanded TakenOut must not invoke seat_of / git log");

        let oid = |c: char| Oid::try_from(c.to_string().repeat(40)).unwrap();
        let toy = |name: &str| TestId::try_from(["toy-crate", "suite", name].map(String::from)).unwrap();
        let named = |entry: Entry, change: &str, commit: char| match entry.event.clone() {
            Event::Landed(l) => Entry::new(entry.seq, entry.at_ms, Event::Landed(Landed { change: ChangeId(change.into()), place: fleetd_land::kinds::Place { commit: oid(commit), ..l.place }, ..l })),
            _ => unreachable!(),
        };
        let failed = |seq: u64, name: &str, commit: char, job: &str| Entry::new(seq, 1_700_000_000_000 + seq * 1000, Event::Answered(Proof {
            check: Check::Test(toy(name)), place: fleetd_land::kinds::Place { commit: oid(commit), ..place.clone() }, answer: Answer::Failed,
            inputs: None, runner: "box".into(), job: job.into(), started_ms: 0, ended_ms: 0, core_ms: 1, tests_ms: 0,
        }));
        let by_hand = |seq: u64, change: &str, reds: &[&str]| Entry::new(seq, 1_700_000_000_000 + seq * 1000, Event::TakenOut {
            change: ChangeId(change.into()), commit: oid('d'), because: Because::Word { by: "seat-x".into(), why: "w".into() }, reds: reds.iter().map(|r| toy(r)).collect(),
        });
        let mut log = vec![
            Entry::new(0, 1_700_000_000_000 - RED_BEFORE_MS, failed(0, "calc::one", '9', "job_that_morning").event.clone()),
            failed(1, "calc::old", '9', "job_before"),
            named(landed_ev(2, 1_700_000_002_000), "lane/by-hand~2", 'a'),
            failed(3, "calc::one", 'e', "job_all"), failed(4, "calc::two", 'e', "job_all"), failed(5, "calc::old", 'e', "job_all"),
            failed(6, "calc::one", 'e', "job_one"), failed(7, "calc::late", 'e', "job_late"),
            by_hand(8, "lane/by-hand~2", &["calc::one", "calc::two", "calc::old", "calc::late"]),
        ];
        let read = |log: &[Entry]| reds_in(Vec::new(), log, &mut |_, author| author.into());
        let got = read(&log);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].lane.as_str(), got[0].job.as_str(), got[0].seat.as_str(), got[0].tip.as_str()), ("main: went out: lane/by-hand~2", "job_all", "author-a", oid('a').as_str()));
        // A cure reads one run's words, so it is asked for that run's tests; one that was red before the change came may be another's.
        assert_eq!(got[0].ids, [id_of(&toy("calc::one")), id_of(&toy("calc::two"))]);
        // In again, under the next name of its branch: no late patch. Another branch coming in ends nothing.
        log.push(named(landed_ev(9, 1_700_000_009_000), "lane/by-hand-too", 'b'));
        assert_eq!(read(&log).len(), 1);
        log.push(named(landed_ev(10, 1_700_000_010_000), "lane/by-hand~3", 'c'));
        assert_eq!(read(&log), [], "a change that is in again gets no late patch");
        // Taken back for another reason, with no test beside it: nothing to cure.
        log.truncate(8);
        log.push(by_hand(8, "lane/by-hand~2", &[]));
        assert_eq!(read(&log), [], "a removal that names no red starts nothing");

        // 2) Cold LandRedSubBody::read_reds on a 4+ MiB land log must NOT read the log synchronously on the clock thread.
        seed_4mb_beat_log(&log_path);

        let repo_str = repo.to_string_lossy().into_owned();
        let proj_row = r#"proj={"url":"https://example.com/org/proj.git","trunk":"main","secrets":[],"types":[],"test":[],"parts":[],"door_core_ms":1,"chosen_core_ms":1}"#;
        let setting: Setting = Arc::new(move |key: &str| match key {
            "fire.cure_red" => json!(true),
            "fire.repo" => json!(repo_str),
            k if k == fleetd_land::project::PROJECTS => json!([proj_row]),
            _ => Value::Null,
        });
        let mut body = LandRedSubBody {
            fleet_home: fleet_home.clone(),
            home,
            setting,
            poll: Duration::from_secs(60),
            fab: Arc::new(crate::fire_cure::FabCli),
            tell: Arc::new(|_, _, _| Ok(())),
            desk: Default::default(),
            looked_up: Default::default(),
            inflight: Arc::new(Mutex::new(HashSet::new())),
            scan: Arc::new((Mutex::new(LandRedScan::default()), std::sync::Condvar::new())),
        };

        #[cfg(target_os = "linux")]
        {
            let scanning = body.read_reds().unwrap();
            assert!(scanning, "cold read_reds should hand off scanning to background thread");
            let (guard, timed_out) = body
                .scan
                .1
                .wait_timeout_while(hold(&body.scan.0), Duration::from_secs(15), |s| s.scanning)
                .unwrap();
            assert!(!timed_out.timed_out() && guard.looked.is_some(), "background scan must finish and stamp looked");
            drop(guard);
            assert!(!body.read_reds().unwrap(), "warm tick inside LOG_EVERY must not start a second scan");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}

