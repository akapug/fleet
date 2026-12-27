//! The doors to [`crate::desk`]: every start, a seat's own `fleet seat refresh`, the release follow's pass over the
//! seats that run, and the seat waker's look at those the pass met in the middle of something and at a clean home that
//! fell past the limit since.

use super::*;
use crate::desk::{self, Ask, Said, State, When};
use fleetd_infra::filecache::FileStamp;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Seconds one home's read for the daily telling may take, the same bound one git call takes elsewhere ([`crate::seattree`]).
const WAIT_READ: Duration = Duration::from_secs(10);
/// How long a home left in state waits may go without its seat being told again; 0 turns the telling off (the rollback).
const WAIT_TELL_KEY: &str = "seats.desk_wait_tell_s";
/// The shipped catalog's default of [`WAIT_TELL_KEY`]: a day.
const WAIT_TELL_DEFAULT: i64 = 86_400;
const LOOK_AT_ONCE: usize = 2;
/// How long a home with no changed file is left before the waker looks at it again, so one that falls behind between two
/// releases is moved then too; a shorter [`WAIT_TELL_KEY`] wins.
const CLEAN_RECHECK_S: f64 = 900.0;
const LOOKS_CACHE_CAP: usize = 32;
const GONE_CACHE_CAP: usize = 512;
/// Cooldown before re-walking `/proc` for a seat already proven gone with an unchanged record (30 min vs 24 h daily tell).
/// A record edit (`pid`/`session`/`worktree`) or live recorded `pid` invalidates immediately.
const GONE_RECHECK_S: f64 = 1_800.0;

/// One span as a person reads it, for the daily telling's line.
fn age_word(secs: f64) -> String {
    if secs >= 172_800.0 { format!("{} days", (secs / 86_400.0).round().max(1.0) as i64) }
    else if secs >= 7_200.0 { format!("{} hours", (secs / 3600.0).round().max(1.0) as i64) }
    else if secs >= 120.0 { format!("{} minutes", (secs / 60.0).round().max(1.0) as i64) }
    else { format!("{} seconds", secs.round().max(1.0) as i64) }
}

const USAGE: &str = "usage: fleet seat refresh [--dry-run]\n  Puts your own home on freshly fetched main, detached, at a quiet moment you choose. Everything in it (staged, unstaged and untracked files) is saved first as commits on a desk/<seat>/<time> branch and compared byte for byte; the branch is pushed only when it holds no untracked file, else it stays local. The branch you stood on is not moved. A repository's main checkout that has worktrees or stands on its trunk branch is only fast-forwarded, clean and on that branch. Your own running processes do not hold it, and the answer says how many stayed; another seat's do. Anything that fails leaves your home as it was and says why.";
/// The share of a start's request the refresh may use: the pane's start and its proof need the rest.
const START_SHARE: f64 = 0.5;
/// What one home's move needs before the flip's pass would be cut short: no home is begun with less left.
const PASS_RESERVE: Duration = Duration::from_secs(60);

/// Why fleet leaves `seat`'s home at `path` unread, or None when it is judged as any other.
fn unread(seat: &str, record: &Map<String, Value>, path: &Path) -> Option<&'static str> {
    if super::observations::is_remote_node(record) { return Some("its home is on another node"); }
    let own_tree = path.file_name().is_some_and(|n| n == seat) && path.parent().and_then(Path::file_name).is_some_and(|n| n == "seats");
    (record.contains_key(super::expertwake::MARK) && !own_tree).then_some("an expert in a folder that is not its own tree")
}

