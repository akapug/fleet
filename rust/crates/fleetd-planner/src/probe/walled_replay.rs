
use super::*;
use crate::capacity::Limit::Lanes;
use crate::Caller;

const RECORD: &str = include_str!("walled-replay.jsonl");
/// The same login's other agent: walled by the same meter, with no helper of its own.
const OTHER: &str = "other-seat";
const PANE: &str = "Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model.";

struct Home {
    root: std::path::PathBuf,
}

impl Home {
    fn new(label: &str, words: &[&str]) -> Home {
        let root = std::env::temp_dir().join(format!("probe-walled-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join("settings.json"), json!({"subagent_cap.by_family": words, "clock.zone": "UTC"}).to_string()).unwrap();
        Home { root }
    }

    /// One minute of the lane ledger: (seat, helpers) rows.
    fn sample(&self, at: f64, seats: &[(&str, u64)]) {
        use std::io::Write;
        let rows: Vec<Value> = seats.iter().map(|(seat, n)| json!([seat, "p", "devin", n, 5, format!("turn 0 + {n} subagents"), 5])).collect();
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.root.join(".state/lane-capacity.jsonl")).unwrap(); // fail-open-allow: the fixture appends its own ledger, and unwraps
        writeln!(f, "{}", json!({"at": at, "seats": rows})).unwrap();
    }

    /// The wall door's record: each seat's newest wall.
    fn walls(&self, seats: &[&str], since: f64, until: f64, reading: &str) {
        let entry = json!({"since": since, "until": until, "source": "its pane", "reading": reading, "watch_only": true});
        let doc: serde_json::Map<String, Value> = seats.iter().map(|s| ((*s).to_owned(), entry.clone())).collect();
        std::fs::write(self.root.join(".state/wall-door.json"), Value::Object(doc).to_string()).unwrap();
    }

    fn probe(&self, at: f64) {
        let sources = crate::board::Sources::default();
        let caller = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
        let got = probe(&Verb { state_root: &self.root, caller, stdin: None, now: at, sources: &sources, deadline: None }, false);
        assert_eq!(got["errors"], json!([]), "{got}");
    }

    fn width(&self, seat: &str, at: f64) -> crate::capacity::Limit {
        crate::capacity::Inputs::load(&self.root, at).door(seat).unwrap().cap
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// danger: reached-people: an agent is walled more than half of every hour until a person notices and writes its width by hand.
#[test]
fn an_hourly_wall_takes_one_helper_place_and_a_day_without_one_gives_it_back() {
    let mut lines = RECORD.lines();
    let head: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let changes: Vec<(i64, Option<u64>)> = serde_json::from_str(lines.next().unwrap()).unwrap();
    let (seat, start, minutes) = (head["seat"].as_str().unwrap(), head["start"].as_f64().unwrap(), head["minutes"].as_i64().unwrap());
    let width = head["width"].as_u64().unwrap();
    let walls: Vec<(f64, f64)> = serde_json::from_value(head["walls"].clone()).unwrap();
    let home = Home::new("two-days", &[&format!("{seat}={width}"), &format!("{OTHER}={width}")]);
    let (mut helpers, mut next) = (None, 0);
    let mut seen: Vec<(f64, crate::capacity::Limit)> = Vec::new();
    for minute in 0..=minutes {
        let at = start + minute as f64 * 60.0;
        while changes.get(next).is_some_and(|c| c.0 <= minute) {
            helpers = changes[next].1;
            next += 1;
        }
        if let Some(n) = helpers {
            home.sample(at, &[(seat, n), (OTHER, 0)]);
        }
        if let Some((since, until)) = walls.iter().rev().find(|w| w.0 <= at) {
            home.walls(&[seat, OTHER], *since, *until, PANE);
        }
        if minute % 5 == 0 {
            home.probe(at);
            seen.push((at, home.width(seat, at)));
            assert_eq!(home.width(OTHER, at), Lanes(width), "an agent with no helper is not lowered by the account's wall");
        }
    }
    let first = walls[0].0;
    for (at, got) in &seen {
        let want = if *at < first { Lanes(width) } else { Lanes(width - 1) };
        assert_eq!(*got, want, "at {at}, first wall {first}");
    }
    // A day without a wall, counted from the last one, gives the place back; the word was never edited.
    let last = walls[walls.len() - 1].0;
    home.probe(last + 86_000.0);
    assert_eq!(home.width(seat, last + 86_000.0), Lanes(width - 1));
    // A wall of another kind since then postpones nothing.
    home.walls(&[seat], last + 86_100.0, last + 200_000.0, PANE);
    home.probe(last + 86_700.0);
    assert_eq!(home.width(seat, last + 86_700.0), Lanes(width));
    let inputs = crate::capacity::Inputs::load(&home.root, last + 86_700.0);
    assert!(inputs.ceilings.is_empty(), "{:?}", inputs.ceilings);
    assert_eq!(inputs.words.get(seat).and_then(|w| w.standing()), Some(width as i64));
}

#[test]
fn walls_one_an_hour_step_down_to_one_place_and_no_further() {
    let home = Home::new("floor", &["seat-a=3"]);
    let start = 1_798_531_200.0;
    let mut got = Vec::new();
    // It runs what its width then allows: three, then two, and two once more although its width is one by then.
    for (hour, ran) in [3, 2, 2, 2].into_iter().enumerate() {
        let since = start + hour as f64 * 3700.0 + 1800.0;
        for m in 0..30 {
            home.sample(since - 1800.0 + m as f64 * 60.0, &[("seat-a", ran)]);
        }
        home.walls(&["seat-a"], since, since + 600.0, PANE);
        home.probe(since + 60.0);
        got.push(home.width("seat-a", since + 60.0));
    }
    assert_eq!(got, [Lanes(2), Lanes(1), Lanes(1), Lanes(1)]);
    // A late first look: the hour between two steps runs from the write, not from the wall.
    let late = Home::new("late", &["seat-a=3"]);
    for m in 0..=120 {
        late.sample(start + f64::from(m) * 60.0, &[("seat-a", if m <= 60 { 3 } else { 2 })]);
    }
    for (since, seen) in [(start + 3600.0, start + 3900.0), (start + 7200.0, start + 7200.0)] {
        late.walls(&["seat-a"], since, since + 600.0, PANE);
        late.probe(seen);
        assert_eq!(late.width("seat-a", seen), Lanes(2), "seen at {seen}");
    }
}

#[test]
fn a_long_wall_an_unread_record_and_a_word_with_an_end_move_nothing() {
    let start = 1_798_531_200.0;
    let ran = |home: &Home| {
        for m in 0..60 {
            home.sample(start + m as f64 * 60.0, &[("seat-a", 3)]);
        }
    };
    let since = start + 3600.0;
    // A week's wall is no verdict on a width.
    let weekly = Home::new("weekly", &["seat-a=3"]);
    ran(&weekly);
    weekly.walls(&["seat-a"], since, since + 90_000.0, PANE);
    weekly.probe(since + 60.0);
    assert_eq!(weekly.width("seat-a", since + 60.0), Lanes(3));
    // A person's word with an end stands.
    let dated = Home::new("dated", &["seat-a=3:valid_until=2027-01-07"]);
    ran(&dated);
    dated.walls(&["seat-a"], since, since + 600.0, PANE);
    dated.probe(since + 60.0);
    assert_eq!(dated.width("seat-a", since + 60.0), Lanes(3));
    // A record that does not read neither lowers nor gives back.
    let torn = Home::new("torn", &["seat-a=3"]);
    ran(&torn);
    torn.walls(&["seat-a"], since, since + 600.0, PANE);
    torn.probe(since + 60.0);
    assert_eq!(torn.width("seat-a", since + 60.0), Lanes(2));
    std::fs::write(torn.root.join(".state/wall-door.json"), "{").unwrap();
    torn.probe(since + 3700.0);
    assert_eq!(torn.width("seat-a", since + 3700.0), Lanes(2));
    torn.probe(since + 86_500.0);
    assert_eq!(torn.width("seat-a", since + 86_500.0), Lanes(2));
}
