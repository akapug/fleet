
use crate::clock::{hold, Cost, Outcome, PassRecord, Shared};
use crate::holder::Keeper;
use crate::kernel::{clock_hm, secs, Held, Kernel, State};
use crate::heal::{self, HealSettings};
use crate::loops::Loops;
use crate::registry::Registration;
use fleetd_infra::duty::CliAnswer;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// The kernel's own reads; no projection may take these names.
pub const BUILT_IN: [&str; 5] = ["events", "subscriptions", "obligations", "sources", "clock"];

pub const USAGE: &str = "usage: fleet q [PROJECTION [FILTER...]]
  One read over fleetd's kernel (docs/duty5-bones.md). No PROJECTION lists them with their owner and runs. events
  [--since SEQ] [--type PREFIX] [--full], subscriptions, obligations [--all], sources and clock [--top N] are the kernel's own.
  clock ranks the clock's jobs by CPU, with each one's last trigger, and says what the clock spends at rest.";

const JOBS_USAGE: &str = "usage: fleet jobs [list] [--json]
  Every scheduled job this server registers (ledger/duty5.jsonl): the unit timers with their schedule and their units'
  state, and the clock's jobs, each with the duty that owns its body and its last run. Units are the door's: it renders
  and installs each at the cut, so `install` and `run` are not verbs here.";

const DOOR: &str = "is the door's here: it renders and installs each unit timer at the cut. `fleet jobs` lists them with their units' state";

const Q_WAIT: Duration = Duration::from_secs(10);
const EVENTS_SHOWN: usize = 200;
const EVENT_DATA_CHARS: usize = 160;
const CLOCK_TOP: usize = 25;
const REST_WINDOW: Duration = Duration::from_secs(600);
const REST_CPU_BUDGET_PCT: f64 = 1.0;

/// The `fleet q` modes every duty's map names (ledger `invocation:q:*` rows), with the duty whose projection each is.
const Q_LEDGERS: [&str; 3] = [
    include_str!("../../../../ledger/duty5.jsonl"),
    include_str!("../../../../ledger/duty8.jsonl"),
    include_str!("../../../../ledger/duty10.jsonl"),
];

#[derive(Deserialize)]
struct QRow {
    id: String,
    #[serde(default)]
    producer_duty: Value,
}

fn q_modes() -> BTreeMap<String, Option<u8>> {
    let mut out = BTreeMap::new();
    for line in Q_LEDGERS.iter().flat_map(|l| l.lines()) {
        if let Ok(row) = fleetd_infra::json::decode::<QRow>(line.as_bytes()) {
            if let Some(mode) = row.id.strip_prefix("invocation:q:fleet q ") {
                let duty = row
                    .producer_duty
                    .as_u64()
                    .and_then(|d| u8::try_from(d).ok());
                out.insert(
                    mode.split_whitespace().next().unwrap_or(mode).to_string(),
                    duty,
                );
            }
        }
    }
    out
}

use fleetd_infra::argv::asks_help;

fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_owned).collect()
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).map(String::as_str)
}

fn refused(line: String, rc: i32) -> CliAnswer {
    CliAnswer {
        lines: vec![line],
        notes: Vec::new(),
        rc,
    }
}

pub fn cli(
    shared: &Shared,
    kernel: &Kernel,
    regs: &[Registration],
    keeper: &Arc<Mutex<Option<Keeper>>>,
    (loops, healing): (&Loops, Option<&heal::Fold>),
    words: &[String],
    by: Option<&str>,
    cwd: Option<&str>,
) -> CliAnswer {
    let (verb, args) = match words.split_first() {
        Some((v, a)) => (v.as_str(), a),
        None => return refused("bones: no verb".into(), 2),
    };
    match verb {
        "q" if asks_help(args) => CliAnswer { lines: lines(USAGE), ..CliAnswer::default() },
        "q" => q(shared, kernel, regs, (loops, healing), args, cwd),
        "jobs" if asks_help(args) => CliAnswer { lines: lines(JOBS_USAGE), ..CliAnswer::default() },
        "jobs" => jobs(shared, kernel, regs, keeper, args),
        "heal" => heal_verb(loops, args, words, by),
        _ => refused(format!("bones: {verb} is not a verb of duty 5"), 2),
    }
}

fn heal_verb(loops: &Loops, args: &[String], words: &[String], by: Option<&str>) -> CliAnswer {
    let (lines, rc) = crate::loops::serve_judge(
        loops.global(),
        by,
        args,
        secs(SystemTime::now()),
        &loops.settings(),
    );
    CliAnswer::out(rc, lines).as_help(words)
}

fn q(
    shared: &Shared,
    kernel: &Kernel,
    regs: &[Registration],
    (loops, healing): (&Loops, Option<&heal::Fold>),
    args: &[String],
    cwd: Option<&str>,
) -> CliAnswer {
    let Some((name, rest)) = args.split_first() else {
        return CliAnswer {
            lines: listing(shared),
            ..CliAnswer::default()
        };
    };
    let out = match name.as_str() {
        "events" => events(shared, rest),
        "subscriptions" => subscriptions(shared),
        "obligations" => obligations(shared, kernel, rest),
        "sources" => sources(shared),
        "clock" => clock(shared, rest),
        "loops" => return loops_section(shared, regs, loops, rest),
        "heal" => return heal_section(shared, kernel, regs, (loops, healing), rest),
        _ => return projection(shared, name, rest, cwd),
    };
    CliAnswer {
        lines: out,
        ..CliAnswer::default()
    }
}

fn loops_section(
    shared: &Shared,
    regs: &[Registration],
    loops: &Loops,
    args: &[String],
) -> CliAnswer {
    match loops_lines(shared, regs, loops, args) {
        Some(lines) => CliAnswer {
            lines,
            ..CliAnswer::default()
        },
        None => refused("fleet q: no projection loops; `fleet q` lists them".into(), 2),
    }
}

fn loops_lines(shared: &Shared, regs: &[Registration], loops: &Loops, args: &[String]) -> Option<Vec<String>> {
    let values = shared.live.now().values.clone();
    let ticks: BTreeMap<String, Option<f64>> = {
        let book = hold(&shared.book);
        book.jobs
            .iter()
            .map(|(id, j)| (id.clone(), j.last.as_ref().map(|r| secs(r.at))))
            .collect()
    };
    loops.query(&values, Some(&ticks), regs, args, secs(SystemTime::now()))
}

fn heal_section(
    shared: &Shared,
    kernel: &Kernel,
    regs: &[Registration],
    (loops, healing): (&Loops, Option<&heal::Fold>),
    args: &[String],
) -> CliAnswer {
    let Some(healing) = healing else {
        return refused("fleet q: no projection heal; `fleet q` lists them".into(), 2);
    };
    let now = SystemTime::now();
    let obligations = hold(&kernel.held)
        .iter()
        .filter(|(id, h)| id.starts_with(heal::PREFIX) && h.state == State::Open)
        .map(|(id, h)| obligation_line(id, h, now))
        .collect();
    let record = Some(loops.global().join(".state").join(heal::UNMEASURED_FILE));
    let around = heal::Around { obligations, record, loops: loops_lines(shared, regs, loops, args) };
    let settings = HealSettings::now(&shared.live, &shared.settings);
    match heal::query(&hold(healing), args, secs(now), &settings, around) {
        Ok(lines) => CliAnswer {
            lines,
            ..CliAnswer::default()
        },
        Err(why) => refused(format!("fleet q heal: {why}"), 1),
    }
}

fn listing(shared: &Shared) -> Vec<String> {
    let book = hold(&shared.book);
    let mut out = vec![format!(
        "{:<14} {:<10} {:>6}  {}",
        "projection", "owner", "runs", "doc"
    )];
    for (id, j) in book.jobs.iter().filter(|(_, j)| j.queryable && j.mounted) {
        let owner = j.duty.map_or("unowned".into(), |d| format!("duty {d}"));
        out.push(format!(
            "{:<14} {:<10} {:>6}  {}",
            &id[2..],
            owner,
            j.runs,
            j.doc
        ));
    }
    if let Some(e) = &book.error {
        out.push(format!("clock: ERROR {e}"));
    }
    out.push("kernel: events, subscriptions, obligations, sources, clock".into());
    out
}