/// Refreshes `record`'s home at `path`, unless [`unread`] leaves it.
fn ask(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, path: &Path, when: When, dry: bool, until: Option<Instant>) -> Option<Said> {
    if unread(seat, record, path).is_some() { return None; }
    let settings = match read_settings_map(&duty.global_dir) {
        Ok(settings) => settings,
        Err(why) => {
            let line = format!("Your home {} was not looked at, because the fleet settings do not read ({why}); how old its code is is UNKNOWN.", path.display());
            crate::seattree::record_row(&duty.global_dir, json!({"seat": seat, "path": path.to_string_lossy(), "behind": -1, "state": "unread", "why": why}));
            return Some(Said { state: State::Kept, line, since: String::new(), unfetched: false, row: Value::Null });
        }
    };
    let shared = |home: &Path| -> Result<Option<String>, String> {
        let twins: Vec<_> = duty.records_shared()?.into_iter().filter(|(name, r)| name != seat && !super::observations::is_remote_node(r)
            && r.get("worktree").and_then(Value::as_str).and_then(|w| std::fs::canonicalize(w).ok()).as_deref() == Some(home)).collect();
        if twins.is_empty() { return Ok(None); }
        let census = duty.walk_census();
        for (name, r) in twins {
            match duty.process_gone(&name, &r, &census) {
                (crate::wake::relaunch::ProcessGone::Gone, _) => {}
                (crate::wake::relaunch::ProcessGone::Live, _) => return Ok(Some(name)),
                (crate::wake::relaunch::ProcessGone::Unknown, why) => return Err(format!("it is {name}'s home too, and whether {name} runs is UNKNOWN ({why})")),
            }
        }
        Ok(None)
    };
    let end = Instant::now() + desk::budget(&settings);
    // A child harness under the seat's own is a helper at work, so only the main one is excused.
    let harness = || {
        let census = duty.walk_census();
        let own = census.by_seat.get(seat).cloned().unwrap_or_default();
        let (mains, helpers) = census.rows.iter().filter(|r| own.contains(&r.pid)).partition::<Vec<_>, _>(|r| when != When::Start && !r.child);
        desk::Harness { mains: mains.iter().map(|r| r.pid).collect(), helpers: helpers.iter().map(|r| r.pid).collect() }
    };
    let turn_over = || when != When::Release || turn_over(duty, seat, record, &duty.walk_census_cached(), &mut duty.beacon_facts_pass());
    Some(desk::refresh(&Ask { turn_over: &turn_over, settings: &settings, global_dir: &duty.global_dir, seat, record, path, proc_root: &duty.proc_root, shared: &shared, harness: &harness, when, dry,
        until: until.map_or(end, |u| u.min(end)) }))
}

/// The home before the seat starts in it, and the line its first turn carries when it was moved or left stale. `left` is
/// what the start's request has left; a relaunch answers its request apart and names none.
pub(super) fn before_start(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, cwd: &Path, left: Option<Duration>) -> Option<String> {
    let said = ask(duty, seat, record, cwd, When::Start, false, left.map(|l| Instant::now() + l.mul_f64(START_SHARE)))?;
    if said.unfetched && !first_unfetched(&duty.global_dir, seat) { return None; }
    (said.state != State::Current).then_some(said.line)
}

const LOOKS: &str = ".state/desk-looks.json";
/// How long a home that a process holds is left before it is looked at again.
pub(super) const HELD_S: f64 = 300.0;

type LooksEntry = (PathBuf, FileStamp, Arc<Map<String, Value>>);

static LOOKS_CACHE: OnceLock<Mutex<Vec<LooksEntry>>> = OnceLock::new();

fn looks_cache() -> &'static Mutex<Vec<LooksEntry>> {
    LOOKS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let held = LOOKS_CACHE.get()?.lock().ok()?;
            let bytes: u64 = held
                .iter()
                .map(|(p, _, m)| (p.as_os_str().len() + m.len() * 64 + 128) as u64)
                .sum();
            Some(vec![fleetd_infra::heap::Reading::new(
                "seats.desk.looks",
                "fleetd-seats/src/duty/desk.rs:LOOKS_CACHE",
                "stat-keyed .state/desk-looks.json cache",
            )
            .bound(LOOKS_CACHE_CAP)
            .entries(held.len())
            .bytes(bytes)])
        });
        Mutex::new(Vec::new())
    })
}

fn evict_looks(path: &Path) {
    if let Some(cache) = LOOKS_CACHE.get() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _, _)| p != path);
    }
}

