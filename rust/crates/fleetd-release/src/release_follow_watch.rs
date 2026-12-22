
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The watch's settings (catalog keys `release.follow.watch_*` and `release.follow.notice_room`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatchSettings {
    /// Seconds after a green flip the watch stays armed; 0 arms none.
    pub window_s: u64,
    /// The revert arm: off, a breach is said and posted, never reverted.
    pub revert: bool,
    /// Cores over the pre-flip cores past which a sustained front breaches; 0 judges no cores.
    pub cores_max: f64,
    pub sustain_s: u64,
    pub warm_s: u64,
    /// At least 1 attributes a front cores breach to a risen call rate first; 0 (or under 1) judges the cores alone.
    pub call_rate_x: f64,
    /// The least pre-flip span (s) the baseline cores and call rate are read over.
    pub baseline_s: u64,
    /// Consecutive watch ticks with ops.stats unanswered that breach; 0 never.
    pub unanswered_ticks: u32,
    #[serde(default)]
    pub unit_cores_max: f64,
    /// The least span (s) of one release unit's samples its cores are read over; a shorter over-limit span keeps the watch open.
    #[serde(default)]
    pub unit_sustain_s: u64,
    /// A release unit's own start-up (s of its uptime) the per-unit bar does not sample.
    #[serde(default)]
    pub unit_warm_s: u64,
    #[serde(default)]
    pub answer_samples: u32,
    /// The least span (s) of one front-answer sample; no two samples share a call.
    #[serde(default)]
    pub answer_sample_s: u64,
    /// The least calls one front-answer sample holds.
    #[serde(default)]
    pub answer_min_calls: u64,
    /// The handback limit: this multiple of the pre-flip share, or the pre-flip share plus answer_points (%, whichever larger).
    #[serde(default)]
    pub answer_x: f64,
    #[serde(default)]
    pub answer_points: f64,
    /// The unanswered-rate limit: the least unanswered calls a minute a sample may carry (raised by answer_x x the pre-flip rate).
    #[serde(default)]
    pub answer_unanswered_per_min: f64,
    pub notice_room: String,
    /// The service unit this tick runs in (its own cgroup, [`self_unit`]). A timer's process is no seat: the fleet client
    /// signs its post with this unit's enrolled key and no other (unitkey.go), and refuses it keyless when none is enrolled.
    #[serde(default)]
    pub own_unit: Option<String>,
    /// The trusted unit map (`<global>/unit-identities.json`, the record `fleet unit enrol` writes); None binds none.
    #[serde(default)]
    pub unit_map: Option<PathBuf>,
}

impl WatchSettings {
    /// No watch: the shape a test or a channel that arms none builds.
    pub fn off() -> Self {
        Self { window_s: 0, revert: false, cores_max: 0.0, sustain_s: 300, warm_s: 420, call_rate_x: 0.0, baseline_s: 60, unanswered_ticks: 0,
            unit_cores_max: 0.0, unit_sustain_s: 300, unit_warm_s: 420, answer_samples: 0, answer_sample_s: 60, answer_min_calls: 100,
            answer_x: 2.0, answer_points: 5.0, answer_unanswered_per_min: 3.0, notice_room: "release".to_owned(),
            own_unit: None, unit_map: None }
    }
}

/// One reading of the serving front: its main pid and restart count (systemd), its unit's cgroup CPU (systemd
/// CPUUsageNSec), and its own uptime and call count (`ops.stats` on the hook socket). A field that did not read is None.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub pid: u32,
    pub restarts: u64,
    pub cpu_ns: Option<u64>,
    pub up_s: Option<u64>,
    pub calls: Option<u64>,
    /// The front's own hook answers since its start (its `ops.stats` front_answers): what a release that leaves hooks
    /// unanswered is judged by, whatever the hub load.
    #[serde(default)]
    pub answers: Option<Answers>,
}

/// The front's own answers since its start: hooks answered whole, handed to another front, and left unanswered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answers {
    pub answered: u64,
    pub handed_back: u64,
    pub unanswered: u64,
}

/// The pre-flip front's cores and calls/s over at least `watch_baseline_s`; a rate that did not read is None.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    pub cores: Option<f64>,
    pub calls_per_s: Option<f64>,
    pub span_s: u64,
    /// The pre-flip front's handback share of its hook calls (0..1), when both reads carried answers.
    #[serde(default)]
    pub handback_share: Option<f64>,
    /// The pre-flip front's unanswered calls a minute, when both reads carried answers.
    #[serde(default)]
    pub unanswered_per_min: Option<f64>,
}

/// The rates between two readings of one front process; None when it is not the same process or a field is unread.
pub fn baseline(a: &Sample, b: &Sample) -> Option<Baseline> {
    let span = b.up_s?.checked_sub(a.up_s?).filter(|s| *s > 0 && a.pid == b.pid)?;
    let per = |x: Option<u64>, y: Option<u64>| Some(y?.checked_sub(x?)? as f64 / span as f64);
    let (handback_share, unanswered_per_min) = match (a.answers, b.answers) {
        (Some(x), Some(y)) if y.handed_back >= x.handed_back && y.answered >= x.answered => {
            let calls = (y.answered - x.answered) + (y.handed_back - x.handed_back);
            let share = (calls > 0).then(|| (y.handed_back - x.handed_back) as f64 / calls as f64);
            let rate = (y.unanswered >= x.unanswered).then(|| (y.unanswered - x.unanswered) as f64 * 60.0 / span as f64);
            (share, rate)
        }
        _ => (None, None),
    };
    Some(Baseline { cores: per(a.cpu_ns, b.cpu_ns).map(|ns| ns / 1e9), calls_per_s: per(a.calls, b.calls), span_s: span,
        handback_share, unanswered_per_min })
}

/// One post-warm sample of the watched front: (its uptime, unit CPU ns, calls or None).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub up_s: u64,
    pub cpu_ns: u64,
    pub calls: Option<u64>,
}

/// An armed watch (`<estate>/follow-state.json` `watch`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Watch {
    pub sha: String,
    pub previous: String,
    pub armed_at: u64,
    pub pid: u32,
    pub restarts: u64,
    #[serde(default)]
    pub baseline: Option<Baseline>,
    #[serde(default)]
    pub points: Vec<Point>,
    #[serde(default)]
    pub unanswered: u32,
    #[serde(default)]
    pub units: Vec<String>,
    #[serde(default)]
    pub unit_floor: BTreeMap<String, Option<f64>>,
    /// Whether the arm's pre-flip unit read succeeded: false means every unit's floor is UNKNOWN and never reverts.
    #[serde(default)]
    pub unit_floor_known: bool,
    #[serde(default)]
    pub unit_points: BTreeMap<String, Vec<Point>>,
    /// The front-answer judge's mark: the answers reading, uptime and pid its next sample is differenced from.
    #[serde(default)]
    pub answer_mark: Option<Answers>,
    #[serde(default)]
    pub answer_mark_up: Option<u64>,
    #[serde(default)]
    pub answer_mark_pid: u32,
    #[serde(default)]
    pub answer_streak: u32,
}

