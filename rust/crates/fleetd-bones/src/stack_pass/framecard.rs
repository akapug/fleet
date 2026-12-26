//! THE CLASS. A breach page named a suspect or a total; the seat cured the suspect; nobody broke the breached
//! number down by its own parts. Every cure of "the Python front over a core" aimed at the bones clock, which a
//! per-thread read of the front then showed was 19% of its CPU (lane-wait 24%, hook-after 19%, the land meter 11%).
//!
//! PARTS SOURCES, each read once when a page is composed, never per tick:
//! - `front_cpu`: the front's CPU by thread-name prefix, from `/proc/<pid>/task/*/stat` read twice. The page site takes
//!   the first read when the breach opens ([`sample`]) and the second when its page is sent, so the parts cover the
//!   breach's own window and the page call never waits ([`FrontRead::Onset`]); a caller with no first read waits
//!   `stack.breakdown_window_s` between the two ([`FrontRead::Wait`]).
//! - `hook_p99`: the steady calls each front answered (the hub reading's both-fronts counts) and every rung's wall
//!   across events where the hook host's rung table is at hand.
//! - `births`: the by-cgroup split the births item already read at the look, reused.
//!
//! A part fleet cannot read says UNKNOWN with why, never a guess; a breached item with no parts source says so.
//! `stack.breach_breakdown` off: every card is empty and the page reads as before.

use super::births::{from_what, Slice};
use super::{fmt_g, LayerState, NativeFronts, StackItem};
use fleetd_infra::time::pk_span;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub const USER_HZ: u64 = 100;

/// The stack items whose number has a parts source here, by the item name the stack prints, and that source's kind.
/// Code names, not a tunable: a renamed item renames here.
const ITEM_KINDS: [(&str, &str); 5] = [
    ("bones clock cpu", "front_cpu"),
    ("bones clock job", "clock_job"),
    ("hook p99", "hook_p99"),
    ("hook steady-state p99", "hook_p99"),
    ("task births", "births"),
];

#[derive(Clone, Debug, PartialEq)]
pub struct FrameCardSettings {
    /// `stack.breach_breakdown` (true): whether a breach page carries its card when first sent.
    pub enabled: bool,
    /// `stack.breakdown_window_s` (3.0, 0.1..30): seconds between the two thread reads of a caller with no onset read.
    pub window_s: f64,
    /// `stack.breakdown_top` (5, 1..20): parts a PARTS line names before it counts the rest as other names.
    pub top: usize,
    /// `stack.breakdown_max_lines` (4, 2..8): the most lines a card adds to one page, FRAME included.
    pub max_lines: usize,
    /// `stack.breakdown_frame_line`: the frame question a card ends with.
    pub frame_line: String,
    /// `stack.breakdown_cure_missed_line`: what a cure that did not move its number says before the FRAME line (read by
    /// the land meter's revert row, duty 4's site).
    pub cure_missed_line: String,
}

impl Default for FrameCardSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            window_s: 3.0,
            top: 5,
            max_lines: 4,
            frame_line: "FRAME: what is this number for one level up, and can the largest part be removed from the path \
                         rather than tuned? Card + cold read: fleet store get premise:question-the-frame-before-the-second-attempt"
                .into(),
            cure_missed_line: "this cure moved the number less than its band: before a second cure, question the frame".into(),
        }
    }
}

impl FrameCardSettings {
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let d = Self::default();
        let num = |key: &str, lo: f64, hi: f64| values.get(key).and_then(Value::as_f64).filter(|v| (lo..=hi).contains(v));
        let count = |key: &str, lo: u64, hi: u64| {
            values.get(key).and_then(Value::as_u64).filter(|v| (lo..=hi).contains(v)).map(|v| v as usize)
        };
        let text = |key: &str| values.get(key).and_then(Value::as_str).map(str::to_owned);
        Self {
            enabled: values.get("stack.breach_breakdown").and_then(Value::as_bool).unwrap_or(d.enabled),
            window_s: num("stack.breakdown_window_s", 0.1, 30.0).unwrap_or(d.window_s),
            top: count("stack.breakdown_top", 1, 20).unwrap_or(d.top),
            max_lines: count("stack.breakdown_max_lines", 2, 8).unwrap_or(d.max_lines),
            frame_line: text("stack.breakdown_frame_line").unwrap_or(d.frame_line),
            cure_missed_line: text("stack.breakdown_cure_missed_line").unwrap_or(d.cure_missed_line),
        }
    }
}