fn projection(shared: &Shared, name: &str, args: &[String], cwd: Option<&str>) -> CliAnswer {
    let id = format!("q:{name}");
    let mounted = hold(&shared.book).jobs.get(&id).is_some_and(|j| j.mounted);
    if !mounted {
        return match q_modes().get(name) {
            Some(duty) => refused(
                format!(
                    "fleet q {name}: not_implemented: {} has not built this projection in fleet 0.1 yet; nothing was read",
                    duty.map_or("no duty".into(), |d| format!("duty {d}"))
                ),
                2,
            ),
            None => refused(format!("fleet q: no projection {name}; `fleet q` lists them"), 2),
        };
    }
    let Some(cell) = shared.body_when_idle(&id, Q_WAIT) else {
        return CliAnswer {
            rc: 4,
            ..CliAnswer::default()
        };
    };
    match cell.and_then(|c| hold(&c).answer_at(args, cwd)) {
        Some(Ok(lines)) => CliAnswer {
            lines,
            ..CliAnswer::default()
        },
        Some(Err(why)) => refused(format!("fleet q {name}: {why}"), 1),
        None => refused(
            format!("fleet q {name}: the projection answered nothing"),
            1,
        ),
    }
}

fn short(data: &Value, cap: Option<usize>) -> String {
    let Some(map) = data.as_object() else {
        return if cap.is_none() && !data.is_null() {
            crate::tails::py_str(data)
        } else {
            String::new()
        };
    };
    let text = map
        .iter()
        .filter(|(_, v)| cap.is_none() || (!v.is_array() && !v.is_object()))
        .map(|(k, v)| format!("{k}={}", crate::tails::py_str(v)))
        .collect::<Vec<_>>()
        .join(" ");
    match cap {
        Some(n) => text.chars().take(n).collect(),
        None => text,
    }
}

fn events(shared: &Shared, args: &[String]) -> Vec<String> {
    let since: u64 = flag(args, "--since")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let kind = flag(args, "--type");
    let cap = (!args.iter().any(|a| a == "--full")).then_some(EVENT_DATA_CHARS);
    let book = hold(&shared.book);
    let rows: Vec<_> = book
        .ring
        .iter()
        .filter(|e| e.seq > since && kind.is_none_or(|k| e.etype.starts_with(k)))
        .collect();
    let skip = rows.len().saturating_sub(EVENTS_SHOWN);
    rows[skip..]
        .iter()
        .map(|e| {
            format!(
                "{} {} {} {} {}",
                e.seq,
                clock_hm(Some(secs(e.at))),
                e.etype,
                e.key,
                short(&e.data, cap)
            )
        })
        .collect()
}

fn last(j: &crate::clock::JobBook) -> String {
    let more = j.more.as_ref().map_or_else(String::new, |why| format!("  MORE {why}"));
    match &j.last {
        Some(r) => format!(
            "last {} {} -> {}{more}",
            clock_hm(Some(secs(r.at))),
            r.trigger,
            r.outcome.text()
        ),
        None => "never run".into(),
    }
}

/// A subscription is a job that reads another job's result or the server's events.
fn subscriptions(shared: &Shared) -> Vec<String> {
    let book = hold(&shared.book);
    let mut out = Vec::new();
    for (id, j) in &book.jobs {
        // Sources and deferred source mounters (e.g. deferred:heal, heal-presence) belong to `q sources`/`jobs`, not `q subscriptions`.
        if matches!(j.kind.as_str(), "kernel-deferred" | "kernel-source") {
            continue;
        }
        let reads: Vec<&String> = j
            .inputs
            .iter()
            .filter(|i| i.starts_with("job:") || i.starts_with("event:") || j.kind == "kernel-subscription")
            .collect();
        if j.mounted && !reads.is_empty() {
            let on: Vec<&str> = reads.iter().map(|s| s.as_str()).collect();
            out.push(format!(
                "{id} on {}: runs {}, {}",
                on.join(", "),
                j.runs,
                last(j)
            ));
        } else if !j.mounted && j.kind == "kernel-subscription" {
            out.push(format!(
                "{id}: not mounted, {}",
                j.unbuilt().text()
            ));
        }
    }
    out
}

fn obligation_line(id: &str, h: &Held, now: SystemTime) -> String {
    let when = match (h.state, h.deadline.duration_since(now)) {
        (State::Open, Ok(left)) => format!("due in {}m", left.as_secs() / 60),
        (State::Open, Err(e)) => format!("overdue {}m", e.duration().as_secs() / 60),
        (s, _) => format!(
            "{} {}",
            if s == State::Breached { "breached" } else { "discharged" },
            clock_hm(h.closed_at.map(secs))
        ),
    };
    let tail = h.result.as_ref().map_or(String::new(), |r| format!(": {r}"));
    format!("{id}  owner {}  {when}  breach -> {}  ({}){tail}", h.owner, h.remedy, h.why)
}

fn obligations(shared: &Shared, kernel: &Kernel, args: &[String]) -> Vec<String> {
    kernel.prune(shared.settings.retain);
    let all = args.iter().any(|a| a == "--all");
    let now = SystemTime::now();
    let held = hold(&kernel.held);
    let out: Vec<String> = held
        .iter()
        .filter(|(_, h)| all || h.state == State::Open)
        .map(|(id, h)| obligation_line(id, h, now))
        .collect();
    if out.is_empty() {
        return vec!["no open obligation (--all lists closed ones)".into()];
    }
    out
}

fn sources(shared: &Shared) -> Vec<String> {
    let book = hold(&shared.book);
    if book.inputs.is_empty() {
        return vec!["no input is subscribed: no job body is mounted yet (`fleet jobs` lists each with its duty)".into()];
    }
    book.inputs
        .iter()
        .map(|(id, i)| {
            format!(
                "{id}: {}  ({} signals, read by {})",
                i.why.as_deref().unwrap_or("reading"),
                i.signals,
                i.jobs.join(", ")
            )
        })
        .collect()
}

fn bytes(n: Option<u64>) -> String {
    let Some(n) = n else { return "UNKNOWN".into() };
    let mut x = n as f64;
    if n < 1024 {
        return format!("{n}B");
    }
    for unit in ["KB", "MB", "GB"] {
        x /= 1024.0;
        if x < 1024.0 || unit == "GB" {
            return format!("{x:.1}{unit}");
        }
    }
    unreachable!()
}

/// The rest-budget verdict for a judged window: the CPU the clock thread spent since it last rested, shared over the
/// window `rest`, against `budget` and the window floor. The share is `100 * at_rest / rest`, the figure
/// `fleet q clock` prints beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestVerdict {
    /// The window was under the floor: no measurement, never a verdict.
    Unknown { rest: Duration, floor: Duration },
    Within,
    Over,
}

/// Judge the clock thread's CPU at rest over `rest` against `budget` (a percentage of one core), with `floor`
/// as the least window that is a measurement. A window at or above the floor is judged; a window
/// under it reads Unknown, because a window too short to hold a measurement is not evidence of excess CPU.
pub fn rest_verdict(at_rest: Duration, rest: Duration, budget: f64, floor: Duration) -> RestVerdict {
    if rest < floor {
        // No measurement: a clock that just rested has a ~0 s window, and `at_rest / ~0` reads an enormous share that is
        // an artifact of the denominator, never the thread's cost. Unknown, not Within and not Over.
        return RestVerdict::Unknown { rest, floor };
    }
    let pct = 100.0 * at_rest.as_secs_f64() / rest.as_secs_f64().max(f64::EPSILON);
    if pct <= budget {
        RestVerdict::Within
    } else {
        RestVerdict::Over
    }
}