/// How a release's post-flip watch ended: `Passed` is the watch's own verdict at the end of its window; `Breached`
/// reverted it or said its breach; `Cut` is a watch that closed without a verdict (a later flip inside it, a hand mint, a
/// zero window).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchOutcome {
    Passed,
    Breached,
    Cut,
}

/// One ended watch (`<estate>/follow-state.json` `watch_ends`, oldest first): the release, when its watch was armed and
/// ended, and how. A later flip keeps it, so the export follow reads which releases were live for a whole green window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchEnd {
    pub sha: String,
    pub armed_at: u64,
    pub ended_at: u64,
    pub outcome: WatchOutcome,
}

/// Ended watches the record keeps: the newest of them is all the export reads, and older ones only cover a newest
/// release that was later marked tried.
pub const WATCH_ENDS_KEPT: usize = 32;

/// Append how `w` ended to `ends`, keeping the newest [`WATCH_ENDS_KEPT`].
pub fn record_end(ends: &mut Vec<WatchEnd>, w: &Watch, ended_at: u64, outcome: WatchOutcome) {
    ends.push(WatchEnd { sha: w.sha.clone(), armed_at: w.armed_at, ended_at, outcome });
    let over = ends.len().saturating_sub(WATCH_ENDS_KEPT);
    ends.drain(..over);
}

/// The record before `watch_ends` was one `passed_watch` (sha, armed_at), the live release's passed watch, cleared at
/// every flip: read it as a pass that ended no earlier than that flip.
pub fn fold_legacy_pass(ends: &mut Vec<WatchEnd>, legacy: Option<(String, u64)>, last_flip_at: Option<u64>) {
    let Some((sha, armed_at)) = legacy else { return };
    if ends.iter().any(|e| e.sha == sha && e.armed_at == armed_at) { return; }
    let ended_at = armed_at.max(last_flip_at.unwrap_or(0));
    ends.push(WatchEnd { sha, armed_at, ended_at, outcome: WatchOutcome::Passed });
}

/// The releases whose latest ended watch passed, newest first: a release whose later watch breached or was cut is not
/// among them.
pub fn passed_newest_first(ends: &[WatchEnd]) -> impl Iterator<Item = &WatchEnd> + '_ {
    let mut seen = std::collections::BTreeSet::new();
    ends.iter().rev().filter(move |e| seen.insert(e.sha.as_str()) && e.outcome == WatchOutcome::Passed)
}

/// One reading of a release unit: its cgroup CPU seconds since it last started and how long ago that start was (seconds).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct UnitReading {
    pub cpu_s: f64,
    pub up_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Still armed; the line says what it read.
    Open(String),
    /// The window ran out with no breach.
    Passed(String),
    /// The release made the hub unusable: why.
    Breach(String),
}

/// Judge one reading of the watched front at `now` (the tick's wall clock): the pure core of the watch.
pub fn judge(w: &mut Watch, read: Result<Sample, String>, now: u64, s: &WatchSettings) -> Verdict {
    let (armed_at, closes) = (w.armed_at, now >= w.armed_at.saturating_add(s.window_s));
    let end = |line: String| if closes { Verdict::Passed(format!("{line}; {} s since the flip, past release.follow.watch_s {}", now.saturating_sub(armed_at), s.window_s)) } else { Verdict::Open(line) };
    let r = match read {
        // A front whose pid or restart count did not read is UNKNOWN: missing evidence never reverts a release.
        Err(why) => {
            w.unanswered = 0;
            return end(format!("unread, held UNKNOWN: {why}"));
        }
        Ok(r) => r,
    };
    if r.restarts > w.restarts {
        return Verdict::Breach(format!("the front crashed: its unit restarted {} time(s) since the flip (NRestarts {} -> {})", r.restarts - w.restarts, w.restarts, r.restarts));
    }
    let mut said = Vec::new();
    if r.pid != w.pid {
        said.push(format!("main pid {} -> {} with no restart (a reload): its cores samples start again", w.pid, r.pid));
        w.pid = r.pid;
        w.points.clear();
        w.unanswered = 0;
    }
    let Some(up_s) = r.up_s else {
        w.unanswered += 1;
        if s.unanswered_ticks > 0 && w.unanswered >= s.unanswered_ticks {
            return Verdict::Breach(format!("the front left ops.stats unanswered on {} watch ticks in a row (release.follow.watch_unanswered_ticks {})", w.unanswered, s.unanswered_ticks));
        }
        said.push(format!("ops.stats unanswered ({} of release.follow.watch_unanswered_ticks {})", w.unanswered, s.unanswered_ticks));
        return end(said.join("; "));
    };
    w.unanswered = 0;
    match cores(w, &r, up_s, s) {
        Cores::Breach(why) => return Verdict::Breach(why),
        Cores::Line(line) => said.push(line),
    }
    end(said.join("; "))
}

enum Cores { Breach(String), Line(String) }

fn cores(w: &mut Watch, r: &Sample, up_s: u64, s: &WatchSettings) -> Cores {
    if s.cores_max <= 0.0 { return Cores::Line(format!("up {up_s} s, cores unjudged (release.follow.watch_cores_max 0)")); }
    let Some(cpu_ns) = r.cpu_ns else { return Cores::Line(format!("up {up_s} s, unit CPU unread, cores held UNKNOWN")) };
    if up_s < s.warm_s { return Cores::Line(format!("up {up_s} s, inside its {} s start-up (release.follow.watch_warm_s)", s.warm_s)); }
    if w.points.last().is_none_or(|p| up_s > p.up_s) { w.points.push(Point { up_s, cpu_ns, calls: r.calls }); }
    // The newest span at least sustain_s long: start at the newest sample at least that old, dropping the older ones.
    let start = w.points.iter().rposition(|p| p.up_s + s.sustain_s <= up_s).unwrap_or(0);
    w.points.drain(..start);
    let (first, span) = (w.points[0], up_s.saturating_sub(w.points[0].up_s));
    if span == 0 { return Cores::Line(format!("up {up_s} s, first cores sample")); }
    let got = cpu_ns.saturating_sub(first.cpu_ns) as f64 / 1e9 / span as f64;
    let floor = w.baseline.as_ref().and_then(|b| b.cores);
    let said = format!("{got:.2} cores over {span} s past its {} s start-up (pre-flip {}, limit {} over it)", s.warm_s,
        floor.map_or("unread: 0".to_owned(), |f| format!("{f:.2}")), s.cores_max);
    if got - floor.unwrap_or(0.0) <= s.cores_max { return Cores::Line(said); }
    if span < s.sustain_s { return Cores::Line(format!("{said}: over the limit, not yet for release.follow.watch_sustain_s {}", s.sustain_s)); }
    if s.call_rate_x >= 1.0 {
        let now_rate = first.calls.zip(r.calls).and_then(|(a, b)| b.checked_sub(a)).map(|n| n as f64 / span as f64);
        let base_rate = w.baseline.as_ref().and_then(|b| b.calls_per_s);
        match (now_rate, base_rate) {
            (Some(now), Some(base)) if now > base * s.call_rate_x => return Cores::Line(format!(
                "{said} held: the front's call rate {:.0}/h -> {:.0}/h, over x{} of the pre-flip rate, so the cores are the traffic's", base * 3600.0, now * 3600.0, s.call_rate_x)),
            (Some(_), Some(_)) => {}
            _ => return Cores::Line(format!("{said} held UNKNOWN: the front's call rate is unread, so its cores are unattributed")),
        }
    }
    Cores::Breach(format!("the front burned past release.follow.watch_cores_max for {span} s: {said}"))
}