/// One read of a process's threads: {tid: (name, utime + stime ticks)}, or why its task dir did not read.
#[derive(Clone, Debug, PartialEq)]
pub enum Sample {
    Read { pid: u32, at: f64, ticks: BTreeMap<String, (String, u64)> },
    Unread { pid: u32, why: String },
}

/// The parts between two thread reads, largest first: (prefix, ticks spent, threads under it).
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadParts {
    pub total_ticks: u64,
    pub hz: u64,
    pub window_s: f64,
    pub threads: usize,
    pub parts: Vec<(String, u64, usize)>,
}

/// How a front CPU part reads the front's threads.
pub enum FrontRead<'a> {
    /// The page site's onset read (None: none was taken) against a second read now: the breach's own window, no wait.
    Onset { baseline: Option<&'a Sample>, now: f64 },
    /// No onset read: two reads `stack.breakdown_window_s` apart, `sleep` between them.
    Wait { sleep: &'a dyn Fn(f64) },
}

/// One thread-level hook rung row: (name, calls, wall ms); a `<rung>/<step>` name is inside its rung.
pub type Rung = (String, u64, f64);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RungEvent {
    pub wall_ms: f64,
    pub outside_ms: f64,
    pub rungs: Vec<Rung>,
}

/// What a card reads its parts from, each already held by the page site (nothing here reads a sensor again).
pub struct Facts<'a> {
    pub pid: u32,
    pub proc_root: &'a Path,
    pub front: FrontRead<'a>,
    /// The hub reading's native front counts; None: no reading.
    pub native: Option<&'a NativeFronts>,
    /// The Python front's steady call count from its tail summary; None: its tail did not read.
    pub python_steady: Option<u64>,
    /// The hook host's rung table by event; None: no hook host in this process.
    pub rungs: Option<&'a BTreeMap<String, RungEvent>>,
    /// The births slice the look took (births.rs `attribute`); None: not taken this look.
    pub births_from: Option<&'a Slice>,
    /// The newest sub-part timings recorded by the broken `bones clock job` (`Ctx::time_part`), if any.
    pub clock_job_parts: Option<&'a (String, Vec<crate::clock::PartSpent>)>,
}

/// A thread name's prefix: the name up to its first number, less the separators before it (`hook-after-3` ->
/// `hook-after`, `Thread-12 (run)` -> `Thread`); a name that is all number keeps itself.
fn prefix(name: &str) -> String {
    let Some(digit) = name.find(|c: char| c.is_ascii_digit()) else { return name.to_owned() };
    let head = name[..digit].trim_end_matches(['-', '_', '.', ':', ' ']);
    if head.is_empty() { name.to_owned() } else { head.to_owned() }
}

/// {tid: (name, ticks)} of one process's threads, or why its task dir did not read.
fn thread_ticks(proc_root: &Path, pid: u32) -> Result<BTreeMap<String, (String, u64)>, String> {
    let base = proc_root.join(pid.to_string()).join("task");
    let unread = |e: &std::io::Error| format!("{}/{pid}/task unreadable ({})", proc_root.display(), fleetd_infra::unit_census::io_class(e));
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(&base).map_err(|e| unread(&e))? {
        let tid = entry.map_err(|e| unread(&e))?.file_name().to_string_lossy().into_owned();
        let raw = match fleetd_infra::fs::read_regular(&base.join(&tid).join("stat")) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => continue,
        };
        let (Some(open), Some(close)) = (raw.find('('), raw.rfind(')')) else { continue };
        if close <= open {
            continue;
        }
        let fields: Vec<&str> = raw.get(close + 2..).unwrap_or("").split_whitespace().collect();
        let tick = |i: usize| fields.get(i).and_then(|f| f.parse::<u64>().ok());
        if let (Some(user), Some(system)) = (tick(11), tick(12)) {
            out.insert(tid, (raw[open + 1..close].to_owned(), user.saturating_add(system)));
        }
    }
    Ok(out)
}

/// One read of a process's threads at `now`, the first half of a front CPU breakdown, taken when a breach opens.
pub fn sample(pid: u32, proc_root: &Path, now: f64) -> Sample {
    match thread_ticks(proc_root, pid) {
        Ok(ticks) => Sample::Read { pid, at: now, ticks },
        Err(why) => Sample::Unread { pid, why },
    }
}