fn clock(shared: &Shared, args: &[String]) -> Vec<String> {
    let top = flag(args, "--top")
        .and_then(|s| s.parse().ok())
        .unwrap_or(CLOCK_TOP);
    let book = hold(&shared.book);
    let mut jobs: Vec<(&String, &Cost, &crate::clock::JobBook)> = book
        .jobs
        .iter()
        .filter(|(_, j)| j.cost.calls > 0 || j.runs > 0)
        .map(|(id, j)| (id, &j.cost, j))
        .collect();
    // A job's worker counts in its place, so a costly one is never cut from the top; no clock figure holds it.
    jobs.sort_by_key(|j| std::cmp::Reverse(j.1.cpu + j.2.worker.cpu));
    let total: Duration = jobs.iter().map(|j| j.1.cpu).sum();
    let untriggered = book
        .jobs
        .values()
        .filter(|j| j.last.as_ref().is_some_and(|r| r.trigger.is_empty()))
        .count();
    let mut out = vec![format!(
        "clock cpu {:.1}s in {} runs over {} wakeups; {} runs without a trigger; jobs by cpu, largest first",
        total.as_secs_f64(),
        book.runs,
        book.wakeups,
        untriggered
    )];
    let thread_cpu = book.clock_tid.and_then(fleetd_infra::proc::task_cpu);
    let up = book.started.elapsed();
    let rest = book.rested_at.elapsed();
    let floor = REST_WINDOW;
    match (thread_cpu, book.rest_cpu_from) {
        (Some(cpu), Some(from)) => {
            let pct = |c: Duration, over: Duration| {
                100.0 * c.as_secs_f64() / over.as_secs_f64().max(f64::EPSILON)
            };
            let at_rest = cpu.saturating_sub(from);
            let budget = REST_CPU_BUDGET_PCT;
            // A window under the rest floor is no measurement: UNKNOWN, never OVER and never "within". Its share is
            // not printed — `at_rest / ~0` is the denominator's artifact, not the thread's cost — so the at-rest clause
            // names the window and the floor that made it too short instead.
            let (verdict, at_rest_clause) = match rest_verdict(at_rest, rest, budget, floor) {
                RestVerdict::Unknown { rest, floor } => (
                    "UNKNOWN".to_string(),
                    format!(
                        "at rest {:.3}s in a {:.0}s window under the {:.0}s rest floor: too short to judge",
                        at_rest.as_secs_f64(),
                        rest.as_secs_f64(),
                        floor.as_secs_f64()
                    ),
                ),
                RestVerdict::Within => (
                    "within".to_string(),
                    format!("at rest {:.0}s, {:.3}% of a core", rest.as_secs_f64(), pct(at_rest, rest)),
                ),
                RestVerdict::Over => (
                    "OVER".to_string(),
                    format!("at rest {:.0}s, {:.3}% of a core", rest.as_secs_f64(), pct(at_rest, rest)),
                ),
            };
            out.push(format!(
                "clock thread cpu {:.3}s over {:.0}s up ({:.3}% of a core); {at_rest_clause}: {verdict} (rest budget {budget}% of a core, judged over a {:.0}s window)",
                cpu.as_secs_f64(),
                up.as_secs_f64(),
                pct(cpu, up),
                floor.as_secs_f64()
            ));
        }
        _ => out.push("clock thread cpu UNKNOWN: procfs did not say".into()),
    }
    if let Some(e) = &book.error {
        out.push(format!("clock: ERROR {e}"));
    }
    for (id, c, j) in jobs.into_iter().take(top) {
        let share = if total.is_zero() {
            0.0
        } else {
            100.0 * c.cpu.as_secs_f64() / total.as_secs_f64()
        };
        let per = if c.calls == 0 {
            0.0
        } else {
            1000.0 * c.cpu.as_secs_f64() / c.calls as f64
        };
        let w = &j.worker;
        let worker = if w.calls == 0 {
            String::new()
        } else {
            format!(
                "worker (off the clock) {:.2}s in {} passes  max {:.3}s  wall {:.1}s  rchar {}  ",
                w.cpu.as_secs_f64(),
                w.calls,
                w.max.as_secs_f64(),
                w.wall.as_secs_f64(),
                bytes(w.read)
            )
        };
        out.push(format!(
            "{:<40} {:>8.2}s {:>5.1}%  {:>6} calls  {:>7.1}ms/call  max {:.3}s  wall {:.1}s  rchar {}  {worker}{}",
            id,
            c.cpu.as_secs_f64(),
            share,
            j.runs,
            per,
            c.max.as_secs_f64(),
            c.wall.as_secs_f64(),
            bytes(c.read),
            last(j)
        ));
    }
    if args.iter().any(|a| a == "--passes") {
        // The top five by name, read off the per-pass counter (batch 70): aggregate the kept pass records by job name,
        // sum the bytes each pass read, and rank. `q clock` without `--passes` is byte-identical to before.
        let records = hold(&shared.pass_records);
        let mut by_name: BTreeMap<&str, (u64, u64, f64)> = BTreeMap::new();
        for r in records.iter() {
            let e = by_name.entry(r.name.as_str()).or_insert((0, 0, 0.0));
            e.0 += r.read_bytes.unwrap_or(0);
            e.1 += 1;
            e.2 += r.millis;
        }
        let mut ranked: Vec<(&str, u64, u64, f64)> = by_name
            .into_iter()
            .map(|(name, (read, passes, millis))| (name, read, passes, millis))
            .collect();
        ranked.sort_by_key(|(_, read, _, _)| std::cmp::Reverse(*read));
        out.push(format!(
            "passes: top five by name, of {} kept records over {} jobs, by rchar (bytes read from anywhere, memory too)",
            records.len(),
            ranked.len()
        ));
        let top: Vec<&str> = ranked.iter().take(5).map(|(name, ..)| *name).collect();
        for (name, read, passes, millis) in ranked.iter().take(5) {
            out.push(format!(
                "{:<40} {:>9}  {:>6} passes  {:>8.1}ms",
                name,
                bytes(Some(*read)),
                passes,
                millis
            ));
        }
        let mut shown: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let reads_line = |out: &mut Vec<String>, latest: &PassRecord| {
            let mut parts = latest.reads.clone();
            parts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let named = parts.iter().map(|(n, b)| format!("{n} {}", bytes(Some(*b)))).collect::<Vec<_>>().join(", ");
            out.push(format!("reads by source, newest {}: {named}", latest.name));
        };
        for name in &top {
            if let Some(latest) = records.iter().rev().find(|r| r.name == *name && !r.reads.is_empty()) {
                shown.insert(latest.name.as_str());
                reads_line(&mut out, latest);
            }
        }
        // A noted pass outside the top five still names its sources once, as before.
        if let Some(latest) = records.iter().rev().find(|r| !r.reads.is_empty() && !shown.contains(r.name.as_str())) {
            reads_line(&mut out, latest);
        }
        // Cheap per-part CPU/wall/read breakdown for jobs that timed sub-steps via `Ctx::time_part`.
        let mut seen_part_jobs: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for latest in records.iter().rev().filter(|r| !r.parts.is_empty()) {
            if !seen_part_jobs.insert(latest.name.as_str()) { continue; }
            let mut parts = latest.parts.clone();
            parts.sort_by(|a, b| b.cpu_ms.total_cmp(&a.cpu_ms).then_with(|| a.name.cmp(&b.name)));
            let named = parts
                .iter()
                .map(|p| {
                    let read = p.read_bytes.filter(|&b| b > 0).map_or_else(String::new, |b| format!(" {}", bytes(Some(b))));
                    format!("{} {:.1}ms({:.1}ms wall{read})", p.name, p.cpu_ms, p.wall_ms)
                })
                .collect::<Vec<_>>()
                .join(", ");
            out.push(format!("parts by cpu, newest {}: {named}", latest.name));
            if seen_part_jobs.len() >= 5 { break; }
        }
        let mut threads: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
            for task in tasks.flatten() {
                let tid = task.file_name();
                // fail-open-allow: a thread that ended since the listing has no name; its tid stands in for it.
                let comm = std::fs::read_to_string(task.path().join("comm"))
                    .map(|c| c.trim().to_string())
                    .unwrap_or_else(|_| tid.to_string_lossy().into_owned());
                // fail-open-allow: a thread that ended since the listing has no figure; the line ranks live threads only.
                let read = std::fs::read_to_string(task.path().join("io")).ok().and_then(|io| {
                    let rchar = io.lines().find_map(|l| l.strip_prefix("rchar:"))?.trim().parse::<u64>().ok()?;
                    Some((fleetd_infra::proc::disk_io(&io).0?, rchar))
                });
                if let Some((disk, rchar)) = read {
                    let sum = threads.entry(comm).or_default();
                    *sum = (sum.0 + disk, sum.1 + rchar);
                }
            }
        }
        let mut th: Vec<(String, (u64, u64))> = threads.into_iter().collect();
        th.sort_by_key(|(_, read)| std::cmp::Reverse(*read));
        let top = th.iter().take(5)
            .map(|(name, (disk, rchar))| format!("{name} {} of {}", bytes(Some(*disk)), bytes(Some(*rchar))))
            .collect::<Vec<_>>().join(", ");
        out.push(format!("passes: live threads by name (bytes read from disk, of all bytes read): {top}"));
        for (site, row) in fleetd_infra::child::git_callers() {
            let starts: u64 = row.verbs.values().sum();
            let verbs = row.verbs.iter().map(|(verb, n)| format!("{verb} x{n}")).collect::<Vec<_>>().join(", ");
            let identical = if row.verified == 0 { "unknown".to_string() } else { row.identical.to_string() };
            out.push(format!("passes: git {site} starts={starts} (starts/min, last 60s) {verbs}; identical={identical} (verified object batches), unknown={}", starts - row.verified));
        }
        let kids = fleetd_infra::child::reaped_children();
        if kids.is_empty() {
            out.push("passes: reaped children by program: none yet".into());
        } else {
            let mut kids = kids;
            kids.sort_by_key(|(_, _, reaps, read, _)| std::cmp::Reverse((*read, *reaps)));
            let rows = kids.iter()
                .map(|(prog, sub, reaps, read, write)| {
                    let name = if sub.is_empty() { prog.clone() } else { format!("{prog}:{sub}") };
                    let amount = |n: Option<u64>| match n {
                        Some(_) => format!("~{}", bytes(n)),
                        None => bytes(None),
                    };
                    format!("{name} x{reaps} {} write {}", amount(*read), amount(*write))
                })
                .collect::<Vec<_>>().join(", ");
            out.push(format!("passes: reaped children by program (reaps; disk bytes read and written, from the child before reap; a git caller names its subcommand): {rows}"));
        }
        if let Some(line) = isolated_check_children_line(fleetd_infra::child::check_children()) {
            out.push(line);
        }
    }
    if let Some(job) = flag(args, "--releases") {
        let root = shared.live.root();
        let lines = crate::clock::read_release_lines(root, job, crate::clock::RELEASE_LINES_KEEP);
        out.push(format!("releases: {} kept call-window lines for {job} (last {} per job)", lines.len(), crate::clock::RELEASE_LINES_KEEP));
        for l in &lines {
            let release = if l.release.is_empty() { "unknown".to_string() } else { l.release.clone() };
            out.push(format!(
                "{:<40} release {release}  first {:.1}ms  mean of calls 2-11 {:.1}ms  at {}",
                l.job,
                l.first_ms,
                l.mean_ms,
                crate::kernel::clock_hm(Some(l.at))
            ));
        }
        if lines.is_empty() {
            out.push(format!("releases: no call-window line yet for {job}: the eleventh call of a release ends the window"));
        }
    }
    out
}

