
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

use crate::selfsense::sense_turn;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("selfsense-tests-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(dead_code)]
fn _unused(_: &Value) {}

#[test]
fn selfsense_seats_opened_share_journal_dir_and_read_mb_bounds() {
    let tmp = TempDir::new("selfsense-opened");
    let journal_dir = tmp.path().join("journal");
    fs::create_dir_all(&journal_dir).unwrap();
    let report = journal_dir.join("2026-11-17-audit.md");
    let report_body: String = (0..10).map(|i| format!("line {i}\n")).collect();
    fs::write(&report, &report_body).unwrap();

    let tx = tmp.path().join("tx.jsonl");
    let rows = [
        json!({
            "role": "assistant",
            "content": [
                {"type": "tool_use", "name": "Read", "input": {"file_path": report.to_string_lossy(), "limit": 4}},
                {"type": "text", "text": "I reviewed 2026-11-17-audit.md carefully."}
            ]
        }),
    ];
    fs::write(&tx, format!("{}\n", rows[0])).unwrap();

    // 1. selfsense.seats empty => silent.
    let empty_seats = BTreeMap::from([
        ("selfsense.seats".into(), json!([])),
        ("selfsense.journal_dir".into(), json!(journal_dir.to_string_lossy())),
    ]);
    assert_eq!(
        sense_turn(tmp.path(), &empty_seats, Some("alpha"), Some("s1"), Some(tx.to_str().unwrap()), 1_700_000_000.0, 1024),
        None
    );

    // 2. selfsense.journal_dir empty => bare dated report name not resolved => silent.
    let no_journal = BTreeMap::from([
        ("selfsense.seats".into(), json!(["alpha"])),
        ("selfsense.journal_dir".into(), json!("")),
        ("selfsense.opened_share".into(), json!(0.5)),
    ]);
    assert_eq!(
        sense_turn(tmp.path(), &no_journal, Some("alpha"), Some("s2"), Some(tx.to_str().unwrap()), 1_700_000_000.0, 1024),
        None
    );

    // 3. selfsense.opened_share: 4/10 = 0.4; silent at 0.3, warns at 0.5.
    let low_share = BTreeMap::from([
        ("selfsense.seats".into(), json!(["alpha"])),
        ("selfsense.journal_dir".into(), json!(journal_dir.to_string_lossy())),
        ("selfsense.opened_share".into(), json!(0.3)),
    ]);
    assert_eq!(
        sense_turn(tmp.path(), &low_share, Some("alpha"), Some("s3"), Some(tx.to_str().unwrap()), 1_700_000_000.0, 1024),
        None
    );

    let high_share = BTreeMap::from([
        ("selfsense.seats".into(), json!(["alpha"])),
        ("selfsense.journal_dir".into(), json!(journal_dir.to_string_lossy())),
        ("selfsense.opened_share".into(), json!(0.5)),
    ]);
    let warned = sense_turn(
        tmp.path(),
        &high_share,
        Some("alpha"),
        Some("s4"),
        Some(tx.to_str().unwrap()),
        1_700_000_000.0,
        1024,
    )
    .expect("should warn when opened ratio < opened_share");
    assert!(warned.contains("2026-11-17-audit.md: 4 of 10 lines opened"), "{warned}");

    // 4. selfsense.first_read_mb: >1 MiB transcript hides older mention at 1 MiB, reveals at 2 MiB.
    let big_tx = tmp.path().join("big-tx.jsonl");
    let pad_line = format!("{}\n", json!({"role": "user", "content": "z".repeat(4096)}));
    let mut big_buf = format!("{}\n", rows[0]);
    for _ in 0..290 {
        big_buf.push_str(&pad_line);
    }
    fs::write(&big_tx, &big_buf).unwrap();

    let first_1mb = BTreeMap::from([
        ("selfsense.seats".into(), json!(["alpha"])),
        ("selfsense.journal_dir".into(), json!(journal_dir.to_string_lossy())),
        ("selfsense.first_read_mb".into(), json!(1)),
    ]);
    assert_eq!(
        sense_turn(tmp.path(), &first_1mb, Some("alpha"), Some("s5"), Some(big_tx.to_str().unwrap()), 1_700_000_000.0, 1024),
        None
    );

    let first_2mb = BTreeMap::from([
        ("selfsense.seats".into(), json!(["alpha"])),
        ("selfsense.journal_dir".into(), json!(journal_dir.to_string_lossy())),
        ("selfsense.first_read_mb".into(), json!(2)),
    ]);
    let seen_2mb = sense_turn(tmp.path(), &first_2mb, Some("alpha"), Some("s6"), Some(big_tx.to_str().unwrap()), 1_700_000_000.0, 1024);
    assert!(seen_2mb.as_deref().is_some_and(|s| s.contains("2026-11-17-audit.md")));

    // 5. selfsense.step_read_mb: append >1 MiB after first cursor; 1 MiB skips older appended mention, 2 MiB sees it.
    let step_tx = tmp.path().join("step-tx.jsonl");
    fs::write(&step_tx, "{\"role\":\"user\",\"content\":\"init\"}\n").unwrap();
    let step_1mb = BTreeMap::from([
        ("selfsense.seats".into(), json!(["alpha"])),
        ("selfsense.journal_dir".into(), json!(journal_dir.to_string_lossy())),
        ("selfsense.step_read_mb".into(), json!(1)),
    ]);
    let step_2mb = BTreeMap::from([
        ("selfsense.seats".into(), json!(["alpha"])),
        ("selfsense.journal_dir".into(), json!(journal_dir.to_string_lossy())),
        ("selfsense.step_read_mb".into(), json!(2)),
    ]);
    // Prime cursors for two independent sessions.
    let _ = sense_turn(tmp.path(), &step_1mb, Some("alpha"), Some("step-s1"), Some(step_tx.to_str().unwrap()), 1_700_000_000.0, 1024);
    let _ = sense_turn(tmp.path(), &step_2mb, Some("alpha"), Some("step-s2"), Some(step_tx.to_str().unwrap()), 1_700_000_000.0, 1024);
    let mut appended = String::from("{\"role\":\"user\",\"content\":\"init\"}\n");
    appended.push_str(&format!("{}\n", rows[0]));
    for _ in 0..290 {
        appended.push_str(&pad_line);
    }
    fs::write(&step_tx, &appended).unwrap();
    assert_eq!(
        sense_turn(tmp.path(), &step_1mb, Some("alpha"), Some("step-s1"), Some(step_tx.to_str().unwrap()), 1_700_000_000.0, 1024),
        None
    );
    let saw_step_2 = sense_turn(tmp.path(), &step_2mb, Some("alpha"), Some("step-s2"), Some(step_tx.to_str().unwrap()), 1_700_000_000.0, 1024);
    assert!(saw_step_2.as_deref().is_some_and(|s| s.contains("2026-11-17-audit.md")), "saw_step_2 = {saw_step_2:?}");
}

#[test]
fn selfsense_people_wait_days_wait_overlap_and_wait_rare_share() {
    let tmp = TempDir::new("selfsense-waits");
    let now = 1_700_000_000.0_f64;
    let five_days_ago = now - 5.0 * 86_400.0;

    fs::create_dir_all(tmp.path().join(".state")).unwrap();
    // Write 10 owner-words rows: 1 matching ask 5d ago + 9 background rows.
    // "quartz" appears in 1/10 (0.10), "cobalt" appears in 1/10 (0.10), "deploy" appears in 5/10 (0.50).
    // The record's own stamp shape: ISO text with milliseconds, never a number.
    let stamp = |s: f64| fleetd_infra::time::epoch_ts_f64(s).replace('Z', ".810Z");
    let mut owner_lines = vec![
        json!({"at": stamp(five_days_ago), "text": "please wait on quartz cobalt deploy release"}).to_string(),
    ];
    for i in 0..4 {
        owner_lines.push(json!({"at": stamp(now - 100.0), "text": format!("deploy status check {i}")}).to_string());
    }
    for i in 0..5 {
        owner_lines.push(json!({"at": stamp(now - 100.0), "text": format!("unrelated message number {i}")}).to_string());
    }
    fs::write(tmp.path().join(".state/owner-words.jsonl"), format!("{}\n", owner_lines.join("\n"))).unwrap();

    let tx = tmp.path().join("wait-tx.jsonl");
    fs::write(
        &tx,
        format!(
            "{}\n",
            json!({
                "role": "assistant",
                "content": "We are waiting on ali for quartz cobalt deploy signoff."
            })
        ),
    )
    .unwrap();

    // 1. selfsense.people: default does not match "ali", custom "alice=alice|ali" does.
    let default_people = BTreeMap::from([("selfsense.seats".into(), json!(["beta"]))]);
    assert_eq!(
        sense_turn(tmp.path(), &default_people, Some("beta"), Some("w1"), Some(tx.to_str().unwrap()), now, 1024),
        None
    );

    // 2. selfsense.wait_days: 5d-old ask backs the wait at wait_days=7, does not at wait_days=3.
    let days_7 = BTreeMap::from([
        ("selfsense.seats".into(), json!(["beta"])),
        ("selfsense.people".into(), json!(["alice=alice|ali"])),
        ("selfsense.wait_days".into(), json!(7.0)),
        ("selfsense.wait_overlap".into(), json!(2)),
        ("selfsense.wait_rare_share".into(), json!(0.15)),
    ]);
    assert_eq!(
        sense_turn(tmp.path(), &days_7, Some("beta"), Some("w2"), Some(tx.to_str().unwrap()), now, 1024),
        None,
        "backed by 5d-old ask within 7d window"
    );

    let days_3 = BTreeMap::from([
        ("selfsense.seats".into(), json!(["beta"])),
        ("selfsense.people".into(), json!(["alice=alice|ali"])),
        ("selfsense.wait_days".into(), json!(3.0)),
        ("selfsense.wait_overlap".into(), json!(2)),
        ("selfsense.wait_rare_share".into(), json!(0.15)),
    ]);
    let warn_days = sense_turn(tmp.path(), &days_3, Some("beta"), Some("w3"), Some(tx.to_str().unwrap()), now, 1024)
        .expect("5d-old ask is outside 3d window");
    assert!(warn_days.contains("waiting on alice"), "{warn_days}");

    // 3. selfsense.wait_overlap: 2 rare words ("quartz", "cobalt") pass at 2, fail at 3.
    let overlap_3 = BTreeMap::from([
        ("selfsense.seats".into(), json!(["beta"])),
        ("selfsense.people".into(), json!(["alice=alice|ali"])),
        ("selfsense.wait_days".into(), json!(7.0)),
        ("selfsense.wait_overlap".into(), json!(3)),
        ("selfsense.wait_rare_share".into(), json!(0.15)),
    ]);
    assert!(
        sense_turn(tmp.path(), &overlap_3, Some("beta"), Some("w4"), Some(tx.to_str().unwrap()), now, 1024)
            .is_some(),
        "only 2 rare words shared, overlap 3 must warn"
    );

    // 4. selfsense.wait_rare_share: raising rare_share to 0.6 includes "deploy" (0.50), so overlap=3 now backs it!
    let rare_06 = BTreeMap::from([
        ("selfsense.seats".into(), json!(["beta"])),
        ("selfsense.people".into(), json!(["alice=alice|ali"])),
        ("selfsense.wait_days".into(), json!(7.0)),
        ("selfsense.wait_overlap".into(), json!(3)),
        ("selfsense.wait_rare_share".into(), json!(0.6)),
    ]);
    assert_eq!(
        sense_turn(tmp.path(), &rare_06, Some("beta"), Some("w5"), Some(tx.to_str().unwrap()), now, 1024),
        None,
        "with wait_rare_share=0.6, deploy becomes rare so 3 words match"
    );
}
