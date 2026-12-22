//! The start's own record: one stderr line per startup stage (`fleetd: start: <stage>...`), each with the stage's wall and CPU seconds, the bytes the process read in it and its RSS at the stage's end, so a start that is slow on a real estate names the stage that holds it.

use std::sync::Mutex;
use std::time::Instant;

/// /proc reports CPU in USER_HZ, 100 on every Linux the fleet runs.
const USER_HZ: f64 = 100.0;
/// statm counts 4 KiB pages on every Linux the fleet runs.
const PAGE: f64 = 4096.0;

/// Beneath the state root: where a start by hand sends what it says (`welcome`).
pub const HAND_LOG: &str = "fleetd.log";

struct Mark {
    begun: Instant,
    at: Instant,
    cpu: f64,
    read: u64,
}

static MARK: Mutex<Option<Mark>> = Mutex::new(None);
/// Whether the start has said ready (`stage("ready")`): past it, what is left of the start is bounded (the call record and
/// the accept thread), so a stop signal waits for the front instead of abandoning it.
static READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the start has passed its ready stage.
pub fn said_ready() -> bool {
    READY.load(std::sync::atomic::Ordering::Acquire)
}

/// Test fixture (debug builds only): a start that says this holds just past its ready stage, its front not yet handed to
/// the signal wait, until that wait has looked for the front and found none (or 30 s), so a signal sent on seeing the
/// front ready lands in that window every run (tests/reload_swap.rs).
#[cfg(debug_assertions)]
pub const HOLD_AFTER_READY_ENV: &str = "FLEETD_START_HOLD_AFTER_READY";
#[cfg(debug_assertions)]
static LOOKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The signal wait looked for the started front and found none yet (the fixture's release).
#[cfg(debug_assertions)]
pub fn looked_for_the_front() {
    LOOKED.store(true, std::sync::atomic::Ordering::Release);
}

/// The fixture's hold: see [`HOLD_AFTER_READY_ENV`].
#[cfg(debug_assertions)]
pub fn hold_after_ready() {
    if !std::env::var_os(HOLD_AFTER_READY_ENV).is_some_and(|v| !v.is_empty()) {
        return;
    }
    let until = Instant::now() + std::time::Duration::from_secs(30);
    while !LOOKED.load(std::sync::atomic::Ordering::Acquire) && Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// (CPU seconds, bytes read by read(2) and friends, RSS in MiB) of this process, each None when /proc does not say.
fn now() -> (Option<f64>, Option<u64>, Option<f64>) {
    // fail-open-allow: a start figure /proc cannot give prints its last value or UNKNOWN; it never stops the start
    let cpu = std::fs::read_to_string("/proc/self/stat").ok().and_then(|s| {
        let f: Vec<&str> = s.rsplit_once(')')?.1.split_whitespace().collect();
        let u = f.get(11)?.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)?;
        let sys = f.get(12)?.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)?;
        Some((u + sys) / USER_HZ)
    });
    // fail-open-allow: a start figure /proc cannot give prints its last value or UNKNOWN; it never stops the start
    let read = std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:").and_then(|v| v.trim().parse().ok())));
    // statm, not status: each stage's reads count in a restart's read budget (tests/lifecycle.rs), and status is 1.4 kB.
    // fail-open-allow: a start figure /proc cannot give prints its last value or UNKNOWN; it never stops the start
    let rss = std::fs::read_to_string("/proc/self/statm").ok().and_then(|s| {
        let pages = s.split_whitespace().nth(1)?.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)?;
        Some(pages * PAGE / 1_048_576.0)
    });
    (cpu, read, rss)
}

/// Close the stage that ran since the last mark (or since the process began, for the first) and say it.
pub fn stage(name: &str) {
    if name == "ready" {
        READY.store(true, std::sync::atomic::Ordering::Release);
    }
    let (cpu, read, rss) = now();
    let mut mark = MARK.lock().unwrap_or_else(|p| p.into_inner());
    let t = Instant::now();
    let last = mark.get_or_insert(Mark { begun: t, at: t, cpu: 0.0, read: 0 });
    let (cpu, read) = (cpu.unwrap_or(last.cpu), read.unwrap_or(last.read));
    // One write for the whole line: `eprintln!` writes each piece on its own, and on a handover two fronts share this
    // log, so a piece of the other front's line could land inside this one.
    let line = format!(
        "fleetd: start: {name}: {:.2} s wall, {:.2} s cpu, {:.1} MiB read, rss {} (at {:.2} s)\n",
        t.saturating_duration_since(last.at).as_secs_f64(),
        (cpu - last.cpu).max(0.0),
        read.saturating_sub(last.read) as f64 / 1_048_576.0,
        rss.map_or("UNKNOWN".to_owned(), |r| format!("{r:.0} MiB")),
        t.saturating_duration_since(last.begun).as_secs_f64(),
    );
    // fail-open-allow: a log that does not take the line never stops the start, and never panics it as `eprintln!` would
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
    last.at = t;
    last.cpu = cpu;
    last.read = read;
}

/// The console's address, once it answers there: one line on standard error, in words the install guide and the release
/// walks read, and held for [`welcome`].
pub fn console(url: &str) {
    eprintln!("fleetd: console {url}");
    let _ = CONSOLE.set(url.to_owned());
}

static CONSOLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The console's address, once [`console`] said it.
pub fn console_url() -> Option<&'static str> {
    CONSOLE.get().map(String::as_str)
}

/// A start by hand that is ready says what the person needs on their terminal: it runs, where the console is, what to do
/// next, and the file every other line went to (`fleetd_infra::hand_start`). Any other start says nothing here.
/// `unread`: how many settings of theirs this release does not read (`settings::unread`).
pub fn welcome(unread: usize) {
    use fleetd_infra::hand_start::{log, show};
    let Some(log) = log() else { return };
    show("Fleet is running. Leave this terminal open; Ctrl-C stops it.");
    if let Some(url) = console_url() {
        show(&format!("fleetd: console {url}"));
    }
    if unread > 0 {
        show(&format!("{unread} of your settings no longer change anything in this version: `fleet settings diff` names them"));
    }
    show("Next, in a second terminal: fleet chat post --room lobby 'hello'");
    show(&format!("Everything else it says is in {}", log.display()));
}

/// The first mark: the start's clock begins here (the process's own CPU and reads before it count in the first stage).
pub fn begin() {
    let t = Instant::now();
    *MARK.lock().unwrap_or_else(|p| p.into_inner()) = Some(Mark { begun: t, at: t, cpu: 0.0, read: 0 });
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn hardening_stage_does_not_panic_when_mark_is_newer_than_call() {
        let future = Instant::now() + Duration::from_secs(60);
        {
            let mut mark = MARK.lock().unwrap_or_else(|p| p.into_inner());
            *mark = Some(Mark { begun: future, at: future, cpu: 0.0, read: 0 });
        }
        stage("hardening-clock-race");
        begin();
    }
}