pub fn release_unit_names(unit_dir: &Path, estate_root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(unit_dir) else { return out; };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue; };
        if !name.ends_with(".service") { continue; }
        let path = entry.path();
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) { continue; }
        // fail-open-allow: a unit file that does not read names no release here; missing evidence never reverts one
        let Ok(raw) = std::fs::read(&path) else { continue; };
        let Ok(text) = std::str::from_utf8(&raw) else { continue; };
        if text.lines().any(|l| unit_names_release(l, estate_root)) { out.push(name); }
    }
    out.sort();
    out.dedup();
    out
}

fn unit_names_release(line: &str, estate_root: &Path) -> bool {
    let trimmed = line.trim_start();
    let mut paths: Vec<&str> = Vec::new();
    if let Some(rest) = trimmed.strip_prefix("ExecStart=") {
        if let Some(first) = rest.split_ascii_whitespace().next() { paths.push(first); }
    } else if let Some(rest) = trimmed.strip_prefix("WorkingDirectory=") {
        paths.push(rest.split_ascii_whitespace().next().unwrap_or(""));
    } else {
        return false;
    }
    paths.into_iter().any(|p| {
        let Ok(rest) = Path::new(p).strip_prefix(estate_root) else { return false; };
        let mut comps = rest.components();
        match comps.next().map(|c| c.as_os_str()) {
            Some(c) if c == "live" => true,
            Some(c) if c == "releases" => comps.next().and_then(|c| c.as_os_str().to_str())
                .is_some_and(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())),
            _ => false,
        }
    })
}

/// Each named unit that started at or after the arm (its uptime does not reach back past the flip) is sampled on every
/// tick once past its own `unit_warm_s` start-up; its cores over the newest span of at least `unit_sustain_s` less its
/// pre-flip cores (0 for a unit new in this release) past `unit_cores_max` is a breach -- at any hub load and across any
/// environment change, because a unit's own CPU is the release's whatever else runs. A unit over the limit on a shorter
/// span keeps the watch open. A unit that restarts starts its samples again, and a unit that could not be read is
/// UNKNOWN: it never reverts a release.
///
/// -> (breach reason, note): the reason reverts the release; the note ALWAYS says what the tick sampled (each unit's
/// cores, also when all is well, and `sampled 0 units` marked RED when the bar judged none), with any pending over-limit
/// span or unread/UNKNOWN reading named beside it.
pub fn judge_units(w: &mut Watch, read: Option<&BTreeMap<String, Option<UnitReading>>>, now: u64, s: &WatchSettings) -> (Option<String>, Option<String>) {
    if s.unit_cores_max <= 0.0 { return (None, None); }
    let mut breaches = Vec::new();
    let mut pending = Vec::new();
    let mut floors_unknown = Vec::new();
    let mut unread: Vec<String> = Vec::new();
    let mut sampled = Vec::new();
    let mut inside = Vec::new();
    let empty = BTreeMap::<String, Option<UnitReading>>::new();
    let read = read.map(|r| if w.units.is_empty() { &empty } else { r });
    if let Some(read) = read {
        for unit in &w.units {
            // A unit absent from the read is not active (or never ran): it is not a unit this release started.
            let Some(entry) = read.get(unit) else { continue; };
            // An active unit whose CPU the read could not name is UNKNOWN: never a revert, and said on the tick line.
            let Some(r) = entry else { unread.push(unit.clone()); continue; };
            if r.up_s == 0 { unread.push(unit.clone()); continue; }
            if (now as i128) - (r.up_s as i128) < w.armed_at as i128 { continue; }
            if r.cpu_s < 0.0 { continue; }
            let points = w.unit_points.entry(unit.clone()).or_default();
            // A restart (a lower uptime than the newest sample) starts the samples again.
            if points.last().is_some_and(|p| r.up_s < p.up_s) { points.clear(); }
            if r.up_s >= s.unit_warm_s && points.last().is_none_or(|p| r.up_s > p.up_s) {
                points.push(Point { up_s: r.up_s, cpu_ns: (r.cpu_s * 1e9).round().max(0.0) as u64, calls: None });
            }
            while points.len() > 2 && r.up_s.saturating_sub(points[1].up_s) >= s.unit_sustain_s { points.remove(0); }
            if r.up_s < s.unit_warm_s {
                inside.push(format!("{unit} up {} s, inside its {} s start-up", r.up_s, s.unit_warm_s));
                continue;
            }
            if points.len() < 2 {
                sampled.push(format!("{unit} {:.2} cores (first sample, up {} s)", r.cpu_s / r.up_s as f64, r.up_s));
                continue;
            }
            let Some((got, span)) = span_cores(points) else { continue };
            sampled.push(format!("{unit} {got:.2} cores over {span} s"));
            // The floor: a succeeded arm read gives a rate for a unit that existed then and 0 for a unit new now; a
            // failed arm read or a unit the arm read could not name leaves the floor UNKNOWN: never a revert.
            let Some(floor) = floor_of(&w.unit_floor, w.unit_floor_known, unit) else { floors_unknown.push(unit.clone()); continue; };
            if got - floor <= s.unit_cores_max { continue; }
            let said = format!("{unit} {got:.2} cores over {span} s past its {} s start-up (pre-flip {}, limit {} over it)",
                s.unit_warm_s, if w.unit_floor.contains_key(unit) { format!("{floor:.2}") } else { "none: new".to_owned() }, s.unit_cores_max);
            if span >= s.unit_sustain_s { breaches.push(said); } else { pending.push(said); }
        }
    }
    let mut notes: Vec<String> = Vec::new();
    if !breaches.is_empty() {
        notes.push(format!("sampled {} unit(s): {}", sampled.len(), sampled.join(", ")));
        return (Some(format!("a unit the release started burned past release.follow.unit_cores_max for {} s: {}", s.unit_sustain_s, breaches.join("; "))), Some(notes.join("; ")));
    }
    if read.is_none() {
        notes.push("release units' CPU unread: the per-unit cores bar holds UNKNOWN".to_owned());
    }
    if !pending.is_empty() {
        notes.push(format!("unit cores over the limit, not yet for {} s: {}", s.unit_sustain_s, pending.join("; ")));
    }
    if !unread.is_empty() {
        notes.push(format!("unit CPU unread (UNKNOWN, never a revert) for {}", unread.join(", ")));
    }
    if !floors_unknown.is_empty() {
        notes.push(format!("pre-flip cores UNKNOWN for {}: never judged, never a revert", floors_unknown.join(", ")));
    }
    if !inside.is_empty() { notes.push(format!("start-up: {}", inside.join(", "))); }
    notes.push(if sampled.is_empty() {
        "sampled 0 unit(s) (RED: release.follow.unit_cores_max judged no unit this tick)".to_owned()
    } else {
        format!("sampled {} unit(s): {}", sampled.len(), sampled.join(", "))
    });
    (None, Some(notes.join("; ")))
}

