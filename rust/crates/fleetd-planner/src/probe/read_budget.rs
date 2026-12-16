//! A resident capacity timer must see the append without reading the whole native history again.

use super::{Outcome, Pass, PASS_DOC, PASS_ID};
use fleetd_bones::{clock::Mount, Bones};
use fleetd_infra::time::UtcTimestamp;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::time::{Duration, Instant};

// The clock books cumulative /proc/thread-self/io rchar around Body::run on the actual timer thread.
fn tick(clock: &Bones, n: u64) -> u64 {
    clock.ask(PASS_ID).unwrap();
    let start = Instant::now();
    loop {
        let job = clock.job(PASS_ID).unwrap();
        if job.runs >= n {
            assert_eq!(job.cost.calls, n);
            assert_eq!(job.last.unwrap().outcome, Outcome::Changed);
            eprintln!("capacity-probe tick={n} cpu={:?} cumulative_wall={:?}", job.cost.last, job.cost.wall);
            return job.cost.read.expect("timer thread rchar");
        }
        assert!(start.elapsed() < Duration::from_secs(10), "missing capacity tick {n}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn native_fold_rejudges_time_and_forgets_replaced_or_unreadable_rows() {
    let now = 1_797_300_000.0;
    let root = std::env::temp_dir().join(format!("probe-fold-{}-{:?}", std::process::id(), std::thread::current().id()));
    fs::create_dir(&root).unwrap();
    let history = root.join("native.jsonl");
    let row = |at, used: f64| json!({
        "provider": "anthropic", "account": "sample", "probed_at": crate::clock::utc_stamp(at), "status": "allowed",
        "gauges": [{"label": "7d", "utilization": used}, {"label": "5h", "reset": now + 30.0}]
    });
    let mut fold = super::NativeHistory::default();
    let mut read = |at| fold.rows(&history, at, 60.0);
    fs::write(&history, format!("{}\n{}\n{{", row(now, 0.4), row(now - 5.0, 0.8))).unwrap();
    assert_eq!(read(now)[0]["longest_pct"], 40.0);
    assert_eq!(read(now + 31.0)[0]["five_h_over"], true);
    assert_eq!(read(now + 61.0)[0]["state"], "stale");
    // fail-open-allow: a test writes its own history file and unwraps.
    let append = |s: &str| fs::OpenOptions::new().append(true).open(&history).unwrap().write_all(s.as_bytes()).unwrap();
    append(&row(now + 70.0, 0.6).to_string()[1..]);
    assert_eq!(read(now + 70.0)[0]["longest_pct"], 60.0, "valid last row without newline");
    append("bad\n");
    assert_eq!(read(now)[0]["longest_pct"], 40.0, "an unfinished last line is not committed");
    let replacement = root.join("replacement");
    fs::write(&replacement, format!("{}\n", row(now - 10.0, 0.2))).unwrap();
    fs::rename(&replacement, &history).unwrap();
    assert_eq!(read(now)[0]["longest_pct"], 20.0);
    // fail-open-allow: a test writes its own history file and unwraps.
    fs::OpenOptions::new().write(true).open(&history).unwrap().set_len((64 << 20) + 1).unwrap();
    assert!(read(now).is_empty(), "over the bound never serves a held value");
    fs::rename(&history, &replacement).unwrap();
    fs::write(&replacement, format!("{}\n", row(now, 0.9))).unwrap();
    std::os::unix::fs::symlink(&replacement, &history).unwrap();
    assert!(read(now).is_empty(), "never follow a symlink");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn repeated_timer_reads_only_the_native_append() {
    let now = UtcTimestamp::now().unwrap().as_unix_f64();
    let root = std::env::temp_dir().join(format!("probe-read-{}-{now}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let history = root.join("native.jsonl");
    let row = |at, utilization: f64| json!({
        "provider": "anthropic", "account": "synthetic", "status": "allowed",
        "probed_at": crate::clock::utc_stamp(at), "gauges": [{"label": "7d", "utilization": utilization}]
    });
    let mut hot = row(now - 60.0, 0.95);
    hot["padding"] = json!("x".repeat(4096));
    fs::write(&history, format!("{hot}\n").repeat(512)).unwrap();
    let bytes = fs::metadata(&history).unwrap().len();
    let settings = json!({
        "clock.zone": "UTC", "capacity.native_history": history,
        "capacity.rules": ["name=native-hot:target=seat-a:source=native:metric=longest_pct:op=gte:value=90:cap=1:restore=3"]
    });
    fs::write(root.join(crate::settings::OVERRIDES), settings.to_string()).unwrap();
    let clock = Bones::start_in(&root, &|_| None).unwrap();
    clock.mount(PASS_ID, Mount {
        inputs: Vec::new(), due_in: Some(Pass::every(&root)), at_start: false, doc: PASS_DOC.into(),
        body: Box::new(Pass::new(&root, Default::default(), None)),
    }).unwrap();
    let cap = || crate::capacity::Inputs::load(&root, now).words["seat-a"].standing();
    let cold = tick(&clock, 1);
    assert_eq!(cap(), Some(1), "the hot reading must impose the cap");
    let append = format!("{}\n", row(now, 0.10));
    // fail-open-allow: a test writes its own history file and unwraps.
    fs::OpenOptions::new().append(true).open(&history).unwrap().write_all(append.as_bytes()).unwrap();
    let warm = tick(&clock, 2) - cold;
    eprintln!("capacity-probe history={bytes} append={} cold_rchar={cold} warm_rchar={warm}", append.len());
    assert_eq!(cap(), Some(3), "only the appended clear reading restores the cap");
    clock.stop();
    fs::remove_dir_all(root).unwrap();
    assert!(cold >= bytes, "cold control missed the native history: {cold} < {bytes}");
    assert!(warm < bytes / 4, "timer reread the native history: {warm} of {bytes} bytes");
}