fn isolated_check_children_line(mut checks: Vec<fleetd_infra::child::CheckChildIo>) -> Option<String> {
    if checks.is_empty() {
        return None;
    }
    checks.sort_by_key(|c| std::cmp::Reverse((c.read_bytes, c.runs, c.fallback_runs)));
    let rows = checks
        .iter()
        .map(|c| {
            let mut notes = Vec::new();
            if c.unknown_io > 0 {
                notes.push(format!("{} unmeasured", c.unknown_io));
            }
            if c.fallback_runs > 0 {
                match c.last_fallback_reason {
                    Some(why) => notes.push(format!("{} direct fallback (billed to the front's children: {why})", c.fallback_runs)),
                    None => notes.push(format!("{} direct fallback (billed to the front's children)", c.fallback_runs)),
                }
            }
            let suffix = if notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", notes.join(", "))
            };
            format!(
                "{} x{} ~{} write ~{}{suffix}",
                c.label,
                c.runs,
                bytes(Some(c.read_bytes)),
                bytes(Some(c.write_bytes))
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "passes: isolated check children (from check-slice receipts): {rows}"
    ))
}

fn schedule(shared: &Shared, r: &Registration) -> String {
    let now = shared.live.now();
    let given = r
        .schedule_setting
        .as_deref()
        .and_then(|k| now.raw(k))
        .and_then(Value::as_str);
    let when = given.map(str::to_owned).or_else(|| {
        r.schedule_default
            .as_deref()
            .map(|d| d.trim_matches('"').to_string())
    });
    let at = r
        .schedule_setting
        .as_deref()
        .is_some_and(|k| k.ends_with(".at"));
    match when {
        Some(w) if at => format!("at {w}"),
        Some(w) => format!("every {w}"),
        None => "?".into(),
    }
}

fn loaded_units() -> Result<BTreeMap<String, String>, String> {
    let units = fleetd_infra::unit_census::user_units()
        .map_err(|e| format!("{e}: unit states are UNKNOWN"))?;
    Ok(timer_states(&units))
}

fn timer_states(units: &BTreeMap<String, (String, String, String)>) -> BTreeMap<String, String> {
    let mut timers = BTreeMap::new();
    for (name, (_, active, sub)) in units {
        let Some(bare) = name.strip_suffix(".timer") else { continue };
        let state = if active == "active" {
            format!("active/{sub}")
        } else {
            active.clone()
        };
        timers.insert(bare.to_string(), state);
    }
    timers
}

/// Each mounted remedy's state as `fleet jobs` says it: its newest breach that ran it (merging durable
/// `bones-outcomes.jsonl` outcomes across handovers with live in-memory `kernel.held`), or never run.
fn remedies(kernel: &Kernel) -> BTreeMap<String, (f64, String)> {
    let mut newest: BTreeMap<String, (f64, String, Option<String>)> = kernel.latest_remedy_outcomes();
    let held = hold(&kernel.held);
    for (id, h) in held.iter().filter(|(_, h)| h.state == State::Breached) {
        let at = secs(h.closed_at.unwrap_or(SystemTime::UNIX_EPOCH));
        if newest.get(h.remedy.as_str()).is_none_or(|n| at >= n.0) {
            newest.insert(h.remedy.clone(), (at, id.clone(), h.result.clone()));
        }
    }
    let mut out = BTreeMap::new();
    for (name, (at, id, result)) in newest {
        let text = format!("last {} {id} -> {}", clock_hm(Some(at)), result.as_deref().unwrap_or("?"));
        out.insert(name, (at, text));
    }
    out
}

const FOLLOW_ENABLED_KEY: &str = "release.follow.enabled";
const FOLLOW_ENABLED_LEGACY: &str = "release.follow.enabled";

/// Enabling boolean setting key for known watches/passes/subs/remedies, with its shipped default.
fn watch_enabled_setting(job_name: &str) -> Option<(&'static str, bool)> {
    match job_name {
        "pass:incidents" => Some(("incidents.enabled", true)),
        "pass:gc" => Some(("gcloop.enabled", true)),
        "pass:tierguard" => Some(("tierguard.enabled", true)),
        "kernel:tick:leftovers" => Some(("bones.leftovers.enabled", true)),
        "kernel:tick:proxyfork" => Some(("bones.proxyfork.enabled", true)),
        "kernel:tail:said-done" | "kernel:sub:said-done-due" => Some(("saiddone.enabled", true)),
        "kernel:sub:outbound-watch" | "kernel:remedy:outbound-dm" => Some(("bones.outbound.enabled", true)),
        "kernel:tick:seat-health" | "kernel:sub:seat-health-page" => Some(("bones.seathealth.enabled", true)),
        "kernel:tick:idle-seat" | "kernel:sub:idle-seat-wake" => Some(("bones.idleseat.enabled", true)),
        "kernel:tick:sensors" | "kernel:sub:sensor-disagree" => Some(("sensors.enabled", true)),
        "kernel:sub:unearned" => Some(("heal.enabled", true)),
        "kernel:tick:desktop-wake" => Some(("bones.desktop_wake.enabled", true)),
        "kernel:sub:keeper-lag" => Some(("bones.keeper_lag.enabled", true)),
        "kernel:tick:pressure-memory" => Some(("bones.pressure.enabled", true)),
        "release_follow" => Some((FOLLOW_ENABLED_KEY, true)),
        _ => None,
    }
}

fn setting_disables_interval(shared: &Shared, key: Option<&str>) -> bool {
    let Some(k) = key.filter(|s| !s.is_empty() && !s.starts_with('(') && !s.starts_with("LITERAL")) else {
        return false;
    };
    let now = shared.live.now();
    let Some(v) = now.raw(k) else {
        return false;
    };
    match v {
        Value::Bool(false) => true,
        Value::Number(n) => n.as_f64().is_some_and(|x| x <= 0.0),
        Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "" | "0" | "off" | "never" | "false" | "disabled"),
        _ => false,
    }
}

const SILENT_PERIODS: f64 = 3.0;
const SEC_PER_MIN: f64 = 60.0;
const SEC_PER_HOUR: f64 = 3600.0;
const SEC_PER_DAY: f64 = 86_400.0;

#[derive(Clone, Debug, Default)]
pub struct JobBeats {
    pub reds: Vec<String>,
    pub grey: usize,
    pub checked: usize,
    pub units_err: Option<String>,
}

