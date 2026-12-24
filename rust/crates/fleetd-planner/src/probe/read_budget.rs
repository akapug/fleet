//! Native history fold safety: rejudges time, ignores torn/oversized rows, never follows symlinks.

use serde_json::json;
use std::fs;
use std::io::Write;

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