fn read_looks_uncached(path: &Path) -> Map<String, Value> {
    // fail-open-allow: a list that does not read owes nothing: the next flip writes it whole, and every start looks itself
    fleetd_infra::fs::read_regular(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn looks(global_dir: &Path) -> Arc<Map<String, Value>> {
    let path = global_dir.join(LOOKS);
    let Some(stamp) = FileStamp::of_file(&path) else {
        evict_looks(&path);
        return Arc::new(Map::new());
    };
    let cache = looks_cache();
    if stamp.settled() {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
            fleetd_infra::filecache::touch(&mut held, pos);
            return Arc::clone(&held.last().expect("non-empty").2);
        }
    }
    let doc = Arc::new(read_looks_uncached(&path));
    let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
    fleetd_infra::filecache::hold_newest(&mut held, LOOKS_CACHE_CAP, (path, stamp, Arc::clone(&doc)), |a, b| a.0 == b.0);
    doc
}

struct DeskGoneEntry {
    global: PathBuf,
    proc_root: PathBuf,
    seat: String,
    pid: Option<i64>,
    session: String,
    worktree: String,
    checked_at: f64,
}

static GONE_CACHE: OnceLock<Mutex<Vec<DeskGoneEntry>>> = OnceLock::new();

fn gone_cache() -> &'static Mutex<Vec<DeskGoneEntry>> {
    GONE_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let held = GONE_CACHE.get()?.lock().ok()?;
            let bytes: u64 = held
                .iter()
                .map(|e| (e.global.as_os_str().len() + e.proc_root.as_os_str().len() + e.seat.len() + e.session.len() + e.worktree.len() + 96) as u64)
                .sum();
            Some(vec![fleetd_infra::heap::Reading::new(
                "seats.desk.gone",
                "fleetd-seats/src/duty/desk.rs:GONE_CACHE",
                "bounded cooldown cache for seats proven not running in desk_waits_at",
            )
            .bound(GONE_CACHE_CAP)
            .entries(held.len())
            .bytes(bytes)])
        });
        Mutex::new(Vec::new())
    })
}

fn is_truthy_mark(v: &Value) -> bool {
    !v.is_null() && v != &Value::Bool(false)
}

fn seat_sig<'a>(record: &'a Map<String, Value>, home: &'a str) -> (Option<i64>, &'a str, &'a str) {
    (
        record.get("pid").and_then(Value::as_i64),
        record.get("session").and_then(Value::as_str).unwrap_or(""),
        home,
    )
}

/// One change of [`LOOKS`] under its lock, and what `change` answered; None when it was not written.
fn change_looks<T>(global_dir: &Path, change: impl FnOnce(&mut Map<String, Value>) -> T) -> Option<T> {
    let path = global_dir.join(LOOKS);
    std::fs::create_dir_all(path.parent()?).ok()?;
    let _one = fleetd_infra::fs::LockGuard::exclusive_until(&path.with_extension("lock"), Instant::now() + Duration::from_secs(5), Duration::from_millis(20)).ok()?;
    let mut doc = read_looks_uncached(&path);
    let answer = change(&mut doc);
    fleetd_infra::fs::replace_atomic(&path, Value::Object(doc).to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).ok()?;
    evict_looks(&path);
    Some(answer)
}

/// Puts a clean home that stands past the limit where [`SeatsDuty::desks_again`] finds it: moved there by the door a
/// release's pass uses, with its guards.
fn look_again(global_dir: &Path, seat: &str) {
    change_looks(global_dir, |doc| {
        doc.entry("release").or_insert_with(|| json!(""));
        let wait = doc.entry("wait").or_insert_with(|| json!({}));
        // One already listed keeps its time and whether a process held it.
        if let Some(wait) = wait.as_object_mut() { wait.entry(seat.to_owned()).or_insert_with(|| json!({"at": 0.0, "held": false})); }
    });
}

/// The second `seat`'s home the daily telling last looked at, by [`LOOKS`] as read, or None when it never did.
fn judged_at(looked: &Map<String, Value>, seat: &str) -> Option<f64> {
    looked.get("judged").and_then(Value::as_object).and_then(|one| one.get(seat)).and_then(crate::facts::num)
}