/// A window that would close as passed stays open while the per-unit cores bar still owes a verdict.
pub fn keep_open(verdict: Verdict, w: &Watch, read: Option<&BTreeMap<String, Option<UnitReading>>>, now: u64, s: &WatchSettings) -> Verdict {
    let Verdict::Passed(line) = verdict else { return verdict };
    if s.unit_cores_max <= 0.0 { return Verdict::Passed(line); }
    let short = |unit: &str| w.unit_points.get(unit).and_then(|p| span_cores(p)).is_none_or(|(_, span)| span < s.unit_sustain_s);
    let over = w.unit_points.iter().any(|(unit, points)| short(unit)
        && floor_of(&w.unit_floor, w.unit_floor_known, unit).zip(span_cores(points)).is_some_and(|(floor, (got, _))| got - floor > s.unit_cores_max));
    if over { return Verdict::Open(format!("{line}; held open for a unit over its cores limit on a short span")); }
    let owed: Vec<&str> = w.units.iter().map(String::as_str).filter(|unit| short(unit)
        && floor_of(&w.unit_floor, w.unit_floor_known, unit).is_some()
        && read.and_then(|r| r.get(*unit)).and_then(Option::as_ref).is_some_and(|r| now.saturating_sub(r.up_s) >= w.armed_at)).collect();
    if owed.is_empty() { return Verdict::Passed(line); }
    let past = s.unit_warm_s + s.unit_sustain_s + crate::release_follower::TICK_S;
    if now < w.armed_at.saturating_add(s.window_s).saturating_add(past) {
        return Verdict::Open(format!("{line}; held open for {}: no whole {} s cores span yet (at most {past} s past the window)", owed.join(", "), s.unit_sustain_s));
    }
    Verdict::Passed(format!("{line}; never judged (RED: no whole {} s cores span {past} s past the window): {}", s.unit_sustain_s, owed.join(", ")))
}

/// A unit's pre-flip cores: its rate, 0 for one a read arm did not name (new in this release), None when UNKNOWN.
fn floor_of(floors: &BTreeMap<String, Option<f64>>, known: bool, unit: &str) -> Option<f64> {
    floors.get(unit).copied().unwrap_or(known.then_some(0.0))
}

/// A unit's cores over its samples and their span (s); None with fewer than two.
fn span_cores(points: &[Point]) -> Option<(f64, u64)> {
    let (first, last) = (points.first()?, points.last()?);
    let span = last.up_s.checked_sub(first.up_s).filter(|s| *s > 0)?;
    Some((last.cpu_ns.saturating_sub(first.cpu_ns) as f64 / 1e9 / span as f64, span))
}

/// The front's `ops.stats` answer over its socket (the front's frame: a 4-byte big-endian length, then one JSON value;
/// a `hello` first). -> the answer's `data`.
pub fn dial_stats(sock: &Path, timeout_s: u64) -> Result<serde_json::Value, String> {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(sock).map_err(|e| format!("dial {}: {e}", sock.display()))?;
    let bound = Some(std::time::Duration::from_secs(timeout_s.max(1)));
    s.set_read_timeout(bound).and_then(|()| s.set_write_timeout(bound)).map_err(|e| e.to_string())?;
    let mut call = |doc: serde_json::Value| -> Result<serde_json::Value, String> {
        let body = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
        s.write_all(&(body.len() as u32).to_be_bytes()).and_then(|()| s.write_all(&body)).map_err(|e| format!("write: {e}"))?;
        let mut head = [0u8; 4];
        s.read_exact(&mut head).map_err(|e| format!("read: {e}"))?;
        let n = u32::from_be_bytes(head) as usize;
        if n > 16 << 20 { return Err(format!("a {n}-byte frame")); }
        let mut buf = vec![0u8; n];
        s.read_exact(&mut buf).map_err(|e| format!("read: {e}"))?;
        serde_json::from_slice(&buf).map_err(|e| format!("frame: {e}"))
    };
    let hello = call(serde_json::json!({"op": "hello", "proto": 1, "client": "current-follow-watch"}))?;
    if hello.get("ok") != Some(&serde_json::Value::Bool(true)) { return Err(format!("hello refused: {hello}")); }
    let answer = call(serde_json::json!({"op": "ops.stats"}))?;
    match answer.get("data") {
        Some(d) if answer.get("ok") == Some(&serde_json::Value::Bool(true)) => Ok(d.clone()),
        _ => Err(format!("ops.stats refused: {answer}")),
    }
}

/// The front's own answers from its `ops.stats` data, when the answer is the process systemd names: hooks answered whole,
/// handed to another front, and left unanswered. Unanswered is the front's own refusal to answer (`ops.hook`'s
/// `hook_unavailable` refusals) plus a hook call its caller left before the answer: the client-side misses a native front
/// never sees stay unspoken for, which is why `front_answers` carries no `unanswered`.
pub fn answers_fields(data: &serde_json::Value, pid: u32) -> Option<Answers> {
    if data.get("pid")?.as_u64()? != u64::from(pid) { return None; }
    let answers = data.get("front_answers")?;
    let answered = answers.get("answered")?.as_u64()?;
    let handed_back = answers.get("handed_back")?.as_u64()?;
    let hook = data.get("ops")?.get("hook");
    let unanswered = hook.and_then(|h| h.get("refusals")).and_then(|r| r.get("hook_unavailable")).and_then(serde_json::Value::as_u64).unwrap_or(0)
        + hook.and_then(|h| h.get("abandoned")).and_then(serde_json::Value::as_u64).unwrap_or(0);
    Some(Answers { answered, handed_back, unanswered })
}

