//! `fab job top`: what a running job's processes are doing on its node, read from its cgroup over one sample.
//!
//! The older release had it; the port answered the grant and the cores used alone. The node prints what the kernel
//! holds at both ends of the sample (SCRIPT); the arithmetic, the masking and the rows are here. It writes nothing.

use serde_json::{json, Value};
use std::collections::BTreeMap;

/// How long the sample is, in seconds; a caller waits it out.
pub(crate) const SAMPLE_S: f64 = 1.0;
/// The most rows of processes and of threads a reading keeps, and the characters of a command line.
const PROCESSES: usize = 10;
const THREADS: usize = 10;
const ARGV_CHARS: usize = 120;
const PRESSURES: [&str; 3] = ["cpu", "io", "memory"];

/// The node's half: `$1` the attempt, `$2` the sample in seconds. Exit 5: it runs no such job. One line is one fact:
/// K ticks page | G cgroup | l file text | q pressure text, then at each end S uptime | c cpu.stat | p PID stat |
/// t PID TID stat, and at the last end w PID TID wchan | a PID argv.
pub(crate) const SCRIPT: &str = r#"
ATT="$1"; L="$HOME/fab/logs"; P=/proc; G=
[ -r "$L/$ATT.cgroup" ] && read -r G < "$L/$ATT.cgroup" 2>/dev/null
case "$G" in *..*) exit 5;; */"fab-$ATT.scope"|*/"$ATT.service") ;; *) exit 5;; esac
[ -d "$G" ] && [ ! -e "$L/$ATT.exit" ] || exit 5
exec 2>/dev/null
_one() { local X=; IFS= read -r -d '' X < "$2"; X=${X%$'\n'}; [ -z "$X" ] || printf '%s %s\n' "$1" "${X//$'\n'/ }"; }
_lines() { local X; while IFS= read -r X; do printf '%s %s\n' "$1" "$X"; done < "$2"; }
_sample() {
  local T D PID A; local -a PIDS
  read -r T _ < "$P/uptime"; printf 'S %s\n' "$T"
  _lines c "$G/cpu.stat"
  # A job may make groups of its own under its scope.
  mapfile -t PIDS < <(find "$G" -name cgroup.procs -exec cat {} + | sort -nu)
  for PID in "${PIDS[@]}"; do
    _one "p $PID" "$P/$PID/stat"
    for D in "$P/$PID"/task/[0-9]*; do
      _one "t $PID ${D##*/}" "$D/stat"
      [ "$1" != end ] || _one "w $PID ${D##*/}" "$D/wchan"
    done
    [ "$1" = end ] || continue
    A=(); mapfile -d '' -t A < "$P/$PID/cmdline"; A="${A[*]}"; A=${A//$'\n'/ }; printf 'a %s %s\n' "$PID" "${A:0:4000}"
  done
}
printf 'K %s %s\nG %s\n' "$(getconf CLK_TCK)" "$(getconf PAGESIZE)" "$G"
_one 'l cpu.max' "$G/cpu.max"; _one 'l cpu.weight' "$G/cpu.weight"
_sample start; sleep "$2"; _sample end
for F in cpu io memory; do _lines "q $F" "$G/$F.pressure"; done
exit 0
"#;

struct Stat { state: String, ticks: u64, rss_pages: u64, threads: u64, name: String }

/// A /proc stat line; None when it is not whole (the process ended as it was read).
fn stat(text: &str) -> Option<Stat> {
    let (head, tail) = text.rsplit_once(')')?;
    let rest: Vec<&str> = tail.split_whitespace().collect();
    let n = |i: usize| rest.get(i)?.parse::<u64>().ok();
    Some(Stat { state: (*rest.first()?).to_owned(), ticks: n(11)?.saturating_add(n(12)?), rss_pages: n(21)?, threads: n(17)?, name: head.split_once('(')?.1.to_owned() })
}

#[derive(Default)]
struct End { at: f64, cpu: BTreeMap<String, u64>, processes: BTreeMap<u32, Stat>, threads: BTreeMap<(u32, u32), Stat> }

/// A command line or a process's own word as a reader sees it: secrets masked (the one masker) before the cut, and no
/// control character to work the reader's terminal.
fn shown(text: &str, chars: usize) -> String {
    fleetd_infra::mask::mask_text(text).chars().take(chars).map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn round(v: f64, places: i32) -> f64 { let k = 10f64.powi(places); (v * k).round() / k }

/// The reading in what SCRIPT printed; None when it holds no whole sample.
pub(crate) fn reading(out: &str) -> Option<Value> {
    let mut ends: Vec<End> = Vec::new();
    let (mut ticks, mut page, mut cgroup) = (100.0, 4096u64, "");
    let (mut limits, mut waits, mut argv, mut pressure) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new(), BTreeMap::<&str, serde_json::Map<String, Value>>::new());
    for line in out.lines() {
        let Some((tag, rest)) = line.split_once(' ') else { continue };
        let (first, after) = rest.split_once(' ').unwrap_or((rest, ""));
        match tag {
            "K" => { ticks = first.parse().ok().filter(|t| *t > 0.0).unwrap_or(ticks); page = after.parse().unwrap_or(page); }
            "G" => cgroup = rest,
            "l" => { limits.insert(first, after); }
            "S" => ends.push(End { at: first.parse().ok()?, ..End::default() }),
            "c" => if let (Some(e), Ok(n)) = (ends.last_mut(), after.parse()) { e.cpu.insert(first.to_owned(), n); },
            "p" => if let (Some(e), Ok(pid), Some(s)) = (ends.last_mut(), first.parse(), stat(after)) { e.processes.insert(pid, s); },
            "t" | "w" => {
                let Some((tid, text)) = after.split_once(' ') else { continue };
                let (Ok(pid), Ok(tid)) = (first.parse::<u32>(), tid.parse::<u32>()) else { continue };
                if tag == "w" { waits.insert((pid, tid), text); }
                else if let (Some(e), Some(s)) = (ends.last_mut(), stat(text)) { e.threads.insert((pid, tid), s); }
            }
            "a" => { argv.insert(first.parse::<u32>().ok()?, after); }
            "q" => {
                let held = pressure.entry(first).or_default();
                let mut words = after.split_whitespace();
                let Some(kind @ ("some" | "full")) = words.next() else { continue };
                let of: BTreeMap<&str, f64> = words.filter_map(|w| w.split_once('=')).filter_map(|(k, v)| Some((k, v.parse().ok()?))).collect();
                if let (Some(a), Some(b)) = (of.get("avg10"), of.get("avg60")) { held.insert(kind.to_owned(), json!({ "avg10": a, "avg60": b })); }
            }
            _ => {}
        }
    }
    let [before, after] = ends.as_slice() else { return None };
    let wall = after.at - before.at;
    if wall <= 0.0 { return None; }
    let pct = |now: u64, was: Option<&Stat>| round(now.saturating_sub(was.map_or(0, |w| w.ticks)) as f64 * 100.0 / ticks / wall, 1);
    let wait = |pid: u32, tid: u32| waits.get(&(pid, tid)).copied().unwrap_or("-");
    let mut rows: Vec<(f64, u32, &Stat)> = after.processes.iter().map(|(pid, s)| (pct(s.ticks, before.processes.get(pid)), *pid, s)).collect();
    rows.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let busiest = rows.first().map(|r| r.1);
    let mut threads: Vec<(f64, u32, &Stat)> = after.threads.iter().filter(|((pid, _), _)| Some(*pid) == busiest)
        .map(|((pid, tid), s)| (pct(s.ticks, before.threads.get(&(*pid, *tid))), *tid, s)).collect();
    threads.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let cpu = |e: &End, k: &str| e.cpu.get(k).copied();
    let moved = |k: &str| Some(cpu(after, k)?.saturating_sub(cpu(before, k)?));
    Some(json!({
        "cgroup": cgroup, "sample_s": round(wall, 3), "cpu_max": limits.get("cpu.max"), "cpu_weight": limits.get("cpu.weight"),
        "cpu_stat": { "usage_usec": cpu(after, "usage_usec"), "nr_throttled": cpu(after, "nr_throttled"), "throttled_usec": cpu(after, "throttled_usec") },
        "cores_used": moved("usage_usec").map(|u| round(u as f64 / 1e6 / wall, 2)), "throttled_in_sample": moved("nr_throttled").unwrap_or(0),
        "pressure": PRESSURES.iter().map(|k| ((*k).to_owned(), json!(pressure.get(k)))).collect::<serde_json::Map<_, _>>(),
        "process_count": rows.len(), "thread_count": after.threads.len(), "busiest_pid": busiest,
        "processes": rows.iter().take(PROCESSES).map(|(p, pid, s)| json!({
            "pid": pid, "state": s.state, "cpu_pct": p, "rss_bytes": s.rss_pages.saturating_mul(page), "threads": s.threads,
            "wchan": wait(*pid, *pid), "argv": shown(argv.get(pid).filter(|a| !a.is_empty()).copied().unwrap_or(&s.name), ARGV_CHARS),
        })).collect::<Vec<_>>(),
        "threads": threads.iter().take(THREADS).map(|(p, tid, s)| json!({
            "tid": tid, "state": s.state, "cpu_pct": p, "name": shown(&s.name, 32), "wchan": wait(busiest.unwrap_or(0), *tid),
        })).collect::<Vec<_>>(),
    }))
}

fn size(bytes: u64) -> String {
    for (unit, scale) in [("G", 1u64 << 30), ("M", 1 << 20), ("K", 1 << 10)] {
        if bytes >= scale { return format!("{:.1}{unit}", bytes as f64 / scale as f64); }
    }
    format!("{bytes}B")
}

/// cpu.max in words: its cores, or that nothing caps it.
fn cap(cpu_max: Option<&str>) -> String {
    let Some(text) = cpu_max else { return "-".into() };
    match text.split_once(' ').map(|(q, p)| (q, p.trim().parse::<f64>())) {
        Some(("max", _)) => format!("{text} (no cap)"),
        Some((quota, Ok(period))) if period > 0.0 => quota.parse::<f64>().map_or(text.to_owned(), |q| format!("{text} ({} cores)", round(q / period, 2))),
        _ => text.to_owned(),
    }
}

/// The reading as rows, `who` its job and node.
pub(crate) fn text(who: &str, r: &Value) -> String {
    let words = |v: &Value| match v { Value::Null => "-".to_owned(), Value::String(s) => s.clone(), v => v.to_string() };
    let short = |v: &Value| words(v).chars().take(20).collect::<String>();
    let mut out = vec![
        format!("{who}, cgroup {}, sampled {:.1} s", words(&r["cgroup"]), r["sample_s"].as_f64().unwrap_or(0.0)),
        format!("cpu.max {}  CPUWeight {}", cap(r["cpu_max"].as_str()), words(&r["cpu_weight"])),
        format!("cpu.stat usage_usec {} nr_throttled {} throttled_usec {}; {} cores busy over the sample, throttled {} times in it",
            words(&r["cpu_stat"]["usage_usec"]), words(&r["cpu_stat"]["nr_throttled"]), words(&r["cpu_stat"]["throttled_usec"]),
            r["cores_used"].as_f64().map_or("-".to_owned(), |c| format!("{c:.2}")), words(&r["throttled_in_sample"])),
        "pressure     some avg10 avg60   full avg10 avg60".to_owned(),
    ];
    for kind in PRESSURES {
        let held = &r["pressure"][kind];
        if held.is_null() { out.push(format!("  {kind:<8}   unread")); continue; }
        let cell = |k: &str, avg: &str| held[k][avg].as_f64().map_or("-".to_owned(), |v| format!("{v:.2}"));
        out.push(format!("  {kind:<8} {:>9} {:>5}   {:>9} {:>5}", cell("some", "avg10"), cell("some", "avg60"), cell("full", "avg10"), cell("full", "avg60")));
    }
    let rows = |k: &str| r[k].as_array().map(Vec::as_slice).unwrap_or_default();
    let used = |row: &Value| row["cpu_pct"].as_f64().unwrap_or(0.0);
    out.push(format!("{} processes, {} threads; top {} by CPU over the sample:", words(&r["process_count"]), words(&r["thread_count"]), rows("processes").len()));
    out.push(format!("{:>8} S {:>6} {:>8} {:<20} ARGV", "PID", "%CPU", "RSS", "WCHAN"));
    for p in rows("processes") {
        out.push(format!("{:>8} {} {:>6.1} {:>8} {:<20} {}", words(&p["pid"]), words(&p["state"]), used(p), size(p["rss_bytes"].as_u64().unwrap_or(0)), short(&p["wchan"]), words(&p["argv"])));
    }
    if !r["busiest_pid"].is_null() {
        out.push(format!("threads of pid {}, top {} by CPU:", words(&r["busiest_pid"]), rows("threads").len()));
        out.push(format!("{:>8} S {:>6} {:<20} NAME", "TID", "%CPU", "WCHAN"));
        for t in rows("threads") { out.push(format!("{:>8} {} {:>6.1} {:<20} {}", words(&t["tid"]), words(&t["state"]), used(t), short(&t["wchan"]), words(&t["name"]))); }
    }
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stat line: state, CPU ticks, resident pages, threads.
    fn line(pid: u32, comm: &str, state: &str, ticks: u64, rss: u64, threads: u32) -> String {
        format!("{pid} ({comm}) {state} 1 {pid} {pid} 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 {threads} 0 1000 0 {rss} 0 0 0")
    }

    /// The older release's own case: one host thread at 94 of 100 ticks beside thirty workers asleep, one of which ran a tick, and
    /// one process that ended inside the sample.
    fn printed() -> String {
        let end = |step: u64| {
            let mut out = format!("S {}.00\nc usage_usec {}\nc nr_throttled {}\nc throttled_usec {}\n", 10 + step, 5_000_000 + step * 1_020_000, 3 + step, 700 + step * 50);
            out += &format!("p 100 {}\n", line(100, "node", "R", 1000 + step * 97, 131_072, 3));
            for (tid, name, ticks) in [(100, "node", 900 + step * 94), (101, "libuv-worker", 50 + step * 3), (102, "V8 (Worker) x", 50)] {
                out += &format!("t 100 {tid} {}\n", line(tid, name, if tid == 100 { "R" } else { "S" }, ticks, 131_072, 3));
                if step == 1 { out += &format!("w 100 {tid} {}\n", if tid == 100 { "0" } else { "futex_wait" }); }
            }
            for pid in 200..230u32 {
                let s = line(pid, "workerd", "S", 300 + if pid == 229 { step } else { 0 }, 25_600, 1);
                out += &format!("p {pid} {s}\nt {pid} {pid} {s}\n");
                if step == 1 { out += &format!("w {pid} {pid} ep_poll\na {pid} workerd serve config-{pid}.capnp\n"); }
            }
            if step == 0 { out += &format!("p 999 {}\n", line(999, "esbuild", "S", 10, 100, 1)); }
            out
        };
        format!("K 100 4096\nG /cg/fab-att.scope\nl cpu.max 2500000 100000\nl cpu.weight 2500\n{}{}a 100 node vitest.mjs run\n\
            q cpu some avg10=71.25 avg60=68.10 avg300=50.00 total=1\nq cpu full avg10=0.00 avg60=0.00 avg300=0.00 total=0\nq io some avg10=0.50 avg60=0.25 avg300=0.00 total=1\nq io full avg10=0.10 avg60=0.05 avg300=0.00 total=1\n", end(0), end(1))
    }

    #[test]
    fn one_pinned_thread_and_sleeping_workers_read_as_such() {
        let r = reading(&printed()).expect("a whole sample");
        assert_eq!((&r["cores_used"], &r["throttled_in_sample"], &r["sample_s"]), (&json!(1.02), &json!(1), &json!(1.0)));
        assert_eq!(r["cpu_stat"], json!({ "usage_usec": 6_020_000, "nr_throttled": 4, "throttled_usec": 750 }));
        assert_eq!((&r["process_count"], &r["thread_count"], &r["busiest_pid"]), (&json!(31), &json!(33), &json!(100)), "the one that ended is not counted");
        assert_eq!(r["processes"].as_array().unwrap().len(), PROCESSES);
        assert_eq!(r["processes"][0], json!({ "pid": 100, "state": "R", "cpu_pct": 97.0, "rss_bytes": 131_072u64 * 4096, "threads": 3, "wchan": "0", "argv": "node vitest.mjs run" }));
        assert_eq!((&r["processes"][1]["pid"], &r["processes"][1]["wchan"]), (&json!(229), &json!("ep_poll")), "the worker that ran a tick");
        let threads: Vec<_> = r["threads"].as_array().unwrap().iter().map(|t| (t["tid"].as_u64().unwrap(), t["cpu_pct"].as_f64().unwrap(), t["name"].as_str().unwrap())).collect();
        assert_eq!(threads, [(100, 94.0, "node"), (101, 3.0, "libuv-worker"), (102, 0.0, "V8 (Worker) x")]);
        assert_eq!((&r["pressure"]["cpu"]["some"], &r["pressure"]["memory"]), (&json!({ "avg10": 71.25, "avg60": 68.10 }), &Value::Null), "a pressure the kernel does not keep is unread, never zero");
        let said = text("job_1 on n", &r);
        for want in ["job_1 on n, cgroup /cg/fab-att.scope, sampled 1.0 s", "cpu.max 2500000 100000 (25 cores)  CPUWeight 2500", "1.02 cores busy over the sample, throttled 1 times in it",
            "  memory     unread", "31 processes, 33 threads; top 10 by CPU over the sample:", "threads of pid 100, top 3 by CPU:"] { assert!(said.lines().any(|l| l.contains(want)), "{want}: {said}"); }
        assert!(said.contains("512.0M"), "{said}");
        assert_eq!(cap(Some("max 100000")), "max 100000 (no cap)");
        assert!(reading("K 100 4096\nS 1.0\n").is_none(), "half a sample is none");
        // danger: secret: a command line that holds a secret reaches the reader masked, and is masked before it is cut.
        let (long, v) = ("x".repeat(100), "hush0123".repeat(2));
        for argv in [format!("app --token={v}"), format!("app api_key={v}"), format!("app --password {v}"),
            format!("curl -H Authorization: {} {v} u", "Bearer"), format!("app {long} token={v}")] {
            let said = reading(&printed().replace("vitest.mjs run", &argv)).expect("sample")["processes"][0]["argv"].as_str().unwrap().to_owned();
            assert!(!said.contains("hush") && said.chars().count() <= ARGV_CHARS, "{argv}: {said}");
        }
    }

    /// The node's half on this kernel's own /proc: a spinning child, in a group under the job's, over the sample asked.
    #[test]
    fn the_nodes_script_reads_a_live_process() {
        let home = std::env::temp_dir().join(format!("fab_job_top_{}", fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap())));
        let (logs, group) = (home.join("fab/logs"), home.join("fab-att.scope/own"));
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&group).unwrap();
        let mut child = std::process::Command::new("bash").args(["-c", "while :; do :; done", "spin me"]).spawn().unwrap();
        std::fs::write(logs.join("att.cgroup"), format!("{}\n", home.join("fab-att.scope").display())).unwrap();
        std::fs::write(home.join("fab-att.scope/cpu.max"), "max 100000\n").unwrap();
        std::fs::write(group.join("cgroup.procs"), format!("{}\n", child.id())).unwrap();
        let run = |sample: &str| std::process::Command::new("bash").args(["-uc", SCRIPT, "top", "att", sample]).env("HOME", &home).output().unwrap();
        let out = run("0.5");
        std::fs::write(logs.join("other.cgroup"), format!("{}\n", home.join("fab-att.scope").display())).unwrap();
        let others = std::process::Command::new("bash").args(["-uc", SCRIPT, "top", "other", "0.1"]).env("HOME", &home).output().unwrap();
        assert_eq!(others.status.code(), Some(5), "another attempt's cgroup is not this one's to read");
        std::fs::write(logs.join("att.exit"), "0\n").unwrap();
        let ended = run("0.5");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&home);
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{said}");
        let r = reading(&said).unwrap_or_else(|| panic!("{said}"));
        assert!(r["sample_s"].as_f64().is_some_and(|s| s >= 0.4), "{r}");
        let row = &r["processes"][0];
        assert_eq!((&row["pid"], &row["argv"]), (&json!(child.id()), &json!("bash -c while :; do :; done spin me")), "{r}");
        assert!(row["cpu_pct"].as_f64().is_some_and(|p| p > 0.0) && row["rss_bytes"].as_u64().is_some_and(|b| b > 0), "{r}");
        assert_eq!((&r["threads"][0]["tid"], &r["cpu_max"], &r["cores_used"]), (&json!(child.id()), &json!("max 100000"), &Value::Null), "a counter it cannot read is null");
        assert_eq!(ended.status.code(), Some(5), "an ended job has nothing to read");
    }
}