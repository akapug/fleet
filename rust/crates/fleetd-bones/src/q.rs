
use crate::clock::{hold, Cost, Outcome, Shared};
use crate::kernel::{clock_hm, secs, Held, Kernel, State};
use crate::heal::{self, HealSettings};
use crate::loops::Loops;
use crate::registry::Registration;
use fleetd_infra::duty::CliAnswer;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The kernel's own reads; no projection may take these names.
pub const BUILT_IN: [&str; 5] = ["events", "subscriptions", "obligations", "sources", "clock"];

pub const USAGE: &str = "usage: fleet q [PROJECTION [FILTER...]]
  One read over fleetd's kernel (docs/duty5-bones.md). No PROJECTION lists them with their owner and runs. events
  [--since SEQ] [--type PREFIX], subscriptions, obligations [--all], sources and clock [--top N] are the kernel's own.
  clock ranks the clock's jobs by CPU, with each one's last trigger, and says what the clock spends at rest.";

const JOBS_USAGE: &str = "usage: fleet jobs [list] [--json]
  Every scheduled job this server registers (ledger/duty5.jsonl): the unit timers with their schedule and their units'
  state, and the clock's jobs, each with the duty that owns its body and its last run. Units are the door's: it renders
  and installs each at the cut, so `install` and `run` are not verbs here.";

