
use crate::backing::{PageData, SourceReport};
use crate::home_work::TaskRows;
use crate::render::esc;
use crate::registry::{Page, SourceKind};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// The page's route. Served only while duty 8's stamped-row reader is bound; not a PAGES row.
pub const PATH: &str = "/due-truth";

pub static PAGE: Page = Page {
    key: "due-truth",
    path: PATH,
    title: "Done when promised",
    words: "deadline late",
    state: "experimental",
    cli: "fab task close ID NOTE --cause WORD; this page with ?format=json",
    reader: "due_truth.read",
    source: SourceKind::DueTruth,
    supports_stream: false,
    parts: &[],
};

/// One stamped outcome: a close's `due_truth` or a landing's `landed.due_truth`, with the instant it happened.
struct Event {
    at: f64,
    verdict: String,
    cause: Option<String>,
    kind: &'static str,
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.is_finite())
}

/// The instant a stamp happened: the close's `closed.at` or the landing's `landed.ts` (`primary`),
/// else created + taken when the row carries both.
fn stamp_at(row: &Value, stamp: &Value, primary: Option<&Value>) -> Option<f64> {
    num(primary).or_else(|| Some(num(row.get("created"))? + num(stamp.get("taken_s"))?))
}

/// Every due_truth event the bound rows carry: closes (`due_truth`) and landings (`landed.due_truth`).
fn events(rows: &[Value]) -> Vec<Event> {
    let mut out = Vec::new();
    for row in rows {
        let closed_at = row.pointer("/closed/at");
        let landed_ts = row.pointer("/landed/ts");
        if let Some(stamp) = row.get("due_truth").filter(|d| d.is_object()) {
            if let (Some(at), Some(verdict)) = (
                stamp_at(row, stamp, closed_at),
                stamp.get("verdict").and_then(Value::as_str).map(str::to_owned),
            ) {
                out.push(Event {
                    at,
                    verdict,
                    cause: stamp.get("cause").and_then(Value::as_str).map(str::to_owned),
                    kind: "close",
                });
            }
        }
        if let Some(stamp) = row.pointer("/landed/due_truth").filter(|d| d.is_object()) {
            if let (Some(at), Some(verdict)) = (
                stamp_at(row, stamp, landed_ts),
                stamp.get("verdict").and_then(Value::as_str).map(str::to_owned),
            ) {
                out.push(Event {
                    at,
                    verdict,
                    cause: stamp.get("cause").and_then(Value::as_str).map(str::to_owned),
                    kind: "land",
                });
            }
        }
    }
    out
}

fn cause_words(cause: &str) -> String {
    match cause {
        "waited-for-a-person" => "waited for a person".into(),
        "waited-for-a-machine" => "waited for a machine".into(),
        "land-line" => "waited for the landing line".into(),
        "a-red" => "a red test".into(),
        "never-started" => "never started".into(),
        "wrong-guess" => "guessed wrong".into(),
        other => other.replace('-', " "),
    }
}

/// The Monday-start week `at` lands in, labelled by its first day's date.
fn week_of(at: f64) -> String {
    let days = (at / 86_400.0).floor() as i64;
    // 1970-01-01 was a Thursday; (days + 3) mod 7 is the Monday-start weekday (Mon 0 .. Sun 6).
    let start = days - (days + 3).rem_euclid(7);
    let (y, m, d) = fleetd_infra::time::civil_from_days(start);
    format!("{y:04}-{m:02}-{d:02}")
}

