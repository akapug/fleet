use super::*;
use crate::land::{lander::Lander, ports::Filing};
use std::{fs, sync::Arc};

struct Book(Vec<Value>);
impl TaskDoor for Book {
    fn land_reviews(&self, _: &HashSet<&str>) -> Result<Vec<Value>, String> {
        Ok(self.0.clone())
    }
    fn state(&self, _: &str) -> Option<String> {
        None
    }
    fn report(&self, _: &Filing) -> Result<String, String> {
        Err("fixture".into())
    }
    fn observed(&self, _: &str, _: &str, _: bool, _: Option<&Path>) -> Result<(), String> {
        Ok(())
    }
}

fn published(tag: &str, log: &str, reviews: Vec<Value>, at: &str) -> Value {
    let dir = std::env::temp_dir().join(format!("meter-review-{tag}-{}", std::process::id()));
    let root = dir.join("main");
    let fleet = dir.join("fleet");
    let fab = dir.join("fab");
    let runs = dir.join("land_runs.jsonl");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&root).unwrap();
    fs::create_dir_all(fleet.join("_global")).unwrap();
    fs::create_dir_all(fab.join("_global")).unwrap();
    fs::write(&runs, log).unwrap();
    fs::write(
        fleet.join("_global/settings.json"),
        json!({
            (super::super::DRIVER_LOG_KEY): runs, (super::super::FOLLOW_REPO_KEY): root,
            (super::super::FOLLOW_ROOT_KEY): dir,
        })
        .to_string(),
    )
    .unwrap();
    fs::write(fab.join("_global/settings.json"), r#"{"land.read.deadline_s":60}"#).unwrap();
    let mut book = Book(reviews);
    for r in &mut book.0 {
        if r["repo_root"] == "fixture" {
            r["repo_root"] = json!(root);
        }
    }
    let lander = Lander::new(&fleet, &fab).with_tasks(Arc::new(book));
    let report = lander.meter_pass_clock(&root, Stamp::parse_rfc3339(at).unwrap().as_unix_f64(), None);
    let kept = lander.kept_report(&root).1.unwrap().unwrap();
    fs::remove_dir_all(dir).unwrap();
    let result = &kept["report"]["windows"]["24h"]["reviews"];
    assert_eq!(result, &report["windows"]["24h"]["reviews"]);
    assert_eq!(result["deadline_s"], 60, "{result}");
    result.clone()
}

#[test]
fn published_attempts_split_first_red_from_retry_and_shared_main() {
    let tip = |n: u8| format!("{n:040x}");
    let mut log = String::new();
    let mut book = Vec::new();
    for (n, ticket, outcome, time) in [
        (1, "a", "red", "00:01:00"),
        (1, "b", "pushed", "00:02:00"),
        (2, "c", "pushed", "00:02:00"),
        (3, "d", "red", "00:01:00"),
        (4, "e", "pushed", "00:03:40"),
        (5, "f", "pushed", "00:01:00"),
        (6, "g", "pushed", "00:01:00"),
        (3, "h", "red", "00:02:00"),
    ] {
        let run = json!({"ts": format!("2026-12-18T{time}Z"), "tip":tip(n), "ticket":ticket, "outcome":outcome,
            "seat":"author", "pushed":{"sha":tip(9)}, "base":tip(8), "detail":tip(9)});
        log.push_str(&format!("{run}\n"));
    }
    let review = |n, ticket: &str, time: &str| {
        json!({"kind":"review", "tip":tip(n), "reviewed_tip":tip(n),
        "land_ticket":ticket, "sender":"author", "recipient":"reader", "verdict_sender":"reader", "author_family":"a", "reviewer_family":"b",
        "status":"verdict", "polarity":"fix", "repo_root":"fixture", "ts":"2026-12-18T00:00:00Z",
        "verdict_ts":format!("2026-12-18T{time}Z")})
    };
    book.push(review(1, "a", "00:00:59"));
    book.push(review(1, "b", "00:03:00")); // inclusive deadline
    book.push(review(3, "d", "00:01:00")); // not strictly before
    book.push(review(9, "c", "00:02:01")); // main, not tip
    book.push(review(2, "wrong", "00:02:01"));
    book.push(review(6, "g", "00:02:01")); // late
    let mut incomplete = review(5, "f", "00:00:59");
    incomplete["author_family"] = Value::Null;
    book.push(incomplete);
    for (k, v) in [
        ("superseded_by", json!("other")),
        ("retracted", json!(true)),
        ("cancelled_after_read", json!(true)),
        ("status", json!("cancelled")),
        ("reviewed_tip", json!(tip(9))),
        ("sender", json!("other")),
        ("repo_root", json!("/other")),
        ("reviewer_family", json!("a")),
    ] {
        let mut row = review(2, "c", "00:02:01");
        row[k] = v;
        book.push(row);
    }
    let got = published("split", &log, book, "2026-12-18T00:04:00Z");
    assert_eq!(
        got["pushed"],
        json!({"tips":5,"read_by_deadline":1,"pending":1,"missing":2,"unknown":1})
    );
    assert_eq!(
        got["first_attempt"],
        json!({"tips":6,"read_before":{"tips":1,"red":1},
        "not_read_before":{"tips":4,"red":1},"unknown":{"tips":1,"red":0}})
    );
}