fn mark_judged(global_dir: &Path, seat: &str, now: f64) {
    change_looks(global_dir, |doc| {
        let judged = doc.entry("judged".to_owned()).or_insert_with(|| json!({}));
        if !judged.is_object() { *judged = json!({}); }
        if let Some(rows) = judged.as_object_mut() { rows.insert(seat.to_owned(), json!(now)); }
    });
}

/// Whether this is the first time on this release that `seat` hears its trunk cannot be fetched.
fn first_unfetched(global_dir: &Path, seat: &str) -> bool {
    change_looks(global_dir, |doc| {
        let told = doc.entry("unfetched").or_insert_with(|| json!([]));
        let Some(told) = told.as_array_mut() else { return true };
        let first = !told.iter().any(|s| s == seat);
        if first { told.push(json!(seat)); }
        first
    }).unwrap_or(true)
}

/// `fleet seat refresh [--dry-run]`: the calling seat's own home.
pub(super) fn seat_refresh(duty: &SeatsDuty, call: &Call<'_>, rest: &[String]) -> CliAnswer {
    if asks_help(rest) { return CliAnswer::out(0, USAGE.lines().map(str::to_owned).collect()); }
    let dry = rest.iter().any(|w| w == "--dry-run");
    if rest.iter().any(|w| w != "--dry-run") { return CliAnswer::refuse(2, USAGE.into()); }
    let Some(seat) = call.caller_text("name").map(str::to_owned) else {
        return CliAnswer::refuse(2, format!("fleet seat refresh: it moves the calling seat's own home, and this caller is no seat\n{USAGE}"));
    };
    let record = match duty.register().get_map(&seat) {
        Ok(Some(record)) if record.get("error").is_none() => record,
        Ok(_) => return CliAnswer::refuse(1, format!("fleet seat refresh: {seat} has no record that reads, so it has no registered home; nothing was moved")),
        Err(e) => return CliAnswer::refuse(1, format!("fleet seat refresh: {seat}'s record did not read ({e}); nothing was moved")),
    };
    let Some(home) = record.get("worktree").and_then(Value::as_str).filter(|w| !w.is_empty()).map(PathBuf::from) else {
        return CliAnswer::refuse(1, format!("fleet seat refresh: {seat}'s record names no home; nothing was moved"));
    };
    let work = move |duty: &SeatsDuty, seat: &str| match ask(duty, seat, &record, &home, When::Asked, dry, None) {
        None => CliAnswer::refuse(1, format!("fleet seat refresh: {seat} runs on another node, and its home is there; nothing was moved")),
        Some(Said { state: State::Current | State::Refreshed, line, .. }) => CliAnswer::out(0, vec![line]),
        Some(said) => CliAnswer::refuse(1, said.line),
    };
    let pending = CliAnswer::out(0, vec![format!("fleet seat refresh: {seat}'s home is still being saved, and runs on in fleetd: change nothing in it until {} names how it ended", duty.state_root.join("seats").join(format!("{seat}.relaunch.log")).display())]);
    let name = seat.clone();
    super::relaunch::answer_by_deadline(duty, call.deadline, &seat, "fleet seat refresh", pending, move |duty| work(duty, &name))
}

/// A release went live: the clean home of every seat that runs moves to main; a seat whose home holds work is told once
/// per stretch of staleness, and moves it itself. A seat in the middle of a turn, or whose home a process holds, is looked
/// at again by the seat waker ([`SeatsDuty::desks_again`]) until it was judged once on this release. A seat only a process
/// with no name of fleet's holds is left out, and its next start looks at its home itself. Called by the release
/// follow's seat-config pass, with the time that pass has left.
pub fn converge_desks(global_dir: &Path, state_root: &Path, release: &str, left: Duration, tell: &fleetd_bones::bnw::Tell) -> String {
    let (duty, end) = (SeatsDuty::new(global_dir, state_root, None), Instant::now() + left);
    converge_desks_on(&duty, release, end, tell)
}