/// The parts between two reads. A thread born between them counts from zero; one that ended is not counted.
fn diff(first: &BTreeMap<String, (String, u64)>, second: &BTreeMap<String, (String, u64)>, window_s: f64) -> ThreadParts {
    let mut sums: BTreeMap<String, (u64, usize)> = BTreeMap::new();
    for (tid, (name, ticks)) in second {
        let spent = ticks.saturating_sub(first.get(tid).map_or(0, |(_, t)| *t));
        let slot = sums.entry(prefix(name)).or_default();
        slot.0 = slot.0.saturating_add(spent);
        slot.1 += 1;
    }
    let mut parts: Vec<(String, u64, usize)> = sums.into_iter().map(|(k, (t, n))| (k, t, n)).collect();
    parts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ThreadParts {
        total_ticks: parts.iter().fold(0u64, |acc, p| acc.saturating_add(p.1)),
        hz: USER_HZ,
        window_s,
        threads: second.len(),
        parts,
    }
}

/// The parts from an onset read to now, with no wait, or why not: no onset read, one that failed, or one of another
/// process (the front restarted since).
fn since(base: Option<&Sample>, pid: u32, proc_root: &Path, now: f64) -> Result<ThreadParts, String> {
    let (at, first) = match base {
        None => return Err("no thread read at the breach's onset".into()),
        Some(Sample::Unread { why, .. }) => return Err(format!("the onset read failed: {why}")),
        Some(Sample::Read { pid: was, .. }) if *was != pid => {
            return Err(format!("the front restarted since the onset read (pid {was}, now {pid})"))
        }
        Some(Sample::Read { at, ticks, .. }) => (*at, ticks),
    };
    let second = thread_ticks(proc_root, pid)?;
    let window = now - at;
    if window <= 0.0 {
        return Err("no time has passed since the onset read".into());
    }
    Ok(diff(first, &second, window))
}

/// The parts over `window_s` from two reads that far apart (`sleep` between them): for a caller with no onset read.
fn thread_parts(pid: u32, window_s: f64, proc_root: &Path, sleep: &dyn Fn(f64)) -> Result<ThreadParts, String> {
    let first = thread_ticks(proc_root, pid)?;
    sleep(window_s);
    let second = thread_ticks(proc_root, pid)?;
    Ok(diff(&first, &second, window_s))
}

/// Python `"%.0f%%" % (100.0 * part / whole)`, `?` over nothing.
fn pct(part: f64, whole: f64) -> String {
    if whole == 0.0 { "?".into() } else { format!("{:.0}%", 100.0 * part / whole) }
}

fn front_cpu(facts: &Facts, settings: &FrameCardSettings) -> String {
    let pid = facts.pid;
    let got = match &facts.front {
        FrontRead::Onset { baseline, now } => since(*baseline, pid, facts.proc_root, *now),
        FrontRead::Wait { sleep } => thread_parts(pid, settings.window_s, facts.proc_root, *sleep),
    };
    let got = match got {
        Ok(got) => got,
        Err(why) => return format!("PARTS: front pid {pid} CPU by thread: UNKNOWN ({why})"),
    };
    let total = got.total_ticks as f64;
    let core = if got.hz > 0 && got.window_s > 0.0 { 100.0 * total / (got.hz as f64 * got.window_s) } else { 0.0 };
    let window = if got.window_s >= 60.0 { pk_span(got.window_s) } else { format!("{}s", fmt_g(got.window_s)) };
    let head = format!("PARTS: front pid {pid} at {core:.0}% of a core over {window}, by thread");
    if got.total_ticks == 0 {
        return format!("{head}: no CPU spent in the window ({} threads)", got.threads);
    }
    let top = settings.top.min(got.parts.len());
    let mut named: Vec<String> = got.parts[..top]
        .iter()
        .filter(|p| p.1 > 0)
        .map(|(name, ticks, n)| format!("{name} {}{}", pct(*ticks as f64, total), if *n > 1 { format!(" x{n}") } else { String::new() }))
        .collect();
    let rest: Vec<&(String, u64, usize)> = got.parts[top..].iter().filter(|p| p.1 > 0).collect();
    let rest_ticks: u64 = rest.iter().fold(0u64, |acc, p| acc.saturating_add(p.1));
    if rest_ticks > 0 {
        named.push(format!("{} other names {}", rest.len(), pct(rest_ticks as f64, total)));
    }
    format!("{head}: {}", named.join(", "))
}

