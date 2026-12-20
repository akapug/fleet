//! Every dated row is compared with what really happened. A close (`fab task close`, `observed --close`) or a
//! landing (`landstamp::stamp_landed`) stamps `due_truth` on the record: `given` the due epoch the row carried,
//! `taken_s` created→stamp, and `verdict` — `early` under half the given window, `kept` on or before the date,
//! `late` past it. A LATE close must name one `--cause` of [`CAUSES`] or it is refused: the short list is the
//! criterion's own (waited for a person, a machine, the land line, a red, never started, wrong guess). And
//! `fab task add` offers the median of the owner's last closed rows as the date ([`offer`]).

use crate::record::{f, s, Row};
use serde_json::{json, Map, Value};

/// The short list a late close's `--cause` is one of, hyphenated as the criterion words them.
pub const CAUSES: [&str; 6] = [
    "waited-for-a-person",
    "waited-for-a-machine",
    "land-line",
    "a-red",
    "never-started",
    "wrong-guess",
];

/// Whether `cause` is one of [`CAUSES`].
pub fn cause_ok(cause: &str) -> bool {
    CAUSES.contains(&cause)
}

/// `early` under half the given window, `kept` on or before the date, `late` past it.
pub fn verdict(created: f64, due: f64, at: f64) -> &'static str {
    let span = due - created;
    if span > 0.0 && at < created + span / 2.0 {
        return "early";
    }
    if at <= due {
        "kept"
    } else {
        "late"
    }
}

/// The `due_truth` object a row carries once it closes or lands: `given` the due epoch, `taken_s` created→stamp,
/// `verdict`, and `cause` only on a late close that named a valid one. None when the row was given no date.
pub fn of(row: &Row, at: f64, cause: Option<&str>) -> Option<Value> {
    let due = f(row, "due").filter(|d| d.is_finite())?;
    let created = f(row, "created").filter(|c| c.is_finite()).unwrap_or(at);
    let verdict = verdict(created, due, at);
    let mut truth = Map::new();
    truth.insert("given".into(), json!(due));
    truth.insert("taken_s".into(), json!((at - created).max(0.0)));
    truth.insert("verdict".into(), json!(verdict));
    if verdict == "late" {
        if let Some(cause) = cause.filter(|c| cause_ok(c)) {
            truth.insert("cause".into(), json!(cause));
        }
    }
    Some(Value::Object(truth))
}

/// Whether closing `row` at `at` lands late with no cause named: the close is refused until `--cause` says why.
pub fn owes_cause(row: &Row, at: f64) -> bool {
    let Some(due) = f(row, "due").filter(|d| d.is_finite()) else { return false };
    let created = f(row, "created").filter(|c| c.is_finite()).unwrap_or(at);
    verdict(created, due, at) == "late"
}

/// The seconds a closed row took: its stamped `due_truth.taken_s` when present, else `closed.at` − `created`.
/// None when the row carries no readable taken span.
pub fn taken_s(row: &Row) -> Option<f64> {
    if let Some(t) = row
        .get("due_truth")
        .and_then(|d| d.get("taken_s"))
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t >= 0.0)
    {
        return Some(t);
    }
    let at = row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64)?;
    let taken = at - f(row, "created")?;
    (taken.is_finite() && taken >= 0.0).then_some(taken)
}

/// The instant a closed row closed (`closed.at`), for ordering "last" rows; None when it never closed.
pub fn closed_at(row: &Row) -> Option<f64> {
    row.get("closed").and_then(|c| c.get("at")).and_then(Value::as_f64)
}

/// The median of `xs` (the mean of the two middles on an even count); None on an empty slice.
pub fn median(xs: &mut [f64]) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = xs.len();
    Some(if n % 2 == 1 { xs[n / 2] } else { (xs[n / 2 - 1] + xs[n / 2]) / 2.0 })
}

/// A taken span as the `--due` word that lands near it: `Nd`/`Nh`/`Nm`, at least a minute out. Rounds to the
/// nearest of the largest unit (the keepers truncate: an offer of `1h` for a 1.5h median would land the next
/// date early), then hands the whole unit to [`fleetd_infra::time::ago_words`] for the word.
pub fn dur_word(seconds: f64) -> String {
    let s = seconds.max(60.0);
    let rounded = if s >= 86_400.0 {
        (s / 86_400.0).round() * 86_400.0
    } else if s >= 3_600.0 {
        (s / 3_600.0).round() * 3_600.0
    } else {
        (s / 60.0).round() * 60.0
    };
    fleetd_infra::time::ago_words(rounded)
}