/// What one look at one running seat's home came to. All but the last two judge it for this release.
/// [Step::Held] carries what the pass should say of it, if anything.
enum Step { Moved, Current, AlreadySaid, Said(String), MidTurn, Held(Option<String>) }

fn look(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, release: &str, again: bool, until: Instant, tell: &fleetd_bones::bnw::Tell) -> Step {
    let Some(home) = record.get("worktree").and_then(Value::as_str).filter(|w| !w.is_empty()) else { return Step::Current };
    let Some(got) = ask(duty, seat, record, Path::new(home), When::Release, false, Some(until)) else { return Step::Current };
    match got.state {
        State::Current => return Step::Current,
        State::Refreshed => return Step::Moved,
        State::Open => return Step::MidTurn,
        State::Held if again || got.line.is_empty() => return Step::Held(None),
        State::Held => crate::seattree::record_row(&duty.global_dir, got.row.clone()),
        State::Kept | State::Waits => {}
    }
    if got.unfetched && !first_unfetched(&duty.global_dir, seat) { return Step::AlreadySaid; }
    let stretch = if got.since.is_empty() { release } else { &got.since };
    // A key that holds a row already is a seat that was told, whatever the count in the words is by now.
    let told = tell(seat, &got.line, &format!("desk-behind:{seat}:{stretch}")).or_else(|why| if why.starts_with(fleetd_bones::bnw::REUSED) { Ok(()) } else { Err(why) });
    let failed = told.err().map(|why| format!("{seat} was not told ({why})"));
    match got.state {
        State::Held => Step::Held(failed),
        State::Waits => Step::Said(failed.unwrap_or_else(|| format!("{seat}: waits for its own refresh"))),
        _ => Step::Said(failed.unwrap_or_else(|| format!("{seat}: kept"))),
    }
}

/// The seat was judged on `release`, or a process holds its home and it is looked at again at `next`. A flip since then has a list of its own.
fn settle(global_dir: &Path, release: &str, seat: &str, next: Option<f64>) {
    change_looks(global_dir, |doc| {
        if doc.get("release").and_then(Value::as_str) != Some(release) { return; }
        let Some(wait) = doc.get_mut("wait").and_then(Value::as_object_mut) else { return };
        match next { Some(at) => wait.insert(seat.to_owned(), json!({"at": at, "held": true})), None => wait.remove(seat) };
    });
}

/// Whether the seat's turn is over, for its home alone: by its own hooks, or as its state reads it. Its helpers and
/// background shells do not keep a turn open here: what of them works in the home is seen by crate::desk's process
/// check. Left open: a helper between two commands on a clean home may find newer files at its next command. No
/// rule on the helpers' transcripts, which would hold 9 of 14 waiting homes; a changed home is never moved.
fn turn_over(duty: &SeatsDuty, seat: &str, record: &Map<String, Value>, census: &crate::census::Census, pass: &mut crate::duty::BeaconFactsPass) -> bool {
    let map = read_settings_cached(&duty.global_dir);
    let settings = FileSettings { map: &map, state_root: &duty.state_root };
    let number = |key: &str| crate::host::Settings::number(&settings, key);
    let session = census.rows.iter().find(|r| r.seat.as_deref() == Some(seat) && !r.child).and_then(|r| r.session.as_deref()).or_else(|| record.get("session").and_then(Value::as_str));
    let bars = number(crate::gather::keys::TRANSCRIPT_TAIL_BYTES).map(|tail| crate::working::Bars { write_s: number(crate::working::WORKING_WRITE_S).unwrap_or(crate::working::WORKING_WRITE_DEFAULT_S), tail_bytes: tail as u64 });
    if let (Some(session), Ok(bars)) = (session, bars) {
        if crate::gather::own_turn_over(&duty.global_dir, session, epoch(), record, bars) { return true; }
    }
    duty.beacon_facts_with(seat, census, &duty.proc_root, pass).is_ok_and(|f| f.turn.as_word().is_some_and(|w| crate::state::ENDED_TURNS.contains(&w)))
}

use fleetd_infra::time::now_epoch as epoch;

