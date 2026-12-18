
use super::*;

const NOW: f64 = 1_797_545_600.0;
const DAY_FILE: &str = "proxy-usage-2026-12-17.jsonl";

fn root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("drift-{tag}-{}-{}", std::process::id(), NOW as i64));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".state")).unwrap();
    std::fs::create_dir_all(root.join("seats")).unwrap();
    // A baseline that ends where the hour's window begins, inside the same day.
    std::fs::write(root.join("settings.json"), json!({"proxydrift.baseline_s": 20000}).to_string()).unwrap();
    root
}

/// `calls` request rows of `seat` spread over [from, to): `own429` of them our own 429, each with 1000 input tokens of which
/// `cached` were read from cache.
fn rows(root: &Path, seat: &str, from: f64, to: f64, calls: usize, own429: usize, cached: u64) {
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(root.join(DAY_FILE)).unwrap();
    for i in 0..calls {
        let at = from + (to - from) * i as f64 / calls as f64;
        let failed = i < own429;
        let row = json!({"kind": "request", "v": 1, "at": at, "seat": seat, "provider": "prov", "model": "mod", "failed": failed,
                         "fail": {"status_code": if failed { 429 } else { 200 }, "body": "rate limit reached"}, "latency_ms": 900,
                         "token_breakdown": {"input": {"total_tokens": 1000, "cache_read_tokens": cached}}});
        writeln!(f, "{row}").unwrap();
    }
}

fn pass(root: &Path, posts: &Arc<Mutex<Vec<String>>>) -> Pass {
    let posts = Arc::clone(posts);
    let post: crate::NoticePost = Arc::new(move |_room: &str, text: &str, _key: &str| {
        posts.lock().unwrap().push(text.to_owned());
        Ok(())
    });
    Pass::new(root, None).with_notice_doors(None, Some(post))
}

fn drift(root: &Path) -> Value {
    let doc: Value = serde_json::from_slice(&std::fs::read(root.join(STATE_REL)).unwrap()).unwrap();
    doc["proxy_drift"].clone()
}

/// Falsifier 1's writer half: a record that carries an old drift sample gets a sample of this run's own, never the old one.
#[test]
fn a_fresh_record_never_carries_an_old_drift_sample() {
    let root = root("carried");
    std::fs::write(root.join(STATE_REL), json!({"ts": NOW - 60.0, "proxy_drift": {"ts": 1_796_622_791.0, "alarms": {}, "seats": {"old": {}}}}).to_string()).unwrap();
    let posts = Arc::new(Mutex::new(Vec::new()));
    pass(&root, &posts).run_pass(false, NOW).unwrap();
    let got = drift(&root);
    assert_eq!(got["ts"], json!(NOW), "the pass carried the drift sample it did not judge: {got}");
    let doc: Value = serde_json::from_slice(&std::fs::read(root.join(STATE_REL)).unwrap()).unwrap();
    assert!(!doc["carried"].as_array().unwrap().contains(&json!("proxy_drift")), "{doc}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Falsifier 2: an own-429 crossing over the seat's baseline and the steady ceiling, and a cache drop with enough input,
/// each move the inner timestamp and post exactly one row, and the next run posts none while the alarm stays on.
#[test]
fn a_real_crossing_stamps_a_new_sample_and_posts_exactly_once() {
    let root = root("crossing");
    rows(&root, "seat-m", NOW - 23_000.0, NOW - 4_000.0, 300, 3, 900);
    rows(&root, "seat-m", NOW - 3_500.0, NOW - 1_000.0, 250, 0, 900);
    let posts = Arc::new(Mutex::new(Vec::new()));
    let mut p = pass(&root, &posts);
    p.run_pass(false, NOW).unwrap();
    let first = drift(&root);
    assert_eq!((first["ts"].clone(), first["alarms"].clone()), (json!(NOW), json!({})), "{first}");
    assert!(posts.lock().unwrap().is_empty());

    rows(&root, "seat-m", NOW - 900.0, NOW + 500.0, 100, 60, 900);
    let later = NOW + 600.0;
    p.run_pass(false, later).unwrap();
    let second = drift(&root);
    assert_eq!(second["ts"], json!(later), "{second}");
    assert_eq!(second["alarms"]["seat-m|429"]["why"], json!(["rising", "ceiling"]), "{second}");
    assert_eq!(second["alarms"]["seat-m|429"]["posted"], true, "{second}");
    {
        let got = posts.lock().unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].starts_with("[ACT] PROXY-429 seat-m: steady high (ceiling) and rising vs baseline: "), "{got:?}");
    }
    p.run_pass(false, later + 600.0).unwrap();
    assert_eq!(posts.lock().unwrap().len(), 1, "an alarm that stays on posts no second row");

    rows(&root, "seat-c", NOW - 23_000.0, NOW - 4_000.0, 300, 0, 900);
    rows(&root, "seat-c", later + 600.0, later + 1_100.0, 250, 0, 100);
    p.run_pass(false, later + 1_200.0).unwrap();
    let got = posts.lock().unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[1].starts_with("[ACT] PROXY-CACHE seat-c: cache hit 10.0% over 250 calls with input"), "{got:?}");
    drop(got);
    let _ = std::fs::remove_dir_all(&root);
}

/// Falsifier 3: no proxy request in the window is a sample that judged no seat, never one that says every seat is healthy.
#[test]
fn no_data_reads_as_no_data() {
    let root = root("nodata");
    let posts = Arc::new(Mutex::new(Vec::new()));
    pass(&root, &posts).run_pass(false, NOW).unwrap();
    let got = drift(&root);
    assert_eq!((got["ts"].clone(), got["seats"].clone(), got["alarms"].clone()), (json!(NOW), json!({}), json!({})), "{got}");
    let _ = std::fs::remove_dir_all(&root);
}