/// The Python-answered share of the steady hook calls, from the hub reading's both-fronts counts.
fn fronts(native: Option<&NativeFronts>, python: Option<u64>) -> String {
    let native = match native {
        Some(n) if n.error.is_none() => n,
        other => {
            let why = other.and_then(|n| n.error.clone()).unwrap_or_else(|| "no reading".into());
            return match python {
                None => format!("calls by front UNKNOWN (native front unread: {why}; python front unread)"),
                Some(p) => format!("python answered {p} steady calls; native share UNKNOWN ({why})"),
            };
        }
    };
    if let Some(absent) = &native.absent {
        return match python {
            None => format!("calls by front UNKNOWN (python front unread, {absent})"),
            Some(p) => format!("python answered 100% of {p} steady calls (no native front: {absent})"),
        };
    }
    let (answered, back) = (native.answered.count, native.handed_back.count);
    if native.sole {
        return format!("sole native front answered {answered}, handed back {back} (python answers none)");
    }
    let Some(python) = python else {
        return format!("native answered {answered}, handed back {back}; python share UNKNOWN (python front unread)");
    };
    let whole = answered.saturating_add(python);
    format!(
        "python answered {} of {whole} steady calls ({python}; native {answered}, handed back to python {back})",
        pct(python as f64, whole as f64)
    )
}

/// Every rung's wall summed across events, largest first, as shares of the events' whole wall; a sub-step
/// (`<rung>/<step>`) is inside its rung and not added again; the wall no rung named is `outside rungs`.
fn rungs(table: Option<&BTreeMap<String, RungEvent>>, settings: &FrameCardSettings) -> String {
    let Some(table) = table.filter(|t| !t.is_empty()) else {
        return "rungs UNKNOWN (no hook host in this process: `fleet hooks status --json` stats.rungs)".into();
    };
    let (mut whole, mut outside) = (0.0, 0.0);
    let mut walls: BTreeMap<&str, (f64, u64)> = BTreeMap::new();
    for held in table.values() {
        whole += held.wall_ms;
        outside += held.outside_ms;
        for (name, calls, wall) in held.rungs.iter().filter(|r| !r.0.contains('/')) {
            let slot = walls.entry(name.as_str()).or_default();
            slot.0 += wall;
            slot.1 = slot.1.saturating_add(*calls);
        }
    }
    if whole == 0.0 {
        return "rungs: no hook wall recorded since start".into();
    }
    let mut ranked: Vec<(&str, (f64, u64))> = walls.into_iter().collect();
    ranked.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0).then_with(|| a.0.cmp(b.0)));
    let mut named: Vec<String> = ranked
        .iter()
        .take(settings.top)
        .map(|(name, (wall, calls))| format!("{name} {} ({calls} calls)", pct(*wall, whole)))
        .collect();
    if outside != 0.0 {
        named.push(format!("outside rungs {}", pct(outside, whole)));
    }
    format!("rungs by wall since start: {}", named.join(", "))
}

fn clock_job_parts_line(facts: &Facts, settings: &FrameCardSettings) -> String {
    let Some((job, recorded)) = facts.clock_job_parts else {
        return "PARTS: bones clock job: UNKNOWN (no sub-part timings available for this clock job; check fleet q clock --passes)".into();
    };
    if recorded.is_empty() {
        return format!("PARTS: bones clock job ({job}): UNKNOWN (no sub-part timings recorded by {job} yet; check fleet q clock --passes)");
    }
    let mut ranked = recorded.clone();
    ranked.sort_by(|a, b| b.cpu_ms.total_cmp(&a.cpu_ms).then_with(|| a.name.cmp(&b.name)));
    let total: f64 = ranked.iter().map(|p| p.cpu_ms.max(0.0)).sum();
    let top = settings.top.min(ranked.len());
    let mut named: Vec<String> = ranked[..top]
        .iter()
        .map(|p| {
            let share = if total > 0.0 { format!(" {}", pct(p.cpu_ms, total)) } else { String::new() };
            let read = match p.read_bytes {
                Some(b) if b >= 1024 * 1024 => format!(" {:.1}MB", b as f64 / (1024.0 * 1024.0)),
                Some(b) if b >= 64 * 1024 => format!(" {:.0}KB", b as f64 / 1024.0),
                _ => String::new(),
            };
            format!("{} {:.1}ms{share}{read}", p.name, p.cpu_ms)
        })
        .collect();
    let rest_ms: f64 = ranked[top..].iter().map(|p| p.cpu_ms.max(0.0)).sum();
    if ranked.len() > top && rest_ms > 0.0 {
        named.push(format!("{} other parts {:.1}ms {}", ranked.len() - top, rest_ms, pct(rest_ms, total)));
    }
    format!("PARTS: bones clock job ({job}): {}", named.join(", "))
}

