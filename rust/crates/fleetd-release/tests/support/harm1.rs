//! What a commit needs before it may go out (`source`), for a cut fixture: its HARM-1 receipt, as `scripts/harm1-wrong-allows
//! --keep` files it (`pass`), its answers in the landing log (`suites`), and its time live (`went_live`).

use fleetd_bones::land_passes::receipts::{write_receipt, ReceiptWriteOpts};
use fleetd_land::log::Event;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};

/// A passing `harm1-corpus/1` receipt of `sha`, with two cases its run did not test.
pub fn receipt(sha: &str) -> Value {
    json!({
        "schema": "harm1-corpus/1",
        "job": "job_harm1",
        "current": {"commit": sha},
        "counts": {"wrong_allows": 0, "not_tested": 2},
        "wrong_allows": [],
        "not_tested": ["pane-typing", "plan-pace-held"],
        "mutation": {"ran": true, "rule": "force_push"},
        "verdict": "pass",
        "why": [],
    })
}

/// File `receipt` under `sha` in the store the cut reads when `bones.goal.receipts_dir` names none.
pub fn file(global: &Path, sha: &str, receipt: &Value) -> PathBuf {
    let opts = ReceiptWriteOpts {
        producer: "test",
        written_at: Some("2026-12-16T00:00:00Z"),
        method_sha256: None,
        runner: None,
        command: None,
        input_digests: None,
    };
    write_receipt(&global.join(".state/goal-receipts"), sha, "harm1", receipt, &opts).unwrap()
}

pub fn pass(global: &Path, sha: &str) {
    file(global, sha, &receipt(sha));
}

/// `sha` of the repository with this address was listed with these tests in the landing log, each with its answer there
/// (None: nobody has answered). The rows are of a time far ahead, so that no test's clock finds them left out.
pub fn suites(global: &Path, url: &str, sha: &str, tests: &[(&str, Option<bool>)]) {
    let land = global.join("land");
    std::fs::create_dir_all(&land).unwrap();
    let kept = json!({"log": land.join("toy.jsonl"), "project": {"name": "toy", "url": url, "trunk": "main", "secrets": [], "types": [],
        "test": [], "parts": [], "door_core_ms": 1, "chosen_core_ms": 1}});
    std::fs::write(land.join("toy.json"), kept.to_string()).unwrap();
    let log = land.join("toy.jsonl");
    let seq = std::fs::read_to_string(&log).map_or(0, |t| t.lines().count());
    let place = json!({"commit": sha, "tree": sha, "parent": "f".repeat(40)});
    let id = |name: &str| json!(["part", "suite", name]);
    let reads: Vec<Value> = tests.iter().map(|(name, _)| json!([id(name), null])).collect();
    let listed = json!({"listed": {"place": place, "reads": reads}});
    let said = tests.iter().filter_map(|(name, passed)| Some((name, (*passed)?))).map(|(name, passed)| {
        json!({"answered": {"check": {"test": id(name)}, "place": place, "answer": if passed { "passed" } else { "failed" },
            "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}})
    });
    let mut out = std::fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
    for (n, event) in std::iter::once(listed).chain(said).enumerate() {
        serde_json::from_value::<Event>(event.clone()).expect("a row the landing engine writes");
        writeln!(out, "{}", json!({"seq": seq + n + 1, "at_ms": 4_000_000_000_000u64, "event": event})).unwrap();
    }
}

/// [`went_live`], and its one test passed there.
#[allow(dead_code)]
pub fn went_live_green(global: &Path, estate: &Path, src: &Path, sha: &str) -> PathBuf {
    suites(global, &src.join(".git").display().to_string(), sha, &[("t", Some(true))]);
    went_live(estate, src, sha)
}

/// `sha` of `src` is the live release under `estate`, and its post-flip watch passed.
pub fn went_live(estate: &Path, src: &Path, sha: &str) -> PathBuf {
    let root = estate.join(Path::new(fleetd_release::release_follower::ESTATE_ROOT_DEFAULT).file_name().unwrap());
    let rel = root.join("releases").join(sha);
    std::fs::create_dir_all(&rel).unwrap();
    std::fs::write(rel.join("artifact-manifest.json"), json!({"sha": sha, "home_repo": src.display().to_string()}).to_string()).unwrap();
    let live = root.join("live");
    for (link, to) in [(live.clone(), rel.clone()), (estate.join("front"), live.clone()), (estate.join("current"), live)] {
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(to, link).unwrap();
    }
    let path = root.join("follow-state.json");
    let mut state: Value = std::fs::read(&path).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_else(|| json!({"watch_ends": []}));
    state["watch_ends"].as_array_mut().unwrap().push(json!({"sha": sha, "armed_at": 1, "ended_at": 2, "outcome": "passed"}));
    std::fs::write(path, state.to_string()).unwrap();
    rel
}
