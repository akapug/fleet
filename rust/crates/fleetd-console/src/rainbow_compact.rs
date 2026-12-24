//! The line→guard→field mapping, from the census's own rung fold (`rungs.<guard>.<seat>.<rung>`):
//!   Don't build it twice   → argv-guard rungs `class-brief` + `brief-lines` (a spawn brief without
//!   prior art is refused; `angles` is one of its required lines, already inside).
//!   Don't guess            → `hub-load-guard` under argv-guard and stop-guard (a load claim without
//!   figures is refused; vacuity and the other claim checks are words only).
//!   Don't repeat a mistake → the edit-checks rung's own checks (failopen, wallclock, decisionliterals);
//!   the census keeps their firings under "(unlabeled)", so beside them the count is
//!   the owner's second-time list (`said_twice::week`, the same one reader Home's
//!   day line reads), over the census's own days.
//!   Don't make work wait   → idleseat, chat.reach_s, land.admit.backlog_minutes write no friction rows, so
//!   beside them the count is fab's queue now (the same bound reply the Nodes tile reads).
//!   Don't ship it dead     → the land gate writes no per-check friction rows, so beside them the count is the
//!   default-off census's overdue switches (`off_census::evaluate_shipped`, the same
//!   reading the stack's default-off item reads).
//! The "Always" footer counts argv-guard's owner-door, public-push and force-push rungs.

use crate::backing::PageData;
use crate::pages_b1::unread_why;
use crate::render::esc;
use serde_json::Value;
use std::fmt::Write as _;

/// Thousands-separated count, the way the census's own text report groups its numbers.
fn grouped(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) { out.push(','); }
        out.push(c);
    }
    out
}

/// One rung's refusals across every seat: `rungs.<guard>.<seat>.<rung>` summed. `None` only when the
/// census carried no `rungs` fold at all — inside a read fold an absent guard or rung is a measured 0,
/// since the fold lists only what fired.
fn rung_fires(doc: &Value, guard: &str, rung: &str) -> Option<u64> {
    let rungs = doc.get("rungs")?.as_object()?;
    let mut total = 0u64;
    if let Some(seats) = rungs.get(guard).and_then(Value::as_object) {
        for seat in seats.values() {
            total += seat.get(rung).and_then(Value::as_u64).unwrap_or(0);
        }
    }
    Some(total)
}

/// Several rungs of one guard summed; `None` when the census carried no `rungs` fold at all.
fn rungs_fires(doc: &Value, guard: &str, rungs: &[&str]) -> Option<u64> {
    rungs.iter().try_fold(0u64, |acc, rung| Some(acc + rung_fires(doc, guard, rung)?))
}

/// Every rung under one guard summed — "(unlabeled)" included: the guard's whole weekly firing.
fn guard_fires(doc: &Value, guard: &str) -> Option<u64> {
    let rungs = doc.get("rungs")?.as_object()?;
    let mut total = 0u64;
    if let Some(seats) = rungs.get(guard).and_then(Value::as_object) {
        for seat in seats.values() {
            if let Some(checks) = seat.as_object() {
                for n in checks.values() {
                    total += n.as_u64().unwrap_or(0);
                }
            }
        }
    }
    Some(total)
}

/// The count cell: the grouped number, or the ONE WORD why the read did not happen — never 0 for a read
/// that did not happen, and never `unknown` with nothing beside it.
fn count(n: Option<u64>, why: Option<&'static str>) -> String {
    match n {
        Some(n) => format!("<b>{}</b>", grouped(n)),
        None => match why {
            Some(why) => format!("<em>{why}</em>"),
            None => "<em>unknown</em>".to_owned(),
        },
    }
}

/// One line of the compact: the rule, what keeps it, its weekly count, and an optional honest note
/// under the guard for the part of the rule the census cannot count.
struct Line {
    rule: &'static str,
    acronyms: &'static str,
    guard: &'static str,
    fires: Option<u64>,
    /// The ONE WORD why a line's count did not read, for the lines the census names no row for: `off` when
    /// no reader runs on this fleet, `unread` otherwise. `None` for the census's own lines, which keep
    /// the census's own unknown.
    why: Option<&'static str>,
    note: String,
}

/// A count beside the census's own: what the census carries no row for, read from the one source that
/// exists for it. `Some(n)` is a read that happened; `None` is a read that did not happen, and the page
/// then says why in one word, never a number it did not read. Each source names its own count field:
/// the second-time list `count`, the default-off census `overdue`, fab's queue `queued`.
fn fact_count(fact: &Value) -> Option<u64> {
    if fact.get("state").and_then(Value::as_str) != Some("ok") { return None; }
    ["count", "overdue", "queued"]
        .iter()
        .find_map(|key| fact.get(*key).and_then(Value::as_u64))
}

/// Why a line's count did not read, in ONE WORD: `None` when the read happened, so the cell shows its
/// number; `off` when no reader runs on this fleet (the second-time reader's own answer, nothing repeats
/// to count); `unread` otherwise. The word is what a line without a true source says, never "unknown".
fn why(fact: &Value) -> Option<&'static str> {
    if fact.get("state").and_then(Value::as_str) == Some("ok") { return None; }
    Some(match fact.get("state").and_then(Value::as_str) {
        Some("off") => "off",
        _ => "unread",
    })
}