/// One `PARTS:` line for `kind` (a source name), or the UNKNOWN line of a number with no parts source here.
fn parts(kind: &str, facts: &Facts, settings: &FrameCardSettings) -> String {
    match kind {
        "front_cpu" => front_cpu(facts, settings),
        "clock_job" => clock_job_parts_line(facts, settings),
        "hook_p99" => format!(
            "PARTS: hook p99 by front: {}; {}",
            fronts(facts.native, facts.python_steady),
            rungs(facts.rungs, settings)
        ),
        "births" => match facts.births_from {
            Some(got @ Slice::Read(_)) => format!("PARTS: task births by cgroup: {}", from_what(Some(got))),
            got => format!("PARTS: task births by cgroup: UNKNOWN ({})", from_what(got)),
        },
        other => format!("PARTS: {other}: UNKNOWN (fleet has no cheap parts read for this number; break it down before a cure)"),
    }
}

/// The card a breach page appends: at most `stack.breakdown_max_lines` lines, `PARTS:` per kind (each once, in
/// order), then `FRAME:`. Empty when `stack.breach_breakdown` is off.
fn for_breach(kinds: &[&str], facts: &Facts, settings: &FrameCardSettings) -> Vec<String> {
    if !settings.enabled {
        return Vec::new();
    }
    let room = settings.max_lines.max(1);
    let mut out: Vec<String> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for kind in kinds {
        if seen.contains(kind) {
            continue;
        }
        seen.push(kind);
        if out.len() + 1 >= room {
            break;
        }
        out.push(parts(kind, facts, settings));
    }
    out.push(settings.frame_line.clone());
    out
}

/// The card for a layer's broken items: each item's source kind ([`ITEM_KINDS`]), an item with no source named as itself.
pub fn for_items(items: &[StackItem], facts: &Facts, settings: &FrameCardSettings) -> Vec<String> {
    let kinds: Vec<&str> = items
        .iter()
        // A CPU reading that names its processes is its own parts read.
        .filter(|i| i.state == LayerState::Broken && !i.reading.contains(super::hub::MOST_CPU))
        .map(|i| ITEM_KINDS.iter().find(|(name, _)| *name == i.item).map_or(i.item.as_str(), |(_, kind)| *kind))
        .collect();
    for_breach(&kinds, facts, settings)
}

pub fn cure_missed(what: &str, settings: &FrameCardSettings, read: bool) -> Vec<String> {
    if !settings.enabled {
        return Vec::new();
    }
    let said = if read {
        settings.cure_missed_line.as_str()
    } else {
        "UNKNOWN (no reading since it)"
    };
    vec![
        format!("CURE: {what}: {said}"),
        settings.frame_line.clone(),
    ]
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn sample_handles_inverted_parens_and_u64_max_ticks_in_stat() {
        let dir = std::env::temp_dir().join(format!("g5-framecard-w2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let t1 = dir.join("42/task/1");
        let t2 = dir.join("42/task/2");
        std::fs::create_dir_all(&t1).unwrap();
        std::fs::create_dir_all(&t2).unwrap();
        std::fs::write(t1.join("stat"), "1 ) ( R 0 0 0 0 0 0 0 0 0 0 1 2\n").unwrap();
        std::fs::write(
            t2.join("stat"),
            format!("2 (ok) R 0 0 0 0 0 0 0 0 0 0 {} 1\n", u64::MAX),
        )
        .unwrap();
        let got = sample(42, &dir, 100.0);
        let _ = std::fs::remove_dir_all(&dir);
        match got {
            Sample::Read { ticks, .. } => {
                assert!(!ticks.contains_key("1"));
                assert_eq!(ticks.get("2"), Some(&("ok".to_string(), u64::MAX)));
            }
            Sample::Unread { why, .. } => panic!("expected Sample::Read, got Unread({why})"),
        }
    }
}
