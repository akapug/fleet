//! The refusal step replayed on one proxy seat's recorded answers (refusal-replay.jsonl): over about four hours its
//! vendor refused 54 of its 5266 requests for its per-minute input-token rate, in bursts of one to three a minute, while
//! the seat stayed at the 5 lanes a person had just given it. The proxy-usage ledger counted every refusal, and no width
//! decision read it.
//!
//! Replayed at the probe's own cadence (capacity.probe_interval_s), the shipped refusal rule must take the seat one
//! capacity.refusal_step_lanes below its width once the refusals of the last capacity.refusal_window_min reach the
//! rule's count, hold it there while they continue (one step, never a ratchet), and let go once the window runs quiet.
//! The person's word is never edited.

use super::*;
use crate::Caller;

const RECORD: &str = include_str!("refusal-replay.jsonl");
const SEAT: &str = "seat-a";
/// The vendor's own words for the refusal, without its organisation id.
const REFUSED: &str = r#"{"error":{"message":"Input tokens per minute limit exceeded for model 'm'","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#;

fn scratch(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("probe-refusal-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The recorded minutes as proxy-usage rows, oldest first: each minute's refusals first, then its answered requests.
fn ledger(start: f64) -> String {
    let mut out = String::new();
    for line in RECORD.lines().skip(1) {
        let row: Value = serde_json::from_str(line).unwrap();
        let (m, requests, refusals) = (row["m"].as_f64().unwrap(), row["requests"].as_u64().unwrap(), row["refusals"].as_u64().unwrap());
        for i in 0..requests {
            let at = start + m * 60.0 + i as f64 * 60.0 / requests as f64;
            let fail = if i < refusals { json!({"status_code": 429, "body": REFUSED}) } else { json!({"status_code": 200}) };
            out.push_str(&json!({"kind": "request", "seat": SEAT, "at": at, "fail": fail}).to_string());
            out.push('\n');
        }
    }
    out
}

#[test]
fn a_seat_refused_for_its_rate_steps_down_once_and_comes_back_after_the_quiet_window() {
    let header: Value = serde_json::from_str(RECORD.lines().next().unwrap()).unwrap();
    let (start, minutes, width) = (header["start"].as_f64().unwrap(), header["minutes"].as_f64().unwrap(), header["width"].as_i64().unwrap());
    let root = scratch("replay");
    std::fs::write(root.join(crate::proxy429::LEDGER), ledger(start)).unwrap();
    std::fs::write(root.join("settings.json"), json!({
        "subagent_cap.by_family": [format!("{SEAT}={width}")],
        "clock.zone": "UTC",
    }).to_string()).unwrap();
    let rule = Settings::load(&root).unwrap().words("capacity.rules").into_iter().find(|w| w.contains("source=proxy"));
    let sources = crate::board::Sources::default();
    let every = Settings::load(&root).unwrap().number("capacity.probe_interval_s").unwrap_or(300.0);
    // (minute, lanes at the door after that pass)
    let mut seen: Vec<(i64, i64)> = Vec::new();
    let mut at = start;
    while at <= start + minutes * 60.0 {
        let caller = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
        let got = probe(&Verb { state_root: &root, caller, stdin: None, now: at, sources: &sources, deadline: None }, false, &crate::burnreset::Doors::default());
        assert_eq!(got["errors"], json!([]), "{got}");
        let lanes = match crate::capacity::Inputs::load(&root, at).door(SEAT).unwrap().cap {
            crate::capacity::Limit::Lanes(n) => n as i64,
            other => panic!("the door reads {other:?} at minute {}", ((at - start) / 60.0) as i64),
        };
        seen.push((((at - start) / 60.0) as i64, lanes));
        at += every;
    }
    let moves: Vec<(i64, i64, i64)> = seen.windows(2).filter(|w| w[0].1 != w[1].1).map(|w| (w[1].0, w[0].1, w[1].1)).collect();
    let said = format!("the shipped refusal rule {rule:?}; lanes by minute {seen:?}");
    assert!(rule.is_some(), "no shipped capacity rule reads the proxy's refusals: {said}");
    assert_eq!(moves.len(), 2, "one step down and one back, got {moves:?}: {said}");
    assert_eq!((moves[0].1, moves[0].2), (width, width - 1), "the first move is one step down: {said}");
    assert_eq!((moves[1].1, moves[1].2), (width - 1, width), "the second move is back to the person's width: {said}");
    assert!(seen.iter().all(|(_, l)| *l >= width - 1), "repeated refusals never ratchet past one step: {said}");
    assert_eq!(seen.last().map(|x| x.1), Some(width), "quiet at the end, the width is the person's again: {said}");
    let words = crate::capacity::Inputs::load(&root, at).words;
    assert_eq!(words.get(SEAT).and_then(|w| w.standing()), Some(width), "the person's word is never edited");
    eprintln!("replayed {} passes: moves {moves:?}", seen.len());
    let _ = std::fs::remove_dir_all(&root);
}