/// kept, early, late and the causes per week, newest week first; totals over every stamped event.
pub fn rollup(rows: &[Value]) -> Value {
    #[derive(Default)]
    struct Week {
        kept: u64,
        early: u64,
        late: u64,
        closes: u64,
        lands: u64,
        causes: BTreeMap<String, u64>,
    }
    let mut weeks: BTreeMap<String, Week> = BTreeMap::new();
    let (mut kept, mut early, mut late) = (0u64, 0u64, 0u64);
    for ev in events(rows) {
        let w = weeks.entry(week_of(ev.at)).or_default();
        match ev.verdict.as_str() {
            "kept" => {
                kept += 1;
                w.kept += 1;
            }
            "early" => {
                early += 1;
                w.early += 1;
            }
            "late" => {
                late += 1;
                w.late += 1;
                if let Some(c) = &ev.cause {
                    *w.causes.entry(c.clone()).or_default() += 1;
                }
            }
            _ => continue,
        }
        match ev.kind {
            "close" => w.closes += 1,
            _ => w.lands += 1,
        }
    }
    let rows_out: Vec<Value> = weeks
        .iter()
        .rev()
        .map(|(week, w)| {
            json!({
                "week": week,
                "kept": w.kept, "early": w.early, "late": w.late,
                "closes": w.closes, "lands": w.lands,
                "causes": w.causes.iter().map(|(c, n)| (c.clone(), json!(n))).collect::<Map<String, Value>>(),
            })
        })
        .collect();
    json!({
        "state": "ok",
        "weeks": rows_out,
        "totals": {"kept": kept, "early": early, "late": late, "events": kept + early + late},
    })
}

/// The page's PageData: duty 8's stamped rows through the bound reader, folded by [`rollup`].
pub fn read(tasks: Option<&TaskRows>, _settings: &crate::settings::ConsoleSettings) -> PageData {
    // The rows as duty 8 keeps them: home_work::task_rows is the Work list's projection, which drops every stamp this counts.
    match tasks.ok_or_else(|| crate::home_work::TASKS_NOT_BOUND.to_owned()).and_then(|read| read()) {
        Ok(rows) => {
            let mut facts = Map::new();
            facts.insert("due_truth".into(), rollup(&rows));
            PageData::ready(
                vec![SourceReport::ready("task record", Path::new("<duty 8 task record>"), true, 0)],
                facts,
            )
        }
        Err(why) => PageData::unknown(SourceReport::unknown(
            "task record",
            Path::new("<duty 8 task record>"),
            true,
            why,
        )),
    }
}