/// The five lines and the "Always" footer, each count read from the census where the census names it,
/// and from the one source that exists beside it where it does not.
fn lines(doc: &Value, extra: &[(&str, &Value)]) -> Vec<Line> {
    let brief = rungs_fires(doc, "argv-guard", &["class-brief", "brief-lines"]);
    let guess = match (rung_fires(doc, "argv-guard", "hub-load-guard"), rung_fires(doc, "stop-guard", "hub-load-guard")) {
        (Some(a), Some(b)) => Some(a + b),
        _ => None,
    };
    let edit_checks = guard_fires(doc, "edit-checks");
    let fact = |key: &str| extra.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or(&Value::Null);
    let repeat = fact("repeat");
    let wait = fact("wait");
    let dead = fact("dead");
    vec![
        Line {
            rule: "Don't build it twice.",
            acronyms: "NNUTS · WWS",
            guard: "class-brief (argv-guard): a helper's brief without prior art is refused",
            fires: brief,
            why: None,
            note: "prior-art, prior-art-history and angles are the checks inside those refusals".to_owned(),
        },
        Line {
            rule: "Don't guess.",
            acronyms: "KWYTA · JP",
            guard: "hub-load-guard (argv-guard + stop-guard): a load claim without figures is refused",
            fires: guess,
            why: None,
            note: "vacuity and the other claim checks are words only; stop-reply keeps the reply rules".to_owned(),
        },
        Line {
            rule: "Don't repeat a mistake, and don't swing.",
            acronyms: "TYPIF",
            guard: "checks/failopen · wallclock · decisionliterals at every commit; the refusal loop sleeps; swings only words",
            fires: fact_count(repeat),
            why: why(repeat),
            note: edit_checks.map_or_else(
                || "the edit-checks rung did not read".to_owned(),
                |n| format!("edit-checks refused {n} times together; the census does not name which check"),
            ),
        },
        Line {
            rule: "Don't make work wait.",
            acronyms: "ABU · BNW · DMV · 0NSST",
            guard: "idleseat · chat.reach_s · land.admit.backlog_minutes",
            fires: fact_count(wait),
            why: why(wait),
            note: "the census carries no wait row: what is counted is fab's queue now".to_owned(),
        },
        Line {
            rule: "Don't ship it dead.",
            acronyms: "",
            guard: "checks/unwired · defaultoff at every land; 'seen running' only words",
            fires: fact_count(dead),
            why: why(dead),
            note: "the land gate writes no per-check friction rows: what is counted is the default-off census's overdue switches".to_owned(),
        },
    ]
}

/// The page body: heading, the census's own freshness line, the five lines as a phone-safe table,
/// and the Always footer.
pub(crate) fn draw(data: &PageData, _settings: &crate::settings::ConsoleSettings) -> String {
    if data.state == "unknown" {
        return format!("<h1>The Rainbow Compact</h1><p class=\"notice warn\">UNKNOWN: {}</p>", esc(&unread_why(data)));
    }
    let doc = data.facts.get("document").cloned().unwrap_or(Value::Null);
    let days = doc.get("days").and_then(Value::as_i64).unwrap_or(7);
    let total = doc.get("total").and_then(Value::as_u64);
    let census = match total {
        Some(n) => format!("the {days}-day census: {} refusals on record", grouped(n)),
        None => format!("the {days}-day census"),
    };
    let mut unread = String::new();
    // `unreadable` is null on a clean census and the failure's own words otherwise.
    if let Some(why) = doc.get("unreadable").and_then(Value::as_str) {
        let _ = write!(unread, "<p class=\"notice warn\">Census unreadable: {}</p>", esc(why));
    }
    // The counts the census carries no row for, each its own read beside it (estate_readers::read_compact).
    let extra: Vec<(&str, &Value)> = ["repeat", "wait", "dead"]
        .iter()
        .filter_map(|key| data.facts.get(*key).map(|v| (*key, v)))
        .collect();
    let mut rows = String::new();
    for line in lines(&doc, &extra) {
        let acr = if line.acronyms.is_empty() { String::new() } else { format!(" <small>{}</small>", esc(line.acronyms)) };
        let note = if line.note.is_empty() { String::new() } else { format!("<br><small>{}</small>", esc(&line.note)) };
        let _ = write!(
            rows,
            "<tr><td data-l=\"The line\"><b>{}</b>{}</td><td data-l=\"Kept by\">{}{}</td><td data-l=\"This week\">{}</td></tr>",
            esc(line.rule), acr, esc(line.guard), note, count(line.fires, line.why)
        );
    }
    let always = rungs_fires(&doc, "argv-guard", &["owner-door", "public-push", "force-push"]);
    let always_cell = match always {
        Some(n) => format!("<b>{}</b> together", grouped(n)),
        None => "<em>unknown</em>".to_owned(),
    };
    let _ = write!(
        rows,
        "<tr><td data-l=\"The line\"><b>Always.</b> <small>the door and the push rules</small></td><td data-l=\"Kept by\">owner-door · public-push · force-push (argv-guard)</td><td data-l=\"This week\">{always_cell}</td></tr>"
    );
    format!(
        "<h1>The Rainbow Compact <small>page one of the constitution — what we owe the work</small></h1>\
         <p class=\"sub\">Each line, the guard that keeps it, and how often it fired this week — {census}, read through <code>fleet friction --days 7 --json</code>. A count that did not read says unknown, never 0.</p>\
         {unread}\
         <div class=\"scroll\"><table class=\"cols\"><thead><tr><th>The line</th><th>Kept by</th><th>This week</th></tr></thead><tbody>{rows}</tbody></table></div>"
    )
}