/// -> (breach reason, note): the reason reverts the release; the note says a pending streak or an unread sample.
pub fn judge_answers(w: &mut Watch, r: &Sample, s: &WatchSettings) -> (Option<String>, Option<String>) {
    if s.answer_samples == 0 { return (None, None); }
    let Some(now_answers) = r.answers else { return (None, Some("front answers unread in this tick's ops.stats".to_owned())); };
    let Some(up) = r.up_s else { return (None, None); };
    let mark = match w.answer_mark {
        Some(m) if w.answer_mark_pid == r.pid && w.answer_mark_up.is_some_and(|mu| up >= mu) => m,
        _ => { w.answer_mark = Some(now_answers); w.answer_mark_up = Some(up); w.answer_mark_pid = r.pid; w.answer_streak = 0; return (None, None); }
    };
    let span = up.saturating_sub(w.answer_mark_up.unwrap_or(up));
    let answered = now_answers.answered.saturating_sub(mark.answered);
    let back = now_answers.handed_back.saturating_sub(mark.handed_back);
    if span < s.answer_sample_s || answered + back < s.answer_min_calls {
        return (None, None);
    }
    let calls = answered + back;
    let share = back as f64 / calls as f64;
    let unanswered = now_answers.unanswered.saturating_sub(mark.unanswered);
    let per_min = unanswered as f64 * 60.0 / span as f64;
    let base = w.baseline.clone().unwrap_or_default();
    let handback_limit = base.handback_share.map(|b| (s.answer_x * b).max(b + s.answer_points / 100.0));
    let rate_limit = (s.answer_unanswered_per_min > 0.0)
        .then(|| s.answer_unanswered_per_min.max(s.answer_x * base.unanswered_per_min.unwrap_or(0.0)));
    let mut broke = Vec::new();
    if handback_limit.is_some_and(|lim| share > lim) { broke.push("handback"); }
    if rate_limit.is_some_and(|lim| per_min > lim) { broke.push("unanswered"); }
    // The mark always moves forward, so the next sample is a fresh interval of calls.
    w.answer_mark = Some(now_answers);
    w.answer_mark_up = Some(up);
    w.answer_mark_pid = r.pid;
    let said = format!("handback {:.1}% of {calls} hooks in {span} s (pre-flip {}, limit {}), unanswered {unanswered} ({per_min:.1}/min; limit {})",
        100.0 * share,
        base.handback_share.map_or("unread".to_owned(), |b| format!("{:.1}%", 100.0 * b)),
        handback_limit.map_or("none".to_owned(), |l| format!("{:.1}%", 100.0 * l)),
        rate_limit.map_or("none".to_owned(), |l| format!("{l:.1}/min")));
    if broke.is_empty() { w.answer_streak = 0; return (None, None); }
    w.answer_streak += 1;
    if w.answer_streak < s.answer_samples {
        return (None, Some(format!("front answers broke on {} of {} consecutive samples needed ({}): {said}", w.answer_streak, s.answer_samples, broke.join("+"))));
    }
    (Some(format!("front answers broke on {} consecutive samples ({}): {said}", w.answer_streak, broke.join("+"))), None)
}

/// The front's uptime and call count from its `ops.stats` data, when the answer is the process systemd names.
pub fn stats_fields(data: &serde_json::Value, pid: u32) -> Option<(u64, Option<u64>)> {
    if data.get("pid")?.as_u64()? != u64::from(pid) { return None; }
    Some((data.get("uptime_s")?.as_u64()?, data.get("totals").and_then(|t| t.get("calls")).and_then(serde_json::Value::as_u64)))
}

/// The service unit whose cgroup holds this process, from /proc/self/cgroup's text, as the fleet client reads it (unitkey.go
/// unitOf): the leaf of the unified line when it names a .service. A shell or a seat's scope reads None.
pub fn unit_of(cgroup: &str) -> Option<String> {
    cgroup.trim().lines().find_map(|line| {
        let mut parts = line.splitn(3, ':');
        let (Some("0"), Some(_), Some(path)) = (parts.next(), parts.next(), parts.next()) else { return None };
        let leaf = path.rsplit('/').next().unwrap_or_default();
        (leaf.ends_with(".service") && leaf != ".service").then(|| leaf.to_owned())
    })
}

/// The service unit this process runs in, or None (run by hand, or the cgroup unread).
pub fn self_unit() -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(Path::new("/proc/self/cgroup")).ok()?;
    unit_of(&String::from_utf8_lossy(&bytes))
}

/// Whether the unit map enrols `unit` with a key the client would take (unitkey.go unitKey: a named identity, an absolute
/// key path, a regular file). Err says why not.
pub fn unit_enrolment(map: &Path, unit: &str) -> Result<(), String> {
    let bytes = fleetd_infra::fs::read_regular(map).map_err(|e| format!("{} does not read ({e})", map.display()))?;
    let doc: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| format!("{} is not JSON ({e})", map.display()))?;
    let entry = doc.get("units").and_then(|u| u.get(unit)).ok_or_else(|| format!("{} enrols no {unit}", map.display()))?;
    if entry.get("name").and_then(serde_json::Value::as_str).is_none_or(str::is_empty) {
        return Err(format!("its entry in {} names no identity", map.display()));
    }
    let key = entry.get("key").and_then(serde_json::Value::as_str).map(PathBuf::from).filter(|k| k.is_absolute())
        .ok_or_else(|| format!("its entry in {} names no absolute key file", map.display()))?;
    if !std::fs::metadata(&key).is_ok_and(|m| m.is_file()) {
        return Err(format!("its key file {} is not a file", key.display()));
    }
    Ok(())
}

/// What a refused notice adds to the tick's line: the unit the post ran as and, when the map enrols no key for it, the
/// enrol command an operator runs. A tick in no service unit (run by hand) names the unit its timer runs, the one the
/// follower writes from UNIT_BASE, said as its timer's unit so it is never read as the caller's. An enrolled unit is named
/// too, and only that: the map cannot prove the key loads or the client's identity matches, so the refusal stands as said.
pub fn refusal_note(s: &WatchSettings) -> String {
    let timer_unit = format!("{}.service", crate::release_follower::UNIT_BASE);
    let (unit, lead) = match s.own_unit.as_deref() {
        Some(unit) => (unit, String::new()),
        None => (timer_unit.as_str(), "; this tick runs in no service unit, so no unit key signs its notice; its timer's unit".to_owned()),
    };
    let enrolled = match s.unit_map.as_deref() {
        Some(map) => unit_enrolment(map, unit),
        None => Err("no unit map is bound".to_owned()),
    };
    match enrolled {
        Ok(()) => format!("{lead}{}{unit} is enrolled", if lead.is_empty() { "; " } else { " " }),
        Err(why) => format!("{lead}{}{unit} has no enrolled key ({why}); enrol it: fleet unit enrol {unit} --apply", if lead.is_empty() { "; " } else { " " }),
    }
}