fn duty_crate(duty: Option<u8>) -> Option<&'static str> {
    match duty? {
        1 => Some("rust/crates/fleetd-front"),
        2 => Some("rust/crates/fleetd-seats"),
        3 => Some("rust/crates/fleetd-fab"),
        4 => Some("rust/crates/fleetd-gates"),
        5 => Some("rust/crates/fleetd-bones"),
        6 => Some("rust/crates/fleetd-hooks"),
        7 => Some("rust/crates/fleetd-release"),
        8 => Some("rust/crates/fleetd-tasks"),
        9 => Some("rust/crates/fleetd-chat"),
        10 => Some("rust/crates/fleetd-planner"),
        11 => Some("rust/crates/fleetd-store"),
        12 => Some("rust/crates/fleetd-console"),
        13 => Some("rust/crates/fleetd-housekeeping"),
        14 => Some("rust/crates/fleetd-actuators"),
        _ => None,
    }
}

fn keeper_for(keeper: &Arc<Mutex<Option<Keeper>>>, duty: Option<u8>) -> String {
    let resolved = duty_crate(duty).and_then(|path| hold(keeper).as_ref().and_then(|f| f(path)));
    resolved.unwrap_or_else(|| duty.map_or_else(|| "unowned".into(), |d| format!("duty {d}")))
}

fn parse_schedule_period_s(sched: &str) -> Option<f64> {
    if sched.starts_with("at ") {
        return Some(SEC_PER_DAY);
    }
    let rest = sched.strip_prefix("every ")?.trim();
    if let Some(n) = rest.strip_suffix("min") {
        return n.trim().parse::<f64>().ok().filter(|v| *v > 0.0).map(|v| v * SEC_PER_MIN);
    }
    if let Some(n) = rest.strip_suffix('h') {
        return n.trim().parse::<f64>().ok().filter(|v| *v > 0.0).map(|v| v * SEC_PER_HOUR);
    }
    if let Some(n) = rest.strip_suffix('s') {
        return n.trim().parse::<f64>().ok().filter(|v| *v > 0.0);
    }
    None
}

/// Repeating cadence and last trigger read straight from a loaded systemd `.timer` unit's `systemctl --user show` block, so `jobs-silent` and `fleet jobs` use the unit's own period instead of a second number kept in `ledger/duty5.jsonl`.
#[derive(Clone, Debug, Default, PartialEq)]
struct TimerFacts {
    last_run_s: Option<f64>,
    period_s: Option<f64>,
    schedule: Option<String>,
}

/// Parse a systemd human-formatted timespan (as printed by `systemctl show` in `TimersMonotonic`,
/// e.g. `5min`, `1h`, `2min 30s`, `500ms`) into seconds. Returns `None` on empty, `0`, `infinity`,
/// or any unrecognized token.
fn parse_systemd_span_s(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("infinity") || s == "0" {
        return None;
    }
    let mut total = 0.0f64;
    let mut any = false;
    for tok in s.split_whitespace() {
        let num_end = tok
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(tok.len());
        if num_end == 0 {
            return None;
        }
        let val: f64 = tok[..num_end].parse().ok()?;
        let mult = match tok[num_end..].to_ascii_lowercase().as_str() {
            "y" | "year" | "years" => 365.25 * SEC_PER_DAY,
            "month" | "months" => 30.4375 * SEC_PER_DAY,
            "w" | "week" | "weeks" => 7.0 * SEC_PER_DAY,
            "d" | "day" | "days" => SEC_PER_DAY,
            "h" | "hr" | "hour" | "hours" => SEC_PER_HOUR,
            "min" | "m" => SEC_PER_MIN,
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "ms" | "msec" => 1e-3,
            "us" | "usec" | "µs" => 1e-6,
            _ => return None,
        };
        total += val * mult;
        any = true;
    }
    (any && total > 0.0).then_some(total)
}

/// Extract the value of `key=` inside a systemd `{ key=val ; ... }` property block.
fn systemd_braced_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    let start = line.find(&prefix)? + prefix.len();
    let rest = &line[start..];
    let end = rest.find([';', '}']).unwrap_or(rest.len());
    let val = rest[..end].trim();
    (!val.is_empty()).then_some(val)
}

/// Parse a systemd `OnCalendar=` expression into its repeating period in seconds and a concise
/// display string (`at HH:MM` for daily `*-*-* HH:MM:SS`, else `on <expr>`).
fn parse_systemd_calendar_period(expr: &str) -> (Option<f64>, String) {
    let trimmed = expr.trim();
    let lower = trimmed.to_ascii_lowercase();
    let shortcut = match lower.as_str() {
        "minutely" => Some(SEC_PER_MIN),
        "hourly" => Some(SEC_PER_HOUR),
        "daily" => Some(SEC_PER_DAY),
        "weekly" => Some(7.0 * SEC_PER_DAY),
        "monthly" => Some(30.4375 * SEC_PER_DAY),
        "yearly" | "annually" => Some(365.25 * SEC_PER_DAY),
        _ => None,
    };
    if let Some(p) = shortcut {
        return (Some(p), format!("on {trimmed}"));
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let (has_dow, date_time) = match parts.as_slice() {
        [dow, d, t] if !dow.contains('-') && !dow.contains(':') => (true, (*d, *t)),
        [d, t] => (false, (*d, *t)),
        _ => return (None, format!("on {trimmed}")),
    };
    let (date, time) = date_time;
    if has_dow {
        return (Some(7.0 * SEC_PER_DAY), format!("on {trimmed}"));
    }
    if date != "*-*-*" {
        return (None, format!("on {trimmed}"));
    }
    let hms: Vec<&str> = time.split(':').collect();
    if hms.len() < 2 {
        return (None, format!("on {trimmed}"));
    }
    let step_of = |field: &str| -> Option<f64> {
        let (_, step) = field.split_once('/')?;
        step.parse::<f64>().ok().filter(|v| *v > 0.0)
    };
    let is_num = |field: &str| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit());
    let (h, m) = (hms[0], hms[1]);
    if h == "*" {
        if m == "*" {
            return (Some(SEC_PER_MIN), format!("on {trimmed}"));
        }
        if let Some(step) = step_of(m) {
            return (Some(step * SEC_PER_MIN), format!("on {trimmed}"));
        }
        if is_num(m) {
            return (Some(SEC_PER_HOUR), format!("on {trimmed}"));
        }
    } else if let Some(step) = step_of(h) {
        return (Some(step * SEC_PER_HOUR), format!("on {trimmed}"));
    } else if is_num(h) && is_num(m) {
        return (Some(SEC_PER_DAY), format!("at {h}:{m}"));
    }
    (None, format!("on {trimmed}"))
}

/// Parse one `systemctl --user show` block for a `.timer` unit (`Id,LastTriggerUSec,TimersMonotonic,TimersCalendar`).
fn parse_timer_block(block: &str) -> Option<(String, TimerFacts)> {
    let mut id: Option<String> = None;
    let mut last_run_s: Option<f64> = None;
    let mut best_period: Option<(f64, String)> = None;
    for line in block.lines() {
        if let Some(v) = line.strip_prefix("Id=") {
            id = v.trim().strip_suffix(".timer").map(str::to_owned);
        } else if let Some(v) = line.strip_prefix("LastTriggerUSec=") {
            let trimmed = v.trim();
            if let Ok(ts) = trimmed.strip_prefix('@').unwrap_or(trimmed).parse::<f64>() {
                if ts > 0.0 {
                    last_run_s = Some(ts);
                }
            }
        } else if let Some(v) = line.strip_prefix("TimersMonotonic=") {
            // Only repeating triggers (`OnUnitActiveUSec`, `OnUnitInactiveUSec`) define a period;
            // one-shot `OnBootUSec` / `OnStartupUSec` / `OnActiveUSec` lines are ignored.
            let repeating = systemd_braced_field(v, "OnUnitActiveUSec")
                .or_else(|| systemd_braced_field(v, "OnUnitInactiveUSec"));
            if let Some(span) = repeating {
                if let Some(p) = parse_systemd_span_s(span) {
                    if best_period.as_ref().is_none_or(|(cur, _)| p < *cur) {
                        best_period = Some((p, format!("every {span}")));
                    }
                }
            }
        } else if let Some(v) = line.strip_prefix("TimersCalendar=") {
            if let Some(expr) = systemd_braced_field(v, "OnCalendar") {
                let (period, label) = parse_systemd_calendar_period(expr);
                if let Some(p) = period {
                    if best_period.as_ref().is_none_or(|(cur, _)| p < *cur) {
                        best_period = Some((p, label));
                    }
                }
            }
        }
    }
    let unit = id?;
    let (period_s, schedule) = match best_period {
        Some((p, s)) => (Some(p), Some(s)),
        None => (None, None),
    };
    Some((unit, TimerFacts { last_run_s, period_s, schedule }))
}