/// The drawn page: one row per week — kept, early, late, and the late closes' causes.
pub fn draw(data: &PageData) -> String {
    if data.state == "unknown" {
        return format!(
            "{}{}",
            crate::navplan::strip("burndown", "/burndown", &Map::new(), false),
            crate::look::sheet("due-truth", &format!(
                "<h2>Done when promised</h2><p class=\"notice warn\">Not read: {}</p>",
                esc(data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("source unreadable"))
            ))
        );
    }
    let doc = data.facts.get("due_truth").cloned().unwrap_or(Value::Null);
    let totals = doc.get("totals").cloned().unwrap_or(Value::Null);
    let framed = |body: &str| format!("{}{}", crate::navplan::strip("burndown", "/burndown", &Map::new(), false), crate::look::sheet("due-truth", body));
    let mut out = format!(
        "<h2>Done when promised <small>{} on time, {} early, {} late, of the tasks that had a date</small></h2>",
        esc(&totals["kept"].to_string()),
        esc(&totals["early"].to_string()),
        esc(&totals["late"].to_string()),
    );
    let weeks = doc.get("weeks").and_then(Value::as_array).cloned().unwrap_or_default();
    if weeks.is_empty() {
        out.push_str("<p class=\"sub\">No task with a date has been finished yet.</p>");
        return framed(&out);
    }
    let landed_col = weeks.iter().any(|w| w["lands"].as_u64().unwrap_or(0) > 0);
    out.push_str("<div class=\"scroll\"><table class=\"cols\"><thead><tr><th>Week of</th><th>On time</th><th>Early</th><th>Late</th><th>Closed</th>");
    if landed_col {
        out.push_str("<th>Landed</th>");
    }
    out.push_str("<th>Why late</th></tr></thead><tbody>");
    for w in &weeks {
        let mut unsaid = w["late"].as_u64().unwrap_or(0);
        let mut causes: Vec<String> = w
            .get("causes")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(cause, n)| {
                unsaid = unsaid.saturating_sub(n.as_u64().unwrap_or(0));
                format!("{} ×{}", esc(&cause_words(cause)), esc(&n.to_string()))
            })
            .collect();
        // The machine door closes late with no cause: those are counted too, so the reasons add up.
        if unsaid > 0 {
            causes.push(format!("no reason ×{unsaid}"));
        }
        let causes = causes.join(", ");
        let landed = if landed_col { format!("<td>{}</td>", esc(&w["lands"].to_string())) } else { String::new() };
        out.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>{landed}<td>{}</td></tr>",
            esc(w["week"].as_str().unwrap_or("")),
            esc(&w["kept"].to_string()),
            esc(&w["early"].to_string()),
            esc(&w["late"].to_string()),
            esc(&w["closes"].to_string()),
            causes,
        ));
    }
    out.push_str("</tbody></table></div>");
    out.push_str("<p class=\"sub\">Counted when a task with a date is closed or its change lands.</p>");
    framed(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamped_row_of_the_ledger_is_counted() {
        let row = json!({"id": "task/24055", "kind": "task", "state": "done", "title": "t", "created": 1_797_300_000.0, "due": 1_798_588_800.0,
            "closed": {"at": 1_797_422_400.0}, "due_truth": {"given": 1_798_588_800.0, "taken_s": 102_729.7, "verdict": "early"}});
        let bound: TaskRows = std::sync::Arc::new(move || Ok(vec![row.clone()]));
        let data = read(Some(&bound), &crate::settings::ConsoleSettings::default());
        assert_eq!(data.facts["due_truth"]["totals"], json!({"kept": 0, "early": 1, "late": 0, "events": 1}));
        assert!(draw(&data).contains("1 early") && read(None, &crate::settings::ConsoleSettings::default()).state == "unknown");
    }

    #[test]
    fn weeks_bucket_monday_start_and_causes_count_only_late() {
        let wed = 1_797_422_400.0;
        assert_eq!(week_of(wed), "2026-12-14");
        // The Monday itself and the Sunday after share the bucket; the next Monday opens a new one.
        assert_eq!(week_of(wed - 2.0 * 86_400.0), "2026-12-14");
        assert_eq!(week_of(wed + 5.0 * 86_400.0), "2026-12-21");

        let rows = vec![
            json!({"id": "task/1", "created": 1.0, "closed": {"at": wed},
                   "due_truth": {"given": 9.0, "taken_s": 8.0, "verdict": "kept"}}),
            json!({"id": "task/2", "created": 1.0, "closed": {"at": wed + 60.0},
                   "due_truth": {"given": 9.0, "taken_s": 9.0, "verdict": "late", "cause": "wrong-guess"}}),
            json!({"id": "task/3", "created": 1.0, "landed": {"ts": wed + 120.0,
                   "due_truth": {"given": 9.0, "taken_s": 7.0, "verdict": "early"}}}),
            json!({"id": "task/4", "state": "open"}), // unstamped: never an event
        ];
        let doc = rollup(&rows);
        assert_eq!(doc["totals"], json!({"kept": 1, "early": 1, "late": 1, "events": 3}));
        let weeks = doc["weeks"].as_array().unwrap();
        assert_eq!(weeks.len(), 1);
        assert_eq!(weeks[0]["week"], json!("2026-12-14"));
        assert_eq!(weeks[0]["kept"], json!(1));
        assert_eq!(weeks[0]["early"], json!(1));
        assert_eq!(weeks[0]["late"], json!(1));
        assert_eq!(weeks[0]["closes"], json!(2));
        assert_eq!(weeks[0]["lands"], json!(1));
        assert_eq!(weeks[0]["causes"]["wrong-guess"], json!(1));
    }
}
