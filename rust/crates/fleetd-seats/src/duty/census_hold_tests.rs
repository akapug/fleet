
use super::SeatsDuty;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Estate {
    root: PathBuf,
    global: PathBuf,
    proc_root: PathBuf,
}

impl Drop for Estate {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Estate {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("census-hold-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let proc_root = root.join("proc");
        fs::create_dir_all(global.join("fleetd-front").join("seats")).unwrap();
        fs::create_dir_all(&proc_root).unwrap();
        Self { root, global, proc_root }
    }

    fn duty(&self) -> SeatsDuty {
        let mut duty = SeatsDuty::new(&self.global, &self.global.join("fleetd-front"), None);
        duty.proc_root = self.proc_root.clone();
        duty
    }

    /// A seat's harness under the planted /proc: stat, argv, the environ naming its seat, and a terminal stdin.
    fn harness(&self, pid: i32, seat: &str) {
        let dir = self.proc_root.join(pid.to_string());
        fs::create_dir_all(dir.join("fd")).unwrap();
        let tail = " 0".repeat(30);
        fs::write(dir.join("stat"), format!("{pid} (claude) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {}{tail}\n", 1000 + pid)).unwrap();
        fs::write(dir.join("cmdline"), "claude\0").unwrap();
        fs::write(dir.join("environ"), format!("FLEET_HOME={}\0FLEET_CHAT_NAME={seat}\0", self.root.display())).unwrap();
        std::os::unix::fs::symlink(self.root.join("bin").join("claude"), dir.join("exe")).unwrap();
        std::os::unix::fs::symlink(&self.root, dir.join("cwd")).unwrap();
        std::os::unix::fs::symlink("/dev/pts/9", dir.join("fd/0")).unwrap();
    }

    fn ends(&self, pid: i32) {
        fs::remove_dir_all(self.proc_root.join(pid.to_string())).unwrap();
    }

    fn settings(&self, doc: serde_json::Value) {
        fs::write(self.global.join("settings.json"), doc.to_string()).unwrap();
    }
}

fn seen(duty: &SeatsDuty, seat: &str) -> bool {
    duty.walk_census_cached().by_seat.contains_key(seat)
}

#[test]
fn a_census_ttl_of_zero_holds_no_pass() {
    let estate = Estate::new("zero");
    estate.settings(json!({"seats.census_ttl_s": 0}));
    estate.harness(4100, "alpha");
    let duty = estate.duty();
    assert!(seen(&duty, "alpha"), "the planted harness is a census row for its seat");
    estate.ends(4100);
    assert!(!seen(&duty, "alpha"), "with seats.census_ttl_s 0 the next walk sees the ended harness gone, never a held pass");
}

/// A caller that acts on the answer (a cleaner about to remove a file no live session may hold) asks for a walk of its own.
#[test]
fn who_now_lists_a_process_the_held_pass_lacks() {
    let estate = Estate::new("now");
    estate.harness(4300, "gamma");
    let duty = estate.duty();
    let pids = |words: &[&str]| {
        let answer = duty.who(&words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>());
        assert_eq!(answer.rc, 0, "{answer:?}");
        let doc: serde_json::Value = serde_json::from_str(&answer.lines.join("\n")).unwrap();
        doc["rows"].as_array().unwrap().iter().map(|row| row["pid"].as_i64().unwrap()).collect::<Vec<_>>()
    };
    assert_eq!(pids(&["--json"]), [4300]);
    estate.harness(4301, "gamma");
    assert_eq!(pids(&["--json"]), [4300], "a list may be as old as the hold");
    assert_eq!(pids(&["--json", "--now"]), [4300, 4301]);
}

#[test]
fn the_shipped_census_ttl_holds_the_pass() {
    let estate = Estate::new("held");
    estate.harness(4200, "beta");
    let duty = estate.duty();
    assert!(seen(&duty, "beta"));
    estate.ends(4200);
    assert!(seen(&duty, "beta"), "inside the hold the duty answers from the held pass");
}