pub fn offer<'a>(rows: impl Iterator<Item = &'a Row>, owner: &str, last: usize) -> Option<(usize, f64)> {
    if owner.is_empty() || owner.eq_ignore_ascii_case("unowned") {
        return None;
    }
    let mut taken: Vec<(f64, f64)> = rows
        .filter(|r| s(r, "kind") == "task" && crate::record::closed(r) && s(r, "owner").eq_ignore_ascii_case(owner))
        .filter_map(|r| Some((closed_at(r)?, taken_s(r)?)))
        .collect();
    taken.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    taken.truncate(last);
    let n = taken.len();
    if n == 0 {
        return None;
    }
    let mut xs: Vec<f64> = taken.into_iter().map(|(_, t)| t).collect();
    median(&mut xs).map(|m| (n, m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn row(fields: &[(&str, Value)]) -> Row {
        let mut r = Map::new();
        for (k, v) in fields {
            r.insert((*k).to_owned(), v.clone());
        }
        r
    }

    #[test]
    fn verdict_reads_early_kept_late_against_the_given_window() {
        // given 10h of window (created 0, due 36000), closed at 1h: under half -> early.
        assert_eq!(verdict(0.0, 36_000.0, 3_600.0), "early");
        // closed at 8h: past half, before due -> kept.
        assert_eq!(verdict(0.0, 36_000.0, 28_800.0), "kept");
        // closed at the due instant -> kept; past it -> late.
        assert_eq!(verdict(0.0, 36_000.0, 36_000.0), "kept");
        assert_eq!(verdict(0.0, 36_000.0, 36_001.0), "late");
        // No usable window (due at or before created): on/before due kept, past it late.
        assert_eq!(verdict(100.0, 50.0, 50.0), "kept");
        assert_eq!(verdict(100.0, 50.0, 60.0), "late");
    }

    #[test]
    fn of_stamps_given_taken_verdict_and_only_a_late_cause() {
        let r = row(&[
            ("kind", json!("task")),
            ("created", json!(1_000.0)),
            ("due", json!(5_000.0)),
        ]);
        // at 4_000: past the window's midpoint (3_000), on/before the due -> kept.
        let kept = of(&r, 4_000.0, Some("wrong-guess")).unwrap();
        assert_eq!(kept["given"], json!(5_000.0));
        assert_eq!(kept["taken_s"], json!(3_000.0));
        assert_eq!(kept["verdict"], json!("kept"));
        assert!(kept.get("cause").is_none(), "a kept row carries no cause");
        let late = of(&r, 9_000.0, Some("land-line")).unwrap();
        assert_eq!(late["verdict"], json!("late"));
        assert_eq!(late["cause"], json!("land-line"));
        // A late close with no (or a bad) cause still stamps verdict, cause absent.
        let bare = of(&r, 9_000.0, None).unwrap();
        assert_eq!(bare["verdict"], json!("late"));
        assert!(bare.get("cause").is_none());
        let bad = of(&r, 9_000.0, Some("because")).unwrap();
        assert!(bad.get("cause").is_none());
        // No date given: nothing to compare.
        let undated = row(&[("kind", json!("task")), ("created", json!(1_000.0))]);
        assert!(of(&undated, 2_000.0, None).is_none());
    }

    #[test]
    fn owes_cause_only_when_the_close_lands_late() {
        let r = row(&[("created", json!(1_000.0)), ("due", json!(5_000.0))]);
        assert!(!owes_cause(&r, 4_000.0));
        assert!(owes_cause(&r, 6_000.0));
        let undated = row(&[("created", json!(1_000.0))]);
        assert!(!owes_cause(&undated, 9_999.0));
    }

    #[test]
    fn taken_s_prefers_the_stamp_and_falls_back_to_closed_at_minus_created() {
        let stamped = row(&[
            ("created", json!(100.0)),
            ("due_truth", json!({"taken_s": 42.0})),
        ]);
        assert_eq!(taken_s(&stamped), Some(42.0));
        let closed = row(&[
            ("created", json!(100.0)),
            ("closed", json!({"at": 700.0})),
        ]);
        assert_eq!(taken_s(&closed), Some(600.0));
        assert_eq!(taken_s(&row(&[("created", json!(100.0))])), None);
    }

    #[test]
    fn offer_is_the_median_of_the_owners_last_closed_rows() {
        let closed = |id: &str, owner: &str, at: f64, created: f64| {
            row(&[
                ("id", json!(id)),
                ("kind", json!("task")),
                ("owner", json!(owner)),
                ("state", json!("done")),
                ("created", json!(created)),
                ("closed", json!({"at": at})),
            ])
        };
        let rows = [
            closed("task/1", "seat-a", 1_000.0, 0.0),   // took 1000
            closed("task/2", "seat-a", 2_000.0, 500.0), // took 1500
            closed("task/3", "seat-a", 3_000.0, 1_000.0), // took 2000
            closed("task/4", "seat-b", 4_000.0, 0.0),   // another owner: never counts
            row(&[("id", json!("task/5")), ("kind", json!("task")), ("owner", json!("seat-a")), ("state", json!("open"))]),
        ];
        let (n, median) = offer(rows.iter().collect::<Vec<_>>().into_iter(), "seat-a", 10).unwrap();
        assert_eq!((n, median), (3, 1_500.0));
        // seat-b closed exactly one row: the offer is its own taken span.
        assert_eq!(offer(rows.iter().collect::<Vec<_>>().into_iter(), "seat-b", 10), Some((1, 4_000.0)));
        assert!(offer(Vec::<&Row>::new().into_iter(), "seat-a", 10).is_none());
        assert!(offer(Vec::<&Row>::new().into_iter(), "unowned", 10).is_none());
    }

    #[test]
    fn dur_word_lands_a_taken_span_as_a_due_word() {
        assert_eq!(dur_word(3_600.0), "1h");
        assert_eq!(dur_word(90_000.0), "1d");
        assert_eq!(dur_word(30.0), "1m");
    }
}
