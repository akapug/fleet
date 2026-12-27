
use crate::backing::{read_cached_bounded_bytes, BackingStore, ReadError};
use crate::home_work::now_s;
use crate::render::esc;
use crate::settings::ConsoleSettings;
use fleetd_infra::ownerwords::ReadState;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// Bound on `.state/second-time.jsonl` when read through the stat cache.
const SECOND_TIME_CAP: usize = 16 << 20;

/// Today is the owner's own day, where the score board counts the UTC one.
pub(crate) fn fact(store: &BackingStore, settings: &ConsoleSettings, rows: &[Value]) -> Value { fact_at(&store.global_dir(), settings, now_s(), rows) }

fn list(global: &Path) -> Result<Option<Arc<[u8]>>, String> {
    match ReadState::load(global) {
        // No reader runs on this fleet: there is nothing to say.
        Ok(None) => Ok(None),
        Err(why) => Err(why),
        Ok(Some(_)) => match read_cached_bounded_bytes(&global.join(".state/second-time.jsonl"), SECOND_TIME_CAP) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(ReadError::NotFound) => Ok(Some(Arc::from(Vec::<u8>::new()))),
            Err(e) => Err(format!("the list of what was read does not read: {e}")),
        },
    }
}

/// The list's rows, each as `(his day, outcome, task)`: the day in the owner's own zone, where the score board
/// counts the UTC one, and `None` for a line that carries no readable time.
fn entries(bytes: &[u8], zone: &fleetd_infra::time::Zone) -> Vec<(Option<i64>, String, String)> {
    bytes
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .filter_map(|line| {
            let read = serde_json::from_slice::<Value>(line).ok()?;
            let field = |key: &str| read.get(key).and_then(Value::as_str).unwrap_or("");
            let at = crate::decisions::stamp_epoch(field("at"));
            let day = at.map(|at| ((at.floor() as i64) + zone.offset_at(at.floor() as i64)).div_euclid(86_400));
            Some((day, field("outcome").to_owned(), field("row").to_owned()))
        })
        .collect()
}

fn fact_at(global: &Path, settings: &ConsoleSettings, now: f64, rows: &[Value]) -> Value {
    let bytes = match list(global) {
        Ok(None) => return json!({"state": "off"}),
        Ok(Some(bytes)) => bytes,
        Err(why) => return json!({"state": "unknown", "why": why}),
    };
    let zone = crate::decisions::owner_zone(settings);
    let today = ((now as i64) + zone.offset_at(now as i64)).div_euclid(86_400);
    let (mut count, mut tasks, mut unread) = (0u64, Vec::<String>::new(), false);
    for (his_day, outcome, task) in entries(&bytes, &zone) {
        if his_day != Some(today) { continue; }
        unread |= outcome == "unread";
        if outcome != "yes" { continue; }
        count += 1;
        if !task.is_empty() && !tasks.contains(&task) { tasks.push(task); }
    }
    // The reader's own tally of unread messages is by UTC day; the list has each one's time, so his day is read from there.
    // The state still says whether the reader is behind, which is no day's.
    let whole = !unread && ReadState::unread(global, "", now).is_none();
    // A task's words are its title when the task rows carry a readable one; the line falls back to its id.
    let tasks: Vec<Value> = tasks.iter().map(|id| {
        let title = rows.iter()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(id.as_str()))
            .and_then(|r| r.get("title").and_then(Value::as_str))
            .map(str::trim)
            .filter(|t| !t.is_empty());
        json!({"id": id, "title": title})
    }).collect();
    let report = fleetd_infra::stepins::fold(&bytes, &settings.clock_zone, &zone, now);
    let mut doc = json!({"state": "ok", "count": count, "tasks": tasks, "whole": whole});
    if report.last7.corrects_judged > 0 {
        if let Some(obj) = doc.as_object_mut() {
            obj.insert("week_corrects".into(), json!(report.last7.corrects));
            obj.insert("week_judged".into(), json!(report.last7.corrects_judged));
            obj.insert("week_messages".into(), json!(report.last7.messages));
        }
    }
    doc
}

pub(crate) fn week(store: &BackingStore, settings: &ConsoleSettings, days: f64) -> Value {
    week_at(&store.global_dir(), settings, now_s(), days)
}

fn week_at(global: &Path, settings: &ConsoleSettings, now: f64, days: f64) -> Value {
    let bytes = match list(global) {
        Ok(None) => return json!({"state": "off"}),
        Ok(Some(bytes)) => bytes,
        Err(why) => return json!({"state": "unknown", "why": why}),
    };
    // The window is the owner's last `days` days including today, counted the same way the day's line counts its one.
    let zone = crate::decisions::owner_zone(settings);
    let today = ((now as i64) + zone.offset_at(now as i64)).div_euclid(86_400);
    let earliest = today - days.max(1.0) as i64 + 1;
    let count = entries(&bytes, &zone)
        .iter()
        .filter(|(day, outcome, _)| outcome == "yes" && day.is_some_and(|d| d >= earliest))
        .count() as u64;
    json!({"state": "ok", "count": count, "days": days})
}