pub fn notice_argv(s: &WatchSettings, sha: &str, text: &str) -> Vec<String> {
    ["fleet", "chat", "post", "--idempotency-key", &format!("current-follow-watch-{sha}"), "--room", &s.notice_room, "--", text]
        .map(str::to_owned).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const SHA: &str = "6b67b5d6cf118906187dc3fae1b1be839cf5fa05";
    const PREV: &str = "d5752c5c2b659da335b4b5f6057157f20511d42e";

    fn on() -> WatchSettings {
        WatchSettings { window_s: 1200, revert: true, cores_max: 0.8, sustain_s: 300, warm_s: 420, call_rate_x: 1.5, baseline_s: 60, unanswered_ticks: 2, unit_cores_max: 0.8, unit_sustain_s: 300, unit_warm_s: 420, answer_samples: 3, answer_sample_s: 60, answer_min_calls: 100, answer_x: 2.0, answer_points: 5.0, answer_unanswered_per_min: 3.0, notice_room: "release".to_owned(), own_unit: None, unit_map: None }
    }

    #[test]
    fn unit_of_reads_the_service_leaf_as_the_client_does() {
        let svc = "0::/user.slice/user-1000.slice/user@1000.service/fleet.slice/fleet-x-follow.service\n";
        assert_eq!(unit_of(svc).as_deref(), Some("fleet-x-follow.service"));
        assert_eq!(unit_of("0::/user.slice/user-1000.slice/user@1000.service/app.slice/seat-1.scope\n"), None, "a seat's scope");
        assert_eq!(unit_of("0::/user.slice/user-1000.slice/user@1000.service/init.scope\n"), None, "the user manager is no unit");
        assert_eq!(unit_of("1:name=systemd:/x.service\n"), None, "only the unified line");
    }

    fn armed(baseline: Option<Baseline>) -> Watch {
        Watch { sha: SHA.to_owned(), previous: PREV.to_owned(), armed_at: 10_000, pid: 7, restarts: 0, baseline, points: vec![], unanswered: 0, units: vec![], unit_floor: BTreeMap::new(), unit_floor_known: true, unit_points: BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0 }
    }

    /// The front at uptime `up` having burned `cores` since 0 and answered `rate` calls/s.
    fn at(up: u64, cores: f64, rate: f64) -> Result<Sample, String> {
        Ok(Sample { pid: 7, restarts: 0, cpu_ns: Some((up as f64 * cores * 1e9) as u64), up_s: Some(up), calls: Some((up as f64 * rate) as u64), answers: None })
    }

    fn base(cores: f64, rate: f64) -> Option<Baseline> { Some(Baseline { cores: Some(cores), calls_per_s: Some(rate), span_s: 300, ..Baseline::default() }) }

    #[test]
    fn a_front_burning_past_the_limit_for_the_sustain_span_breaches_at_flat_traffic() {
        let (s, mut w) = (on(), armed(base(0.2, 4.0)));
        assert!(matches!(judge(&mut w, at(300, 1.5, 4.0), 10_300, &s), Verdict::Open(l) if l.contains("start-up")));
        assert!(matches!(judge(&mut w, at(600, 1.5, 4.0), 10_600, &s), Verdict::Open(l) if l.contains("first cores sample")));
        match judge(&mut w, at(900, 1.5, 4.0), 10_900, &s) {
            Verdict::Breach(why) => assert!(why.contains("1.50 cores over 300 s") && why.contains("pre-flip 0.20"), "{why}"),
            v => panic!("a sustained burn at flat traffic breaches, got {v:?}"),
        }
    }

    #[test]
    fn a_risen_or_unread_call_rate_holds_the_cores_breach() {
        let s = on();
        let mut w = armed(base(0.2, 2.0));
        let _ = judge(&mut w, at(600, 1.5, 4.0), 10_600, &s);
        assert!(matches!(judge(&mut w, at(900, 1.5, 4.0), 10_900, &s), Verdict::Open(l) if l.contains("held: the front's call rate 7200/h -> 14400/h")));
        let mut w = armed(Some(Baseline { cores: Some(0.2), calls_per_s: None, span_s: 300, ..Baseline::default() }));
        let _ = judge(&mut w, at(600, 1.5, 4.0), 10_600, &s);
        assert!(matches!(judge(&mut w, at(900, 1.5, 4.0), 10_900, &s), Verdict::Open(l) if l.contains("held UNKNOWN")));
        // 0 judges the cores alone, as before d15202316f.
        let mut w = armed(base(0.2, 2.0));
        let off = WatchSettings { call_rate_x: 0.0, ..on() };
        let _ = judge(&mut w, at(600, 1.5, 4.0), 10_600, &off);
        assert!(matches!(judge(&mut w, at(900, 1.5, 4.0), 10_900, &off), Verdict::Breach(_)));
    }

    #[test]
    fn a_steady_front_passes_when_the_window_runs_out_and_a_busy_one_before_it_stays_open() {
        let s = on();
        let mut w = armed(base(0.2, 4.0));
        let _ = judge(&mut w, at(600, 0.3, 4.0), 10_600, &s);
        assert!(matches!(judge(&mut w, at(900, 0.3, 4.0), 10_900, &s), Verdict::Open(_)));
        assert!(matches!(judge(&mut w, at(1200, 0.3, 4.0), 11_200, &s), Verdict::Passed(l) if l.contains("watch_s 1200")));
    }

    #[test]
    fn a_crash_breaches_a_dark_front_breaches_on_its_second_tick_and_unread_systemd_never_does() {
        let s = on();
        let mut w = armed(None);
        assert!(matches!(judge(&mut w, Ok(Sample { pid: 9, restarts: 1, ..Sample::default() }), 10_100, &s), Verdict::Breach(l) if l.contains("NRestarts 0 -> 1")));
        let mut w = armed(None);
        let dark = || Ok(Sample { pid: 7, restarts: 0, cpu_ns: Some(1), up_s: None, calls: None, answers: None });
        assert!(matches!(judge(&mut w, dark(), 10_100, &s), Verdict::Open(_)));
        assert!(matches!(judge(&mut w, dark(), 10_400, &s), Verdict::Breach(l) if l.contains("2 watch ticks")));
        let mut w = armed(None);
        assert!(matches!(judge(&mut w, Err("MainPID unread".to_owned()), 10_100, &s), Verdict::Open(l) if l.contains("UNKNOWN")));
        assert!(matches!(judge(&mut w, Err("MainPID unread".to_owned()), 20_000, &s), Verdict::Passed(_)));
    }

    #[test]
    fn only_consecutive_unanswered_ticks_on_one_process_breach() {
        let s = on();
        let dark = |pid| Ok(Sample { pid, ..Sample::default() });
        let mut w = armed(None);
        assert!(matches!(judge(&mut w, dark(7), 10_100, &s), Verdict::Open(_)));
        assert!(matches!(judge(&mut w, Err("MainPID unread".into()), 10_400, &s), Verdict::Open(_)));
        assert!(matches!(judge(&mut w, dark(7), 10_700, &s), Verdict::Open(_)), "UNKNOWN interrupts the streak");
        assert!(matches!(judge(&mut w, dark(8), 11_000, &s), Verdict::Open(_)), "a new PID starts its own streak");
        assert!(matches!(judge(&mut w, dark(8), 11_100, &s), Verdict::Breach(_)));
    }

    #[test]
    fn a_reload_restarts_the_samples_and_baseline_reads_one_process_only() {
        let s = on();
        let mut w = armed(base(0.2, 4.0));
        let _ = judge(&mut w, at(600, 1.5, 4.0), 10_600, &s);
        let moved = Ok(Sample { pid: 8, ..at(700, 1.5, 4.0).expect("sample") });
        assert!(matches!(judge(&mut w, moved, 10_900, &s), Verdict::Open(l) if l.contains("main pid 7 -> 8")));
        let (a, b) = (at(100, 0.5, 2.0).expect("a"), at(160, 0.5, 2.0).expect("b"));
        let got = baseline(&a, &b).expect("rates");
        assert!((got.cores.expect("cores") - 0.5).abs() < 0.01 && (got.calls_per_s.expect("rate") - 2.0).abs() < 0.05, "{got:?}");
        assert_eq!(baseline(&a, &Sample { pid: 8, ..b }), None);
    }

    #[test]
    fn stats_fields_read_only_the_process_systemd_names() {
        let data = serde_json::json!({"pid": 952574, "uptime_s": 437, "totals": {"calls": 2310}});
        assert_eq!(stats_fields(&data, 952574), Some((437, Some(2310))));
        assert_eq!(stats_fields(&data, 1), None);
    }

    fn unit_watch(units: &[&str], floors: &[(&str, f64)]) -> Watch {
        Watch { units: units.iter().map(|u| (*u).to_owned()).collect(), unit_floor: floors.iter().map(|(u, c)| ((*u).to_owned(), Some(*c))).collect(), unit_floor_known: true, 
            ..armed(None) }
    }
    fn ur(cpu_s: f64, up_s: u64) -> UnitReading { UnitReading { cpu_s, up_s } }
    fn units(pairs: &[(&str, f64, u64)]) -> BTreeMap<String, Option<UnitReading>> {
        pairs.iter().map(|(u, c, up)| ((*u).to_owned(), Some(ur(*c, *up)))).collect()
    }

    #[test]
    fn a_release_unit_that_burns_past_the_limit_for_the_sustain_span_breaches() {
        let s = WatchSettings { unit_cores_max: 0.8, unit_sustain_s: 300, unit_warm_s: 420, ..on() };
        let mut w = unit_watch(&["fleet-pub.service", "fleet-old.service"], &[("fleet-old.service", 2.0)]);
        // warm-up: up 300 s is inside unit_warm_s 420 s, so nothing is sampled yet.
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 360.0, 300), ("fleet-old.service", 10000.0, 5000)])), 10_300, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.starts_with("start-up:") && l.contains("sampled 0 unit(s)")), "inside the start-up nothing is sampled: {b:?} {l:?}");
        // first post-warm sample, then a span of 300 s burning 1.0 core/s over the 0.1 floor (0.9 > 0.8): breach.
        let (b, _) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 720.0, 600), ("fleet-old.service", 10600.0, 5300)])), 10_600, &s);
        assert!(b.is_none(), "one sample cannot span: {b:?}");
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 1080.0, 900), ("fleet-old.service", 11200.0, 5600)])), 10_900, &s);
        let why = b.expect("a sustained burn over the limit breaches");
        assert!(why.contains("fleet-pub.service") && why.contains("1.20 cores over 300 s") && why.contains("none: new"), "{why} {l:?}");
        assert!(!why.contains("fleet-old.service"), "a unit up since before the arm is not the release's: {why}");
    }

    /// A burn at a shorter span keeps the watch open; a unit that restarted starts its samples again; an unread units
    /// read or a burning unit inside its warm-up never reverts a release.
    #[test]
    fn a_short_span_pending_and_unread_units_never_revert_a_release() {
        let s = WatchSettings { unit_cores_max: 0.8, unit_sustain_s: 300, unit_warm_s: 420, ..on() };
        let mut w = unit_watch(&["fleet-pub.service"], &[("fleet-pub.service", 0.2)]);
        let _ = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 720.0, 600)])), 10_600, &s);
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 900.0, 750)])), 10_750, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("not yet for 300 s")), "{b:?} {l:?}");
        // A restart (uptime below the newest sample) clears the samples: the breach reads from the new process's start.
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 600.0, 500)])), 10_800, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("first sample")), "{b:?} {l:?}");
        assert!(w.unit_points["fleet-pub.service"].len() <= 2);
        // Unread: UNKNOWN, no breach.
        let mut w = unit_watch(&["fleet-pub.service"], &[]);
        let (b, l) = judge_units(&mut w, None, 10_300, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("UNKNOWN")), "{b:?} {l:?}");
        // A failed arm read leaves every floor UNKNOWN: the unit is named, and nothing reverts.
        let mut w = unit_watch(&["fleet-pub.service"], &[]);
        w.unit_floor_known = false;
        let _ = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 720.0, 600)])), 10_600, &s);
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 1080.0, 900)])), 10_900, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("pre-flip cores UNKNOWN for fleet-pub.service") && l.contains("sampled 1 unit(s)")), "{b:?} {l:?}");
        // unit_cores_max 0 judges no release units.
        let off = WatchSettings { unit_cores_max: 0.0, ..s.clone() };
        let mut w = unit_watch(&["fleet-pub.service"], &[]);
        let _ = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 720.0, 600)])), 10_600, &off);
        let (b, _) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 1080.0, 900)])), 10_900, &off);
        assert!(b.is_none());
    }

    /// The release's units are read from the unit directory the follower owns: a service whose ExecStart or
    /// WorkingDirectory names a release or the estate's live link; a timer or a foreign unit is not one.
    #[test]
    fn release_units_are_the_services_naming_a_release_or_live() {
        let t = std::env::temp_dir().join(format!("release-follow-watch-units-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let estate = t.join("estate/runtime");
        let units = t.join("units");
        std::fs::create_dir_all(units.join("fleet-fleetd-current.service.d")).unwrap();
        let put = |name: &str, body: &str| std::fs::write(units.join(name), body).unwrap();
        put("fleet-fabd.service", &format!("[Service]\nWorkingDirectory={}\nExecStart={}/bin/fleetd tick fabd_node\n", estate.join("releases").join(SHA).display(), estate.join("releases").join(SHA).display()));
        put("fleet-fab2.service", &format!("[Service]\nExecStart={}/bin/fleetd tick\n", estate.join("live").display()));
        put("fleet-foreign.service", "[Service]\nExecStart=/usr/bin/true\n");
        put("fleet-pub.timer", &format!("[Timer]\nExecStart={}/bin/fleetd\n", estate.join("live").display()));
        std::fs::write(units.join("fleet-fleetd-current.service.d/30-front.conf"), format!("ExecStart={}/live/bin/fleetd\n", estate.display())).unwrap();
        let got = release_unit_names(&units, &estate);
        assert_eq!(got, vec!["fleet-fab2.service".to_owned(), "fleet-fabd.service".to_owned()], "{got:?}");
        let _ = std::fs::remove_dir_all(&t);
    }

    fn answers(answered: u64, handed_back: u64, unanswered: u64) -> Option<Answers> { Some(Answers { answered, handed_back, unanswered }) }
    fn fr(up: u64, a: Option<Answers>) -> Sample {
        Sample { pid: 7, restarts: 0, cpu_ns: Some(up * 1_000_000), up_s: Some(up), calls: Some(up * 4), answers: a }
    }
    fn answer_watch(base: Option<Baseline>) -> Watch { Watch { baseline: base, ..armed(None) } }
    fn answer_base(share: f64, rate: f64) -> Option<Baseline> {
        Some(Baseline { handback_share: Some(share), unanswered_per_min: Some(rate), ..Baseline::default() })
    }

    #[test]
    fn a_handback_or_unanswered_rate_breach_needs_three_samples_in_a_row() {
        let s = WatchSettings { answer_samples: 3, answer_sample_s: 60, answer_min_calls: 100, answer_x: 2.0, answer_points: 5.0,
            answer_unanswered_per_min: 3.0, ..on() };
        let mut w = answer_watch(answer_base(0.01, 0.5));
        // Mark: 0 answered, 0 handed back, 0 unanswered at up 500.
        let (b, l) = judge_answers(&mut w, &fr(500, answers(0, 0, 0)), &s);
        assert!(b.is_none() && l.is_none(), "{b:?} {l:?}");
        // Sample 1 at up 560: 100 answered, 10 handed back (share 9.1% > limit max(2%, 1%+5%=6%)): streak 1, pending.
        let (b, l) = judge_answers(&mut w, &fr(560, answers(100, 10, 0)), &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("1 of 3 consecutive samples needed (handback)")), "{b:?} {l:?}");
        // Sample 2 at up 620: 100 answered, 10 handed back again: streak 2.
        let (b, l) = judge_answers(&mut w, &fr(620, answers(200, 20, 0)), &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("2 of 3")), "{b:?} {l:?}");
        // A clean sample at up 680 (100 answered, 1 handed back: 1% <= 6%) restarts the count.
        let (b, l) = judge_answers(&mut w, &fr(680, answers(300, 21, 0)), &s);
        assert!(b.is_none() && l.is_none(), "{b:?} {l:?}");
        assert_eq!(w.answer_streak, 0);
        // Three breaching samples in a row: the third breaches.
        let _ = judge_answers(&mut w, &fr(740, answers(400, 31, 0)), &s);
        let _ = judge_answers(&mut w, &fr(800, answers(500, 41, 0)), &s);
        let (b, _) = judge_answers(&mut w, &fr(860, answers(600, 51, 0)), &s);
        let why = b.expect("three consecutive handback breaches revert");
        assert!(why.contains("3 consecutive samples (handback)") && why.contains("handback 9.1% of 110 hooks in 60 s"), "{why}");
    }

    /// The unanswered rate breaches past max(3/min, 2x the pre-flip 0.5/min) = 3/min: 4 unanswered in 60 s is 4.0/min,
    /// and one oversized command's single miss (1 unanswered in a busy 60 s interval) reads 0.5/min and never breaches.
    #[test]
    fn an_unanswered_rate_breaches_past_its_floor_and_one_miss_never_does() {
        let s = WatchSettings { answer_samples: 3, answer_sample_s: 60, answer_min_calls: 100, answer_x: 2.0, answer_points: 5.0,
            answer_unanswered_per_min: 3.0, ..on() };
        let mut w = answer_watch(answer_base(0.01, 0.5));
        let _ = judge_answers(&mut w, &fr(500, answers(0, 0, 0)), &s);
        // One unanswered call in a 60 s interval holding 500 answered: 1.0/min <= 3.0/min, a clean sample.
        let (b, l) = judge_answers(&mut w, &fr(560, answers(500, 0, 1)), &s);
        assert!(b.is_none() && l.is_none(), "a single miss never breaches: {b:?} {l:?}");
        assert_eq!(w.answer_streak, 0);
        // 4 unanswered in the next 60 s: 4.0/min > 3.0/min, streak 1.
        let (b, l) = judge_answers(&mut w, &fr(620, answers(1000, 0, 5)), &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("unanswered")), "{b:?} {l:?}");
        // A rate that is set to 0 judges no rate at all.
        let off = WatchSettings { answer_unanswered_per_min: 0.0, ..s.clone() };
        let mut w2 = answer_watch(answer_base(0.01, 0.5));
        let _ = judge_answers(&mut w2, &fr(500, answers(0, 0, 0)), &off);
        let (b, l) = judge_answers(&mut w2, &fr(560, answers(500, 0, 50)), &off);
        assert!(b.is_none() && l.is_none(), "{b:?} {l:?}");
    }

    /// A process that restarted (a new pid, or an uptime that went back) re-marks and reads nothing; an unread answers
    /// field is UNKNOWN, never a breach; answers judge at any hub load (no load input is read).
    #[test]
    fn a_restart_remarking_or_unread_answers_never_breach() {
        let s = WatchSettings { answer_samples: 3, answer_sample_s: 60, answer_min_calls: 100, answer_x: 2.0, answer_points: 5.0,
            answer_unanswered_per_min: 3.0, ..on() };
        let mut w = answer_watch(answer_base(0.01, 0.5));
        let _ = judge_answers(&mut w, &fr(500, answers(0, 0, 0)), &s);
        let (b, l) = judge_answers(&mut w, &fr(560, answers(500, 100, 0)), &s);
        assert!(b.is_none() && l.is_some(), "one breaching sample pending: {b:?} {l:?}");
        // The front restarted: up went back to 5 and pid changed. The mark is taken from this reading; nothing is judged.
        let mut moved = fr(5, answers(10, 2, 0)); moved.pid = 8;
        let (b, l) = judge_answers(&mut w, &moved, &s);
        assert!(b.is_none() && l.is_none(), "{b:?} {l:?}");
        assert_eq!(w.answer_streak, 0);
        // Same pid but an unread answers field: UNKNOWN, never a breach.
        let (b, l) = judge_answers(&mut w, &Sample { answers: None, ..fr(100, None) }, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("UNKNOWN") || l.contains("unread")), "{b:?} {l:?}");
    }
}
