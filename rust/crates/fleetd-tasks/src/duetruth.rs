//! Every dated row is compared with what really happened. A close (`fab task close`, `observed --close`) stamps
//! `due_truth` on the record: `given` the due epoch the row carried, `taken_s` created→stamp, and `verdict` —
//! `early` under half the given window, `kept` on or before the date, `late` past it. A LATE close must name one `--cause` of [`CAUSES`] or it is refused: the short list is the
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

/// The seconds a closed row took: its stamped `due_truth.taken_s` when present, else `closed_at` − `created`.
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
    let at = closed_at(row)?;
    let taken = at - f(row, "created")?;
    (taken.is_finite() && taken >= 0.0).then_some(taken)
}

/// The instant a closed row closed (`closed.at`, or `at` on a cold-slimmed closed row), for ordering "last" rows;
/// None when it never closed.
pub fn closed_at(row: &Row) -> Option<f64> {
    row.get("closed")
        .and_then(|c| c.get("at"))
        .and_then(Value::as_f64)
        .or_else(|| (crate::record::closed(row) && !row.contains_key("closed")).then(|| f(row, "at")).flatten())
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