/// The count is the press; the tasks it opens to are agents' own words about him, so none stands on the first screen, and a
/// reader who is not signed in gets the count alone.
pub(crate) fn line(fact: &Value, signed_in: bool) -> String {
    let draw = |words: &str| format!("<p class=\"said-twice\">{words}</p>");
    match fact["state"].as_str() {
        Some("ok") => {}
        Some("unknown") => return draw("Times today you had to tell fleet something twice: <small>not read</small>"),
        _ => return String::new(),
    }
    let count = fact["count"].as_u64().unwrap_or(0);
    let whole = fact["whole"] == true;
    let week_clause = if signed_in {
        let judged = fact["week_judged"].as_u64().unwrap_or(0);
        if judged > 0 {
            let corrects = fact["week_corrects"].as_u64().unwrap_or(0);
            let messages = fact["week_messages"].as_u64().unwrap_or(judged);
            let noun = if judged == 1 { "message" } else { "messages" };
            if judged < messages {
                format!("; in the last seven days {corrects} of your {judged} judged {noun} corrected an agent.")
            } else {
                format!("; in the last seven days {corrects} of your {judged} {noun} corrected an agent.")
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    // A 0 is said only when every message of his was read.
    if count == 0 && !whole { return draw(&format!("Times today you had to tell fleet something twice: <small>not all of your messages are read yet</small>{week_clause}")); }
    let tasks: String = fact["tasks"].as_array().filter(|_| signed_in).into_iter().flatten().filter_map(|t| {
        let id = t["id"].as_str()?;
        // No title the record gave (or none it still holds): the id is the task's words, as before.
        let words = t["title"].as_str().map(str::trim).filter(|w| !w.is_empty()).unwrap_or(id);
        Some(format!("<li><a href=\"/work?q={}\">{}</a></li>", esc(id), esc(words)))
    }).collect();
    let (least, times) = (if whole { "" } else { "At least " }, if count == 1 { "time" } else { "times" });
    let words = format!("{least}<b>{count}</b> {times} today you had to tell fleet something twice{week_clause}");
    if tasks.is_empty() { return draw(&words); }
    format!("<details class=\"said-twice\"><summary>{words}</summary><ul class=\"lines\">{tasks}</ul></details>")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_unread_this_morning_is_no_zero_after_the_utc_day_turned() {
        let at = |stamp: &str| fleetd_infra::time::UtcTimestamp::parse_iso_utc(stamp).unwrap().as_unix_f64();
        let global = std::env::temp_dir().join(format!("said-twice-{}-{}", std::process::id(), now_s()));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record = global.join("words.jsonl");
        std::fs::write(&record, "123456789\n").unwrap();
        std::fs::write(global.join(".state/second-time.json"), json!({"record": record, "offset": 10, "unread_days": {"2026-12-22": 1}}).to_string()).unwrap();
        std::fs::write(global.join(".state/second-time.jsonl"), json!({"at": "2026-12-22T19:00:00Z", "outcome": "unread"}).to_string()).unwrap();
        let settings = ConsoleSettings { clock_zone: "America/Los_Angeles".into(), ..Default::default() };
        let said = |now: &str| line(&fact_at(&global, &settings, at(now), &[]), true);
        assert!(said("2026-12-22T23:00:00Z").contains("not all of your messages are read"), "3 PM his time");
        assert!(said("2026-12-23T01:00:00Z").contains("not all of your messages are read"), "5 PM his time: {}", said("2026-12-23T01:00:00Z"));
        assert!(said("2026-12-23T09:00:00Z").contains("<b>0</b>"), "1 AM: that message was yesterday's");
        let _ = std::fs::remove_dir_all(&global);
    }

    #[test]
    fn the_line_names_each_task_by_its_title() {
        let global = std::env::temp_dir().join(format!("said-twice-title-{}-{}", std::process::id(), now_s()));
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record = global.join("words.jsonl");
        std::fs::write(&record, "123456789\n").unwrap();
        std::fs::write(global.join(".state/second-time.json"), json!({"record": record, "offset": 10, "unread_days": {}}).to_string()).unwrap();
        let rows = [
            json!({"at": "2026-12-23T18:00:00Z", "outcome": "yes", "row": "task/7"}),
            json!({"at": "2026-12-23T18:05:00Z", "outcome": "yes", "row": "task/9"}),
        ];
        std::fs::write(global.join(".state/second-time.jsonl"), rows.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")).unwrap();
        let tasks = [
            json!({"id": "task/7", "title": format!("Fix the heron dial {}", "and its long tail ".repeat(8))}),
            json!({"id": "task/9", "title": "   "}),
        ];
        let settings = ConsoleSettings { clock_zone: "America/Los_Angeles".into(), ..Default::default() };
        let at = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-23T19:00:00Z").unwrap().as_unix_f64();
        let said = line(&fact_at(&global, &settings, at, &tasks), true);
        let (count, behind) = said.split_once("</summary>").expect("the count is what he presses");
        assert!(count.contains("<b>2</b> times") && !count.contains("heron"), "no title on the first screen: {count}");
        assert!(behind.contains(r#"<a href="/work?q=task/7">Fix the heron dial and"#), "{behind}");
        assert!(behind.contains(r#"<a href="/work?q=task/9">task/9</a>"#), "a blank title falls back to the id: {behind}");
        let _ = std::fs::remove_dir_all(&global);
    }
}