pub(super) fn converge_desks_on(duty: &SeatsDuty, release: &str, end: Instant, tell: &fleetd_bones::bnw::Tell) -> String {
    let records = match duty.records_shared() { Ok(r) => r, Err(why) => return format!("not looked at ({why})") };
    let census = duty.walk_census();
    // Every seat that runs, or may, and is not judged is named with its reason in the pass's line.
    let (mut running, mut left) = (Vec::new(), Vec::new());
    if !census.complete() { left.push("every seat (the process census is incomplete)".to_owned()); }
    for (seat, record) in records.into_iter().filter(|_| census.complete()) {
        let home = record.get("worktree").and_then(Value::as_str).filter(|w| !w.is_empty());
        let why = match crate::wake::relaunch::process_named(&seat, &record, &census, &duty.proc_root) {
            Some(crate::wake::relaunch::ProcessGone::Live) => match home {
                Some(home) => unread(&seat, &record, Path::new(home)),
                None => Some("its record names no home"),
            },
            Some(crate::wake::relaunch::ProcessGone::Unknown) if home.is_some() => Some("whether it runs is UNKNOWN"),
            _ => continue,
        };
        match why {
            Some(why) => left.push(format!("{seat} ({why})")),
            None => running.push((seat, record)),
        }
    }
    // Written before the first look, and due when this pass is over: one that is cut short leaves the rest to the waker, and
    // the two never look at one home at the same time.
    let over = epoch() + end.saturating_duration_since(Instant::now()).as_secs_f64();
    let wait: Map<String, Value> = running.iter().map(|(seat, _)| (seat.clone(), json!({"at": over, "held": false}))).collect();
    let kept = change_looks(&duty.global_dir, |doc| {
        // Keep the daily telling's `judged` stamps across releases so live seats are not re-judged on every flip.
        let judged = doc.remove("judged").filter(Value::is_object);
        *doc = Map::from_iter([("release".to_owned(), json!(release)), ("wait".to_owned(), Value::Object(wait))]);
        if let Some(judged) = judged { doc.insert("judged".to_owned(), judged); }
    }).is_some();
    let mut facts = duty.beacon_facts_pass();
    let (mut moved, mut current, mut busy, mut held, mut late, mut said) = (0, 0, 0, 0, 0, Vec::new());
    for (seat, record) in &running {
        if end.saturating_duration_since(Instant::now()) < PASS_RESERVE { late += 1; continue; }
        let step = if !turn_over(duty, seat, record, &census, &mut facts) { Step::MidTurn } else { look(duty, seat, record, release, false, end - PASS_RESERVE / 2, tell) };
        match step {
            Step::Moved => moved += 1,
            Step::Current | Step::AlreadySaid => current += 1,
            Step::Said(line) => said.push(line),
            Step::MidTurn => { busy += 1; continue; }
            Step::Held(line) => { held += 1; said.extend(line); settle(&duty.global_dir, release, seat, Some(epoch() + HELD_S)); continue; }
        }
        settle(&duty.global_dir, release, seat, None);
    }
    change_looks(&duty.global_dir, |doc| {
        if doc.get("release").and_then(Value::as_str) != Some(release) { return; }
        for (_, one) in doc.get_mut("wait").and_then(Value::as_object_mut).into_iter().flatten() {
            if one["held"] == json!(false) { one["at"] = json!(0.0); }
        }
    });
    if !kept { said.push("the seats to look at again were not written down".to_owned()); }
    let said = if said.is_empty() { String::new() } else { format!(" ({})", said.join("; ")) };
    let left = if left.is_empty() { String::new() } else { format!("; not judged: {}", left.join(", ")) };
    format!("{moved} moved to main, {current} current, {busy} mid-turn, {held} held by a process, {late} out of time{said}{left}")
}

impl SeatsDuty {
    /// The seat waker's look at the homes the last flip's pass could not judge: the first whose seat's own turn is over now, one
    /// home a look. At rest it is one read of a small file.
    pub fn desks_again(&self) -> Vec<String> { self.desks_again_at(epoch()) }