/// Resolve a systemd timer job's display schedule and silence period: the loaded timer unit's own
/// repeating cadence always wins over the ledger/setting fallback so no second number can drift.
fn resolve_unit_timer_schedule(facts: Option<&TimerFacts>, fallback_sched: String) -> (String, Option<f64>) {
    let sched = facts
        .and_then(|f| f.schedule.clone())
        .unwrap_or_else(|| fallback_sched.clone());
    let period = facts
        .and_then(|f| f.period_s)
        .or_else(|| parse_schedule_period_s(&fallback_sched));
    (sched, period)
}

/// Each loaded timer unit's last run and repeating period, from one memoized `systemctl --user show` call
/// (`goal/12`), memoized per unit set per window; `Id=`/`Names=` aliases share one block. The last run is the later
/// of the timer's trigger and its service's own start: what another timer or a hand starts is a run too, and it
/// puts the timer off.
fn loaded_timer_facts(units: &[String], timeout: Duration) -> Result<BTreeMap<String, TimerFacts>, String> {
    if units.is_empty() {
        return Ok(BTreeMap::new());
    }
    let both: Vec<String> = units.iter().flat_map(|u| [format!("{u}.timer"), format!("{u}.service")]).collect();
    let blocks = fleetd_infra::unit_census::user_unit_show_named(
        &both,
        "Id,LastTriggerUSec,TimersMonotonic,TimersCalendar,ExecMainStartTimestamp",
        timeout,
    )
    .map_err(|e| format!("{e}: timer last runs are UNKNOWN"))?;
    let mut facts_by_unit = BTreeMap::new();
    for (key, block) in &blocks {
        if let Some((unit, facts)) = parse_timer_block(block) {
            if let Some(alias) = key.strip_suffix(".timer") {
                facts_by_unit.insert(alias.to_owned(), facts.clone());
            }
            facts_by_unit.insert(unit, facts);
        }
    }
    for (unit, facts) in &mut facts_by_unit {
        let started = blocks.get(&format!("{unit}.service")).and_then(|b| b.lines().find_map(|l| l.strip_prefix("ExecMainStartTimestamp=@")?.trim().parse::<f64>().ok()));
        if let Some(at) = started.filter(|at| *at > 0.0) {
            facts.last_run_s = Some(facts.last_run_s.map_or(at, |last| last.max(at)));
        }
    }
    Ok(facts_by_unit)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_job_beat(
    job: &str,
    mounted: bool,
    enabled: Option<bool>,
    interval_disabled: bool,
    last_at_s: Option<f64>,
    last_act_s: Option<f64>,
    mounted_at_s: Option<f64>,
    period_s: Option<f64>,
    cases_seen: u64,
    unacted_cases: u64,
    unacted_detail: Option<&str>,
    now_s: f64,
    keeper: &str,
) -> (&'static str, Option<String>) {
    if !mounted || enabled == Some(false) || interval_disabled {
        return ("off", None);
    }
    if unacted_cases > 0 {
        let line = match unacted_detail.filter(|d| !d.is_empty()) {
            Some(detail) => format!("RED {job}: {detail} (keeper: {keeper})"),
            None => format!("RED {job}: saw {unacted_cases} cases since last act, acted on 0 (keeper: {keeper})"),
        };
        return ("red", Some(line));
    }
    if let Some(p) = period_s.filter(|p| *p > 0.0) {
        if let Some(since) = last_at_s.or(mounted_at_s) {
            let age = now_s - since;
            if age > SILENT_PERIODS * p {
                return ("red", Some(format!("RED {job}: no run for {age:.0}s (> 3 periods of {p:.0}s) (keeper: {keeper})")));
            }
        }
    }
    if cases_seen == 0 && last_act_s.is_none() {
        return ("grey", None);
    }
    ("ok", None)
}

fn collect_jobs(
    shared: &Shared,
    kernel: &Kernel,
    regs: &[Registration],
    keeper: &Arc<Mutex<Option<Keeper>>>,
    now_s: f64,
) -> (Vec<Value>, Option<String>) {
    let settings = shared.live.now();
    let units = loaded_units();
    let (timer_facts, show_err) = match &units {
        Ok(u) => {
            let loaded: Vec<String> = regs
                .iter()
                .filter(|r| r.is_unit_timer())
                .filter_map(|r| r.unit.as_ref().filter(|n| u.get(*n).is_some_and(|st| st != "not-loaded" && st != "unknown")).cloned())
                .collect();
            match loaded_timer_facts(&loaded, crate::settings::UNITS_READ_TIMEOUT) {
                Ok(m) => (m, None),
                Err(e) => (BTreeMap::new(), Some(e)),
            }
        }
        Err(_) => (BTreeMap::new(), None),
    };
    let ran = remedies(kernel);
    let book = hold(&shared.book);
    let mut rows = Vec::new();
    for r in regs {
        let j = book.jobs.get(&r.id);
        let duty = r.duty().map_or("unowned".into(), |d| format!("duty {d}"));
        let job_keeper = keeper_for(keeper, r.duty());
        let setting_key = r.schedule_setting.as_ref().or(r.interval_setting.as_ref());
        let (schedule, state, mounted, runs, inputs_count, mounted_at_s, due_at_s, period_s, last_at_s, last_act_s, cases_seen, cases_acted, unacted_cases) = if r.is_unit_timer() {
            let unit = r.unit.clone().unwrap_or_default();
            let state = match &units {
                Ok(u) => u.get(&unit).cloned().unwrap_or_else(|| "not-loaded".into()),
                Err(_) => "unknown".into(),
            };
            let is_loaded = state != "not-loaded" && state != "unknown";
            let facts = timer_facts.get(&unit);
            let (sched, p) = resolve_unit_timer_schedule(facts, schedule(shared, r));
            let last_run = facts.and_then(|f| f.last_run_s);
            (sched, state, is_loaded, u64::from(last_run.is_some()), 0usize, None, None, p, last_run, None, 0u64, 0u64, 0u64)
        } else if let Some(name) = r.id.strip_prefix("timer:kernel:remedy:").filter(|n| kernel.has_remedy(n)) {
            let (st, runs, last_at) = match ran.get(name) {
                Some((at, text)) => (text.clone(), 1u64, Some(*at)),
                None => ("never run".into(), 0u64, None),
            };
            ("on breach".to_string(), st, true, runs, 0usize, None, None, None, last_at, last_at, 0u64, 0u64, 0u64)
        } else {
            let mounted = j.is_some_and(|j| j.mounted);
            let schedule = match j {
                Some(j) if mounted && !j.inputs.is_empty() => "on input".to_string(),
                Some(j) if mounted && (j.due.is_some() || j.period.is_some()) => "deadline".into(),
                _ if mounted => "kernel".into(),
                Some(j) if j.mounted_at.is_some() => "retired".into(),
                Some(j) => j.unbuilt_schedule().into(),
                _ => crate::clock::unbuilt_schedule(None).into(),
            };
            let state = match j {
                Some(j) if j.last.is_some() => last(j),
                Some(j) if !j.mounted => j.unbuilt().text(),
                _ => "never run".into(),
            };
            (
                schedule,
                state,
                mounted,
                j.map_or(0, |j| j.runs),
                j.map_or(0, |j| j.inputs.len()),
                j.and_then(|j| j.mounted_at.map(secs)),
                j.and_then(|j| j.due.map(secs)),
                j.and_then(|j| j.period.map(|d| d.as_secs_f64())),
                j.and_then(|j| j.last.as_ref().map(|r| secs(r.at))),
                j.and_then(|j| j.last_act.map(secs)),
                j.map_or(0, |j| j.cases_seen),
                j.map_or(0, |j| j.cases_acted),
                j.map_or(0, |j| j.unacted_cases),
            )
        };
        let (enabled_setting, enabled) = match watch_enabled_setting(r.name()) {
            Some((k, default_on)) => {
                let on = fleetd_infra::settings_until::over(&settings.values, k, now_s)
                    .or_else(|| {
                        if k == FOLLOW_ENABLED_KEY {
                            fleetd_infra::settings_until::over(&settings.values, FOLLOW_ENABLED_LEGACY, now_s)
                        } else {
                            None
                        }
                    })
                    .and_then(Value::as_bool)
                    .unwrap_or(default_on);
                (Some(k), Some(on))
            }
            None => (None, None),
        };
        let provider = fleetd_infra::settings_until::over(&settings.values, fleetd_infra::parts::PROXY, now_s).and_then(Value::as_str);
        let (enabled_setting, enabled) = if r.name() == "kernel:tick:proxyfork" && !fleetd_infra::parts::own_proxy(provider) {
            (Some(fleetd_infra::parts::PROXY), Some(false))
        } else {
            (enabled_setting, enabled)
        };
        let interval_disabled = setting_disables_interval(shared, setting_key.map(String::as_str));
        let unacted_detail = j.and_then(|j| j.unacted_detail.as_deref());
        let (beat, beat_why) = evaluate_job_beat(
            r.name(),
            mounted,
            enabled,
            interval_disabled,
            last_at_s,
            last_act_s,
            mounted_at_s,
            period_s,
            cases_seen,
            unacted_cases,
            unacted_detail,
            now_s,
            &job_keeper,
        );
        let command = r.prior_source.as_deref().or(r.unit.as_deref()).unwrap_or("");
        rows.push(json!({
            "job": r.name(),
            "kind": r.kind,
            "unit": r.unit,
            "schedule": schedule,
            "setting": setting_key,
            "body": duty,
            "keeper": job_keeper,
            "state": state,
            "command": command,
            "mounted": mounted,
            "runs": runs,
            "inputs_count": inputs_count,
            "mounted_at_s": mounted_at_s,
            "due_at_s": due_at_s,
            "period_s": period_s,
            "last_at_s": last_at_s,
            "last_act_s": last_act_s,
            "cases_seen": cases_seen,
            "cases_acted": cases_acted,
            "unacted_cases": unacted_cases,
            "beat": beat,
            "beat_why": beat_why,
            "enabled_setting": enabled_setting,
            "enabled": enabled,
            "interval_disabled": interval_disabled,
        }));
    }
    (rows, units.err().or(show_err))
}

fn summarize_job_beats(rows: Vec<Value>, units_err: Option<String>) -> JobBeats {
    let mut out = JobBeats {
        units_err,
        ..JobBeats::default()
    };
    for r in rows {
        match r["beat"].as_str() {
            Some("red") => {
                out.checked += 1;
                if let Some(why) = r["beat_why"].as_str() {
                    out.reds.push(why.to_owned());
                }
            }
            Some("grey") => {
                out.checked += 1;
                out.grey += 1;
            }
            Some("ok") => {
                out.checked += 1;
            }
            _ => {}
        }
    }
    out
}

pub fn job_beats(
    shared: &Shared,
    kernel: &Kernel,
    regs: &[Registration],
    keeper: &Arc<Mutex<Option<Keeper>>>,
    now_s: f64,
) -> JobBeats {
    let (rows, units_err) = collect_jobs(shared, kernel, regs, keeper, now_s);
    summarize_job_beats(rows, units_err)
}

fn jobs(shared: &Shared, kernel: &Kernel, regs: &[Registration], keeper: &Arc<Mutex<Option<Keeper>>>, args: &[String]) -> CliAnswer {
    let (verb, rest) = match args.split_first() {
        Some((v, r)) if !v.starts_with('-') => (v.as_str(), r),
        _ => ("list", args),
    };
    if verb == "install" || verb == "run" {
        return CliAnswer {
            notes: vec![format!("fleet jobs {verb} {DOOR}")],
            rc: 2,
            ..CliAnswer::default()
        };
    }
    if verb != "list" || rest.iter().any(|a| a != "--json") {
        return CliAnswer {
            notes: lines(JOBS_USAGE),
            rc: 2,
            ..CliAnswer::default()
        };
    }
    let (rows, err) = collect_jobs(shared, kernel, regs, keeper, secs(SystemTime::now()));
    if rest.iter().any(|a| a == "--json") {
        let doc = json!({"jobs": rows, "units": err});
        return CliAnswer {
            lines: vec![String::from_utf8_lossy(
                &fleetd_infra::json::encode(&doc).unwrap_or_default(),
            )
            .into_owned()],
            ..CliAnswer::default()
        };
    }
    let mut out = vec![format!(
        "{:<40} {:<20} {:<14} {:<8} {:<10} {:<10} {:<10} {:<16} {}",
        "JOB", "KIND", "SCHEDULE", "BODY", "LAST RUN", "LAST ACT", "CASES", "STATE", "COMMAND"
    )];
    let mut reds = Vec::new();
    for r in &rows {
        let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
        let hm = |k: &str| r[k].as_f64().map_or_else(|| "never".to_owned(), |t| clock_hm(Some(t)));
        let cases = format!("{}/{}", r["cases_seen"].as_u64().unwrap_or(0), r["cases_acted"].as_u64().unwrap_or(0));
        if let Some(why) = r["beat_why"].as_str() {
            reds.push(why.to_owned());
        }
        out.push(format!(
            "{:<40} {:<20} {:<14} {:<8} {:<10} {:<10} {:<10} {:<16} {}",
            s("job"),
            s("kind"),
            s("schedule"),
            s("body"),
            hm("last_at_s"),
            hm("last_act_s"),
            cases,
            s("state"),
            s("command")
        ));
    }
    out.extend(reds);
    CliAnswer {
        lines: out,
        notes: err
            .map(|e| vec![format!("fleet jobs: {e}")])
            .unwrap_or_default(),
        rc: 0,
    }
}

fn abs_no_follow(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut stack = Vec::new();
    for c in joined.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match stack.last() {
                Some(std::path::Component::Normal(_)) => {
                    stack.pop();
                }
                Some(std::path::Component::RootDir) => {}
                _ => stack.push(std::path::Component::ParentDir),
            },
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return PathBuf::from(if joined.is_absolute() { "/" } else { "." });
    }
    let mut out = PathBuf::new();
    for c in stack {
        out.push(c.as_os_str());
    }
    out
}