#[test]
fn unknown_labels_are_not_evidence_of_a_mismatched_or_same_family_read() {
    let tip = "a".repeat(40);
    let log = json!({"ts":"2026-12-18T00:01:00Z", "tip":tip, "ticket":"t", "outcome":"pushed", "seat":"author"});
    for (tag, sender, author, reviewer, unknown) in [
        ("placeholders", "author", "unknown", "UNKNOWN", 1),
        ("no-sender", "unknown", "a", "b", 1),
        ("reader-placeholder", "author", "a", "reader", 1),
        ("author-placeholder", "author", "AUTHOR", "b", 1),
        ("apparent-match", "author", "reader", "reader", 1),
        ("same-family", "author", "a", "A", 0),
        ("wrong-sender", "other", "unknown", "unknown", 0),
    ] {
        let row = json!({"kind":"review", "tip":tip, "reviewed_tip":tip, "land_ticket":"t", "repo_root":"fixture",
            "sender":sender, "recipient":"reader", "verdict_sender":"reader", "author_family":author,
            "reviewer_family":reviewer, "status":"verdict", "polarity":"concur",
            "ts":"2026-12-18T00:00:00Z", "verdict_ts":"2026-12-18T00:00:59Z"});
        let got = published(tag, &format!("{log}\n"), vec![row], "2026-12-18T00:04:00Z");
        assert_eq!(got["pushed"]["tips"], 1, "{tag}: {got}");
        assert_eq!(got["first_attempt"]["tips"], 1, "{tag}: {got}");
        assert_eq!(got["pushed"]["unknown"], unknown, "{tag}: {got}");
        assert_eq!(got["pushed"]["missing"], 1 - unknown, "{tag}: {got}");
        assert_eq!(got["first_attempt"]["unknown"]["tips"], unknown, "{tag}: {got}");
        assert_eq!(
            got["first_attempt"]["not_read_before"]["tips"],
            1 - unknown,
            "{tag}: {got}"
        );
    }
}

#[test]
#[ignore = "set LAND_REVIEW_CONTROLS to the sanitized driver directory on the Fab node"]
fn replay_review_controls() {
    let controls = std::path::PathBuf::from(std::env::var_os("LAND_REVIEW_CONTROLS").expect("driver directory"));
    for (tag, rows, tips, pushes, heads, red) in [("baseline", 537, 523, 243, 63, 190), ("edge", 16, 13, 11, 2, 3)] {
        let log = fs::read_to_string(controls.join(tag).join("land_runs.jsonl")).unwrap();
        assert_eq!(log.lines().count(), rows);
        let got = published(tag, &log, vec![], "2026-12-18T22:50:00Z");
        println!("{tag}: {got}");
        assert_eq!(got["unplaced_driver_rows"], 0);
        assert_eq!(got["pushed"]["tips"], pushes);
        assert_eq!(got["first_attempt"]["tips"], tips);
        assert_eq!(got["first_attempt"]["not_read_before"]["red"], red);
        // Synthetic pre-verdict reads of these same tickets are the positive control,
        // not historical coverage. Keep main moves and distinct tips separate.
        let mut driver = Driver::default();
        let mut reads = Vec::new();
        for line in log.lines() {
            driver.append(line);
            let row: Value = serde_json::from_str(line).unwrap();
            let at = Stamp::parse_rfc3339(text(&row, "ts")).unwrap();
            let before = Stamp::from_unix_parts(at.as_unix_f64() as i64 - 1, 0).unwrap().format_utc_seconds();
            reads.push(json!({"kind":"review", "tip":row["tip"], "reviewed_tip":row["tip"],
                "land_ticket":row["ticket"], "sender":row["seat"], "recipient":"reader", "verdict_sender":"reader",
                "author_family":"a", "reviewer_family":"b", "status":"verdict", "polarity":"concur",
                "repo_root":"fixture", "ts":before, "verdict_ts":before}));
        }
        assert_eq!(driver.pushes.len(), pushes);
        assert_eq!(driver.pushes.values().map(|p| &p.main).collect::<HashSet<_>>().len(), heads);
        let positive = published(&format!("{tag}-positive"), &log, reads, "2026-12-18T22:50:00Z");
        println!("{tag} synthetic: {positive}");
        assert_eq!(positive["pushed"]["read_by_deadline"], pushes);
        assert_eq!(positive["first_attempt"]["read_before"], json!({"tips":tips, "red":red}));
    }
}

#[test]
fn sliding_floor_preserves_first_and_unavailable_book_is_not_a_miss() {
    let mut driver = Driver::default();
    for (ticket, outcome, ts) in [
        ("push", "pushed", "2026-12-18T12:00:00Z"),
        ("first", "red", "2026-12-18T11:00:00Z"),
        ("duplicate", "pushed", "2026-12-18T12:01:00Z"),
    ] {
        driver.append(&json!({"ts":ts,"outcome":outcome,"ticket":ticket,"tip":"a".repeat(40),"seat":"author"}).to_string());
    }
    let floor = Stamp::parse_rfc3339("2026-12-18T11:59:00Z").unwrap().as_unix_f64();
    let got = Evidence::join(driver.attempts(floor), Path::new("/main"), None).summary(floor, floor + 600.0, 60);
    assert_eq!(got["first_attempt"]["tips"], 0);
    assert_eq!(got["pushed"]["tips"], 1);
    assert_eq!(got["pushed"]["unknown"], 1);
}