    pub fn desk_waits(&self) -> Vec<String> { self.desk_waits_at(epoch()) }

    pub(super) fn desk_waits_at(&self, now: f64) -> Vec<String> {
        let Some(tell) = &self.seat_tell else { return Vec::new() };
        let every = crate::host::Settings::count(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }, WAIT_TELL_KEY)
            .unwrap_or(WAIT_TELL_DEFAULT);
        if every <= 0 { return Vec::new(); }
        let Ok(records) = self.records_shared() else { return Vec::new() };
        let looked = looks(&self.global_dir);
        let recheck_s = GONE_RECHECK_S.min(every as f64);
        let gone_held = gone_cache().lock().unwrap_or_else(|e| e.into_inner());
        let mut due: Vec<_> = records.iter().filter_map(|(seat, record)| {
            let home = record.get("worktree").and_then(Value::as_str).filter(|w| !w.is_empty())?;
            if unread(seat, record, Path::new(home)).is_some() { return None; }
            let last = judged_at(&looked, seat).unwrap_or(0.0);
            if now - last < every as f64 { return None; }
            let pid_live = record
                .get("pid")
                .and_then(Value::as_i64)
                .is_some_and(|p| p > 0 && self.proc_root.join(p.to_string()).exists());
            if !pid_live
                && ["desired_down", "archived", "retired"]
                    .iter()
                    .any(|k| record.get(*k).is_some_and(is_truthy_mark))
            {
                return None;
            }
            let (pid, session, wt) = seat_sig(record, home);
            if !pid_live
                && gone_held.iter().any(|e| {
                    e.global == self.global_dir
                        && e.proc_root == self.proc_root
                        && e.seat == *seat
                        && e.pid == pid
                        && e.session == session
                        && e.worktree == wt
                        && now >= e.checked_at
                        && now - e.checked_at < recheck_s
                })
            {
                return None;
            }
            if matches!(crate::record::archive_live(&self.global_dir, seat), Ok((Some(_), None))) {
                return None;
            }
            Some((seat, record, home, last))
        }).collect();
        drop(gone_held);
        if due.is_empty() { return Vec::new(); }
        // The oldest looked-at first; filter to running seats BEFORE capping to [`LOOK_AT_ONCE`] so gone seats
        // never starve live ones, and avoid cloning settings or building beacon-facts state when no live seat is due.
        due.sort_unstable_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.cmp(b.0)));
        let census = self.walk_census_cached();
        let mut live_due = Vec::new();
        let mut proven_gone = Vec::new();
        for item in due {
            let (seat, record, home, _) = item;
            match crate::wake::relaunch::process_named(seat, record, &census, &self.proc_root) {
                Some(crate::wake::relaunch::ProcessGone::Live) => live_due.push(item),
                None => proven_gone.push((seat, record, home)),
                Some(_) => {}
            }
        }
        if !live_due.is_empty() || !proven_gone.is_empty() {
            let mut held = gone_cache().lock().unwrap_or_else(|e| e.into_inner());
            for (seat, _, _, _) in &live_due {
                held.retain(|e| !(e.global == self.global_dir && e.proc_root == self.proc_root && e.seat == **seat));
            }
            for (seat, record, home) in proven_gone {
                let (pid, session, wt) = seat_sig(record, home);
                let entry = DeskGoneEntry {
                    global: self.global_dir.clone(),
                    proc_root: self.proc_root.clone(),
                    seat: seat.clone(),
                    pid,
                    session: session.to_owned(),
                    worktree: wt.to_owned(),
                    checked_at: now,
                };
                fleetd_infra::filecache::hold_newest(&mut held, GONE_CACHE_CAP, entry, |a, b| {
                    a.global == b.global && a.proc_root == b.proc_root && a.seat == b.seat
                });
            }
        }
        if live_due.is_empty() { return Vec::new(); }
        let Ok(settings) = read_settings_cached(&self.global_dir) else { return Vec::new() };
        let mut facts = self.beacon_facts_pass();
        let (mut said, mut judged) = (Vec::new(), 0);
        for (seat, record, home, _) in live_due {
            // Counted after this: a seat in its turn must not use up the look, or two that are always at work starve the rest.
            if judged == LOOK_AT_ONCE { break; }
            if !turn_over(self, seat, record, &census, &mut facts) { continue; }
            judged += 1;
            let got = match desk::waiting(&settings, record, Path::new(home), Instant::now() + WAIT_READ) {
                Ok(got) => got,
                // A home nobody may judge now owes no line, and is looked at again at the next one.
                Err(_) => continue
            };
            // Nothing to say of it: within the limit, or clean and past it, which is moved rather than told. Either may
            // change long before the next telling is due.
            let Some(got) = got.filter(|got| got.files > 0 || { look_again(&self.global_dir, seat); false }) else {
                mark_judged(&self.global_dir, seat, now - every as f64 + CLEAN_RECHECK_S.min(every as f64));
                continue
            };
            let age = if got.behind < 0 { "an unknown number of commits".to_owned() }
                else { desk::plural(got.behind.unsigned_abs() as usize, "commit") };
            let why = format!("{} of it waited over {} for its refresh", desk::plural(got.files, "changed file"), age_word(every as f64));
            let line = desk::waits_line(&got.top, &age, &got.short, &why, "");
            // A key of its own, so the release follow's one-per-stretch key does not hold this one, and a window's key
            // lets the next day's telling go out.
            let key = format!("desk-wait:{seat}:{}", (now / every as f64) as i64);
            let told = tell(seat, &line, &key).or_else(|why| if why.starts_with(fleetd_bones::bnw::REUSED) { Ok(()) } else { Err(why) });
            // A line that could not go is said at the next look: what the record holds is what was judged and said.
            if told.is_ok() {
                mark_judged(&self.global_dir, seat, now);
                said.push(format!("{seat}: {} waits for its own refresh", desk::plural(got.files, "changed file")));
            }
        }
        said
    }

    pub(super) fn desks_again_at(&self, now: f64) -> Vec<String> {
        let Some(tell) = &self.seat_tell else { return Vec::new() };
        let doc = looks(&self.global_dir);
        let release = doc.get("release").and_then(Value::as_str).unwrap_or_default();
        let due: Vec<(&String, bool)> = doc.get("wait").and_then(Value::as_object).into_iter().flatten()
            .filter(|(_, one)| one["at"].as_f64().unwrap_or(0.0) <= now).map(|(seat, one)| (seat, one["held"] == json!(true))).collect();
        if due.is_empty() { return Vec::new(); }
        let Ok(records) = self.records_shared() else { return Vec::new() };
        let (census, mut facts) = (self.walk_census_cached(), self.beacon_facts_pass());
        for (seat, held) in due {
            let Some((_, record)) = records.iter().find(|(name, _)| *name == seat) else { settle(&self.global_dir, release, seat, None); continue };
            match self.process_gone(seat, record, &census).0 {
                crate::wake::relaunch::ProcessGone::Live => {}
                // Its next start looks at its home itself.
                crate::wake::relaunch::ProcessGone::Gone => { settle(&self.global_dir, release, seat, None); continue; }
                crate::wake::relaunch::ProcessGone::Unknown => continue,
            }
            if !turn_over(self, seat, record, &census, &mut facts) { continue; }
            let step = look(self, seat, record, release, held, Instant::now() + PASS_RESERVE, tell);
            if matches!(step, Step::MidTurn) { continue; }
            settle(&self.global_dir, release, seat, matches!(step, Step::Held(_)).then_some(now + HELD_S));
            // A home left for its own seat (or already told unfetched on this release) waits the full telling window, not CLEAN_RECHECK_S.
            if matches!(step, Step::Said(_) | Step::AlreadySaid) { mark_judged(&self.global_dir, seat, now); }
            return match step {
                Step::Moved => vec![format!("{seat}: its home moved to main at its turn end")],
                Step::Said(line) => vec![line],
                Step::Held(line) => line.into_iter().collect(),
                Step::Current | Step::AlreadySaid | Step::MidTurn => Vec::new(),
            };
        }
        Vec::new()
    }
}