/// Walk `root` without following disk links (`os.walk(root, followlinks=False)`), returning
/// relative paths of files not owned by any registered kernel source.
fn walk_unclassified(root: &Path, known: &BTreeSet<PathBuf>) -> Vec<String> {
    let abs_root = abs_no_follow(root);
    match std::fs::symlink_metadata(&abs_root) {
        Ok(m) if m.file_type().is_dir() => {}
        _ => return Vec::new(),
    }
    let mut stack = vec![abs_root.clone()];
    let mut found = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_symlink() {
                if std::fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
                    continue;
                }
            } else if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if !known.contains(&path) {
                found.extend(
                    path.strip_prefix(&abs_root)
                        .ok()
                        .map(|rel| rel.to_string_lossy().into_owned()),
                );
            }
        }
    }
    found.sort();
    found
}

pub(crate) fn projections_inventory(shared: &Shared, fleet_global: &Path, fab_global: &Path) -> Value {
    let (rows, known) = {
        let book = hold(&shared.book);
        let mut rows = Vec::new();
        let mut known = BTreeSet::new();
        for (id, j) in book.jobs.iter().filter(|(_, j)| j.queryable && j.mounted) {
            let name = id.strip_prefix("q:").unwrap_or(id.as_str());
            let source = j.duty.map_or_else(|| "unowned".to_owned(), |d| format!("duty {d}"));
            let error = j.last.as_ref().and_then(|r| match &r.outcome {
                Outcome::Failed(why) => Some(why.clone()),
                _ => None,
            });
            rows.push(json!({
                "name": name,
                "kind": "projection",
                "source": source,
                "rebuild": "resident event replay",
                "files": [],
                "cursor": j.runs,
                "error": error,
            }));
        }
        for (id, i) in &book.inputs {
            let path_opt = id
                .strip_prefix("file:")
                .or_else(|| id.strip_prefix("dir:"))
                .or_else(|| id.strip_prefix("ledger:"))
                .filter(|p| !p.is_empty());
            let files: Vec<String> = match path_opt {
                Some(p) => {
                    known.insert(abs_no_follow(Path::new(p)));
                    vec![p.to_owned()]
                }
                None => Vec::new(),
            };
            rows.push(json!({
                "name": format!("source:{id}"),
                "kind": "events",
                "source": id,
                "rebuild": "source-owned; not derived",
                "files": files,
                "error": i.why,
            }));
        }
        (rows, known)
    };
    let fleet_sq = walk_unclassified(fleet_global, &known);
    let home_sq = walk_unclassified(fab_global, &known);
    json!({
        "rows": rows,
        "squatters": {
            "fleet": fleet_sq,
            "home": home_sq,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::isolated_check_children_line;
    use fleetd_infra::child::CheckChildIo;

    #[test]
    fn clock_passes_formats_isolated_check_children_line() {
        assert_eq!(isolated_check_children_line(Vec::new()), None);
        let line = isolated_check_children_line(vec![
            CheckChildIo {
                label: "editcheck".into(),
                runs: 4,
                read_bytes: 2 * 1024 * 1024,
                write_bytes: 512 * 1024,
                unknown_io: 0,
                fallback_runs: 0,
                last_fallback_reason: None,
            },
            CheckChildIo {
                label: "tick-release-export-check".into(),
                runs: 2,
                read_bytes: 10 * 1024 * 1024,
                write_bytes: 1024 * 1024,
                unknown_io: 1,
                fallback_runs: 0,
                last_fallback_reason: None,
            },
        ])
        .expect("non-empty check children produces line");
        assert!(
            line.starts_with("passes: isolated check children (from check-slice receipts): "),
            "{line}"
        );
        assert!(
            line.contains("tick-release-export-check x2 ~10.0MB write ~1.0MB (1 unmeasured), editcheck x4 ~2.0MB write ~512.0KB"),
            "{line}"
        );

        let fb_line = isolated_check_children_line(vec![
            CheckChildIo {
                label: "editcheck".into(),
                runs: 1,
                read_bytes: 1024 * 1024,
                write_bytes: 256 * 1024,
                unknown_io: 1,
                fallback_runs: 2,
                last_fallback_reason: Some("unit_not_started"),
            },
            CheckChildIo {
                label: "tick-release-export-check".into(),
                runs: 0,
                read_bytes: 0,
                write_bytes: 0,
                unknown_io: 0,
                fallback_runs: 3,
                last_fallback_reason: Some("empty_slice"),
            },
        ])
        .expect("fallback rows produce line");
        assert!(
            fb_line.contains("editcheck x1 ~1.0MB write ~256.0KB (1 unmeasured, 2 direct fallback (billed to the front's children: unit_not_started))"),
            "{fb_line}"
        );
        assert!(
            fb_line.contains("tick-release-export-check x0 ~0B write ~0B (3 direct fallback (billed to the front's children: empty_slice))"),
            "{fb_line}"
        );
    }

    /// goal/12: `fleet jobs` and `job_beats` must not spawn their own `systemctl --user list-units`
    /// per read — `loaded_units` rides `unit_census::user_units`, so repeat reads inside the
    /// [`CENSUS_TTL_NS`](fleetd_infra::unit_census::CENSUS_TTL_NS) window add no reap.
    #[test]
    fn loaded_units_shares_the_census_spawn_per_window() {
        fn systemctl_reaps() -> u64 {
            fleetd_infra::child::reaped_children()
                .iter()
                .filter(|(program, _, _, _, _)| program == "systemctl")
                .map(|(_, _, n, _, _)| *n)
                .sum()
        }
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(1));
        let _ = super::loaded_units();
        let first = systemctl_reaps();
        let _ = super::loaded_units();
        assert_eq!(
            systemctl_reaps(),
            first,
            "a second loaded_units inside the TTL window must not respawn systemctl"
        );
    }

    #[test]
    fn timer_states_maps_census_triples_to_jobs_states() {
        let triple = |l: &str, a: &str, s: &str| (l.to_string(), a.to_string(), s.to_string());
        let units = std::collections::BTreeMap::from([
            ("a.timer".to_string(), triple("loaded", "active", "running")),
            ("b.timer".to_string(), triple("loaded", "failed", "failed")),
            ("c.service".to_string(), triple("loaded", "active", "running")),
        ]);
        let got = super::timer_states(&units);
        assert_eq!(got.get("a").map(String::as_str), Some("active/running"));
        assert_eq!(got.get("b").map(String::as_str), Some("failed"));
        assert_eq!(got.len(), 2, "only .timer names map, keys lose the suffix: {got:?}");
    }

    #[test]
    fn summarize_job_beats_preserves_units_err() {
        let got = super::summarize_job_beats(
            vec![serde_json::json!({"beat": "ok"}), serde_json::json!({"beat": "grey"})],
            Some("systemctl refused".into()),
        );
        assert_eq!(got.checked, 2);
        assert_eq!(got.grey, 1);
        assert_eq!(got.units_err.as_deref(), Some("systemctl refused"));
    }

    #[test]
    fn unit_timer_period_comes_from_unit_and_silences_at_three_periods() {
        let block = "\
Id=fleet-dev-release-follow.timer
TimersMonotonic={ OnUnitActiveUSec=5min ; next_elapse=2d 19h 54min 38.945273s }
TimersMonotonic={ OnBootUSec=15min ; next_elapse=15min }
LastTriggerUSec=@1798665684
";
        let (unit, facts) = super::parse_timer_block(block).expect("timer block parses");
        assert_eq!(unit, "fleet-dev-release-follow");
        assert_eq!(facts.last_run_s, Some(1_798_665_684.0));
        assert_eq!(facts.period_s, Some(300.0));
        assert_eq!(facts.schedule.as_deref(), Some("every 5min"));

        // Even when the ledger fallback still claims "every 60s", the timer's own 300s governs.
        let (sched, period) = super::resolve_unit_timer_schedule(Some(&facts), "every 60s".into());
        assert_eq!(sched, "every 5min");
        assert_eq!(period, Some(300.0));

        let last = facts.last_run_s.unwrap();
        // 355s age on a 300s unit is healthy (not red); 901s (> 3 * 300s = 15 min) is red.
        let (beat_355, why_355) = super::evaluate_job_beat(
            "release_follow", true, Some(true), false, Some(last), None, None, period, 0, 0, None, last + 355.0, "duty 7",
        );
        assert_ne!(beat_355, "red", "355s age on 300s timer must not ring: {why_355:?}");
        assert!(why_355.is_none());

        let (beat_900, why_900) = super::evaluate_job_beat(
            "release_follow", true, Some(true), false, Some(last), None, None, period, 0, 0, None, last + 900.0, "duty 7",
        );
        assert_ne!(beat_900, "red", "exactly 3 periods (900s) is not yet over 3 periods: {why_900:?}");

        let (beat_901, why_901) = super::evaluate_job_beat(
            "release_follow", true, Some(true), false, Some(last), None, None, period, 0, 0, None, last + 901.0, "duty 7",
        );
        assert_eq!(beat_901, "red");
        assert!(
            why_901.as_deref().is_some_and(|w| w.contains("> 3 periods of 300s")),
            "expected > 3 periods of 300s, got {why_901:?}"
        );
    }

    #[test]
    fn parse_timer_block_handles_calendar_compound_spans_and_oneshot_boot() {
        let daily = "\
Id=fleet-upstream-watch.timer
TimersCalendar={ OnCalendar=*-*-* 05:52:00 ; next_elapse=@1798725120 }
LastTriggerUSec=@1798638751
";
        let (u, f) = super::parse_timer_block(daily).unwrap();
        assert_eq!(u, "fleet-upstream-watch");
        assert_eq!(f.period_s, Some(86_400.0));
        assert_eq!(f.schedule.as_deref(), Some("at 05:52"));

        let compound = "\
Id=example.timer
TimersMonotonic={ OnUnitInactiveUSec=1h 30min ; next_elapse=1h }
TimersMonotonic={ OnUnitActiveUSec=2min 30s ; next_elapse=2min }
";
        let (_, fc) = super::parse_timer_block(compound).unwrap();
        assert_eq!(fc.period_s, Some(150.0));
        assert_eq!(fc.schedule.as_deref(), Some("every 2min 30s"));

        let boot_only = "\
Id=oneshot.timer
TimersMonotonic={ OnBootUSec=15min ; next_elapse=15min }
";
        let (_, fb) = super::parse_timer_block(boot_only).unwrap();
        assert_eq!(fb.period_s, None, "one-shot OnBootUSec must not become a repeating period");
        let (sched, p) = super::resolve_unit_timer_schedule(Some(&fb), "every 10min".into());
        assert_eq!(sched, "every 10min");
        assert_eq!(p, Some(600.0));

        assert_eq!(super::parse_systemd_calendar_period("*-*-* *:0/15:00").0, Some(900.0));
        assert_eq!(super::parse_systemd_calendar_period("hourly").0, Some(3600.0));
    }
}