const DOOR: &str = "is the door's here: it renders and installs each unit timer at the cut. `fleet jobs` lists them with their units' state";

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
    (loops, healing): (&Loops, Option<&heal::Fold>),
    words: &[String],
    by: Option<&str>,
) -> CliAnswer {
    let (verb, args) = match words.split_first() {
        Some((v, a)) => (v.as_str(), a),
        None => return refused("bones: no verb".into(), 2),
    };
    match verb {
        "q" if asks_help(args) => CliAnswer { lines: lines(USAGE), ..CliAnswer::default() },
        "q" => q(shared, kernel, regs, (loops, healing), args),
        "jobs" if asks_help(args) => CliAnswer { lines: lines(JOBS_USAGE), ..CliAnswer::default() },
        "jobs" => jobs(shared, kernel, regs, args),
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
        crate::rollout::Alias::PROJECTION => return projection(shared, crate::rollout::PROJECTION, rest),
        _ => return projection(shared, name, rest),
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
        .filter(|(id, h)| (id.starts_with(heal::PREFIX) || id.starts_with(heal::BAR)) && h.state == State::Open)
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

fn projection(shared: &Shared, name: &str, args: &[String]) -> CliAnswer {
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
    let Some(cell) = shared.body_when_idle(&id, shared.settings.q_wait) else {
        return CliAnswer {
            rc: 4,
            ..CliAnswer::default()
        };
    };
    match cell.and_then(|c| hold(&c).answer(args)) {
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

fn short(data: &Value, cap: usize) -> String {
    let Some(map) = data.as_object() else {
        return String::new();
    };
    let text = map
        .iter()
        .filter(|(_, v)| !v.is_array() && !v.is_object())
        .map(|(k, v)| format!("{k}={}", crate::tails::py_str(v)))
        .collect::<Vec<_>>()
        .join(" ");
    text.chars().take(cap).collect()
}

fn events(shared: &Shared, args: &[String]) -> Vec<String> {
    let since: u64 = flag(args, "--since")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let kind = flag(args, "--type");
    let book = hold(&shared.book);
    let rows: Vec<_> = book
        .ring
        .iter()
        .filter(|e| e.seq > since && kind.is_none_or(|k| e.etype.starts_with(k)))
        .collect();
    let skip = rows.len().saturating_sub(shared.settings.events_shown);
    rows[skip..]
        .iter()
        .map(|e| {
            format!(
                "{} {} {} {} {}",
                e.seq,
                clock_hm(Some(secs(e.at))),
                e.etype,
                e.key,
                short(&e.data, shared.settings.event_data_chars)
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
/// window `rest`, against `bones.rest_cpu_budget_pct` and the window floor `bones.rest_window_s`. The share is
/// `100 * at_rest / rest`, the figure `fleet q clock` prints beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestVerdict {
    /// The window was under the floor: no measurement, never a verdict.
    Unknown { rest: Duration, floor: Duration },
    Within,
    Over,
}

/// Judge the clock thread's CPU at rest over `rest` against `budget` (a percentage of one core), with `floor`
/// (`bones.rest_window_s`) as the least window that is a measurement. A window at or above the floor is judged; a window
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
        .unwrap_or(shared.settings.clock_top);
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
    let floor = shared.settings.rest_window;
    match (thread_cpu, book.rest_cpu_from) {
        (Some(cpu), Some(from)) => {
            let pct = |c: Duration, over: Duration| {
                100.0 * c.as_secs_f64() / over.as_secs_f64().max(f64::EPSILON)
            };
            let at_rest = cpu.saturating_sub(from);
            let budget = shared.settings.rest_cpu_budget_pct;
            // A window under bones.rest_window_s is no measurement: UNKNOWN, never OVER and never "within". Its share is
            // not printed — `at_rest / ~0` is the denominator's artifact, not the thread's cost — so the at-rest clause
            // names the window and the floor that made it too short instead.
            let (verdict, at_rest_clause) = match rest_verdict(at_rest, rest, budget, floor) {
                RestVerdict::Unknown { rest, floor } => (
                    "UNKNOWN".to_string(),
                    format!(
                        "at rest {:.3}s in a {:.0}s window under bones.rest_window_s {:.0}s: too short to judge",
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
                "clock thread cpu {:.3}s over {:.0}s up ({:.3}% of a core); {at_rest_clause}: {verdict} bones.rest_cpu_budget_pct {budget}% (judged over bones.rest_window_s {:.0}s)",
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
                "worker (off the clock) {:.2}s in {} passes  max {:.3}s  wall {:.1}s  read {}  ",
                w.cpu.as_secs_f64(),
                w.calls,
                w.max.as_secs_f64(),
                w.wall.as_secs_f64(),
                bytes(w.read)
            )
        };
        out.push(format!(
            "{:<40} {:>8.2}s {:>5.1}%  {:>6} calls  {:>7.1}ms/call  max {:.3}s  wall {:.1}s  read {}  {worker}{}",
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
            "passes: top five by name, of {} kept records over {} jobs, by bytes read",
            records.len(),
            ranked.len()
        ));
        for (name, read, passes, millis) in ranked.into_iter().take(5) {
            out.push(format!(
                "{:<40} {:>9}  {:>6} passes  {:>8.1}ms",
                name,
                bytes(Some(read)),
                passes,
                millis
            ));
        }
        if let Some(latest) = records.iter().rev().find(|r| !r.reads.is_empty()) {
            let mut parts = latest.reads.clone();
            parts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let named = parts.iter().map(|(n, b)| format!("{n} {}", bytes(Some(*b)))).collect::<Vec<_>>().join(", ");
            out.push(format!("reads by source, newest {}: {named}", latest.name));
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
        let mut threads: BTreeMap<String, u64> = BTreeMap::new();
        if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
            for task in tasks.flatten() {
                let tid = task.file_name();
                // fail-open-allow: a thread that ended since the listing has no name; its tid stands in for it.
                let comm = std::fs::read_to_string(task.path().join("comm"))
                    .map(|c| c.trim().to_string())
                    .unwrap_or_else(|_| tid.to_string_lossy().into_owned());
                // fail-open-allow: a thread that ended since the listing has no figure; the line ranks live threads only.
                let rchar = std::fs::read_to_string(task.path().join("io")).ok().and_then(|io| {
                    io.lines().find_map(|l| l.strip_prefix("rchar:").and_then(|v| v.trim().parse::<u64>().ok()))
                });
                if let Some(rchar) = rchar {
                    *threads.entry(comm).or_insert(0) += rchar;
                }
            }
        }
        let mut th: Vec<(String, u64)> = threads.into_iter().collect();
        th.sort_by_key(|(_, rchar)| std::cmp::Reverse(*rchar));
        let top = th.iter().take(5)
            .map(|(name, rchar)| format!("{name} {}", bytes(Some(*rchar))))
            .collect::<Vec<_>>().join(", ");
        out.push(format!("passes: live threads by name (cumulative rchar): {top}"));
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
            out.push(format!("passes: reaped children by program (reaps; approximate read/write bytes from child rchar/wchar before reap; a git caller names its subcommand): {rows}"));
        }
        if let Some(line) = isolated_check_children_line(fleetd_infra::child::check_children()) {
            out.push(line);
        }
    }
    out
}

fn isolated_check_children_line(mut checks: Vec<fleetd_infra::child::CheckChildIo>) -> Option<String> {
    if checks.is_empty() {
        return None;
    }
    checks.sort_by_key(|c| std::cmp::Reverse((c.rchar, c.runs, c.fallback_runs)));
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
                bytes(Some(c.rchar)),
                bytes(Some(c.wchar))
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

const LOADED_UNITS_ARGS: [&str; 7] = [
    "--user",
    "list-units",
    "--type=timer",
    "--all",
    "--plain",
    "--no-legend",
    "--no-pager",
];

fn loaded_units(timeout: Duration) -> Result<BTreeMap<String, String>, String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(LOADED_UNITS_ARGS);
    let out = fleetd_infra::child::bounded(&mut cmd, None, timeout)
        .map_err(|e| format!("systemctl could not be read ({e}): unit states are UNKNOWN"))?;
    let Some(status) = out.status else {
        return Err("systemctl did not answer in bones.units_read_timeout_s: unit states are UNKNOWN".into());
    };
    if !status.success() {
        return Err(format!("systemctl refused the timer listing ({status}): unit states are UNKNOWN"));
    }
    let mut units = BTreeMap::new();
    for line in String::from_utf8_lossy(&out.out).lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        if let (Some(name), true) = (
            w.first().and_then(|n| n.strip_suffix(".timer")),
            w.len() >= 4,
        ) {
            let state = if w[2] == "active" {
                format!("active/{}", w[3])
            } else {
                w[2].to_string()
            };
            units.insert(name.to_string(), state);
        }
    }
    Ok(units)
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
        "kernel:sub:unearned" | "kernel:sub:drift-bar" => Some(("heal.enabled", true)),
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

fn jobs(shared: &Shared, kernel: &Kernel, regs: &[Registration], args: &[String]) -> CliAnswer {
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
    let settings = shared.live.now();
    let units = loaded_units(settings.units_read_timeout);
    let ran = remedies(kernel);
    let book = hold(&shared.book);
    let mut rows = Vec::new();
    for r in regs {
        let j = book.jobs.get(&r.id);
        let duty = r.duty().map_or("unowned".into(), |d| format!("duty {d}"));
        let setting_key = r.schedule_setting.as_ref().or(r.interval_setting.as_ref());
        let (schedule, state, mounted, runs, inputs_count, mounted_at_s, due_at_s, period_s, last_at_s) = if r.is_unit_timer() {
            let unit = r.unit.clone().unwrap_or_default();
            let state = match &units {
                Ok(u) => u.get(&unit).cloned().unwrap_or_else(|| "not-loaded".into()),
                Err(_) => "unknown".into(),
            };
            let is_loaded = state != "not-loaded" && state != "unknown";
            (schedule(shared, r), state, is_loaded, 0u64, 0usize, None, None, None, None)
        } else if let Some(name) = r.id.strip_prefix("timer:kernel:remedy:").filter(|n| kernel.has_remedy(n)) {
            // A remedy is mounted on the kernel, never as a clock job: it runs when an obligation naming it breaches.
            let (st, runs, last_at) = match ran.get(name) {
                Some((at, text)) => (text.clone(), 1u64, Some(*at)),
                None => ("never run".into(), 0u64, None),
            };
            ("on breach".to_string(), st, true, runs, 0usize, None, None, None, last_at)
        } else {
            let mounted = j.is_some_and(|j| j.mounted);
            let schedule = match j {
                Some(j) if mounted && !j.inputs.is_empty() => "on input".to_string(),
                // The wheel takes `due` when the run falls due and the run arms the next one; `period` stands between.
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
            )
        };
        let now_s = secs(SystemTime::now());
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
        // `proxy.provider` stands above the fork check's own switch.
        let provider = fleetd_infra::settings_until::over(&settings.values, fleetd_infra::parts::PROXY, now_s).and_then(Value::as_str);
        let (enabled_setting, enabled) = if r.name() == "kernel:tick:proxyfork" && !fleetd_infra::parts::own_proxy(provider) {
            (Some(fleetd_infra::parts::PROXY), Some(false))
        } else {
            (enabled_setting, enabled)
        };
        let interval_disabled = setting_disables_interval(shared, setting_key.map(String::as_str));
        let command = r.prior_source.as_deref().or(r.unit.as_deref()).unwrap_or("");
        rows.push(json!({
            "job": r.name(),
            "kind": r.kind,
            "unit": r.unit,
            "schedule": schedule,
            "setting": setting_key,
            "body": duty,
            "state": state,
            "command": command,
            "mounted": mounted,
            "runs": runs,
            "inputs_count": inputs_count,
            "mounted_at_s": mounted_at_s,
            "due_at_s": due_at_s,
            "period_s": period_s,
            "last_at_s": last_at_s,
            "enabled_setting": enabled_setting,
            "enabled": enabled,
            "interval_disabled": interval_disabled,
        }));
    }
    let err = units.as_ref().err().cloned();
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
        "{:<40} {:<20} {:<14} {:<8} {:<16} {}",
        "JOB", "KIND", "SCHEDULE", "BODY", "STATE", "COMMAND"
    )];
    for r in &rows {
        let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
        out.push(format!(
            "{:<40} {:<20} {:<14} {:<8} {:<16} {}",
            s("job"),
            s("kind"),
            s("schedule"),
            s("body"),
            s("state"),
            s("command")
        ));
    }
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
                rchar: 2 * 1024 * 1024,
                wchar: 512 * 1024,
                unknown_io: 0,
                fallback_runs: 0,
                last_fallback_reason: None,
            },
            CheckChildIo {
                label: "tick-release-export-check".into(),
                runs: 2,
                rchar: 10 * 1024 * 1024,
                wchar: 1024 * 1024,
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
                rchar: 1024 * 1024,
                wchar: 256 * 1024,
                unknown_io: 1,
                fallback_runs: 2,
                last_fallback_reason: Some("unit_not_started"),
            },
            CheckChildIo {
                label: "editcheck-clippy".into(),
                runs: 0,
                rchar: 0,
                wchar: 0,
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
            fb_line.contains("editcheck-clippy x0 ~0B write ~0B (3 direct fallback (billed to the front's children: empty_slice))"),
            "{fb_line}"
        );
    }

    /// danger: stuck: asking systemctl for all service units pulls ~90 KB per /health draw only to discard every .service line
    #[test]
    fn loaded_units_queries_only_timers() {
        assert!(
            super::LOADED_UNITS_ARGS.contains(&"--type=timer"),
            "loaded_units must request only --type=timer: {:?}",
            super::LOADED_UNITS_ARGS
        );
    }
}
