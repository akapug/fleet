
use crate::backing::{read_cached_bounded_bytes, BackingStore, ReadError};
use crate::home_work::now_s;
use crate::render::esc;
use crate::settings::ConsoleSettings;
use fleetd_infra::ownerwords::ReadState;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

/// The tasks named on the line; the rest are on Work.
const TASKS_SHOWN: usize = 2;
/// The characters of a title the line shows; the whole title is its hover text.
const TITLE_SHOWN: usize = 80;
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
    json!({"state": "ok", "count": count, "tasks": tasks, "whole": whole})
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

/// A long title cut after its last whole word within the width shown.
fn on_a_word(title: &str) -> String {
    let Some((end, _)) = title.char_indices().nth(TITLE_SHOWN) else { return title.to_owned() };
    let head = &title[..end];
    format!("{}...", head.rsplit_once(' ').map_or(head, |(words, _)| words).trim_end_matches([' ', ',', ';', ':']))
}

pub(crate) fn line(fact: &Value) -> String {
    let draw = |words: &str| format!("<p class=\"said-twice\">{words}</p>");
    match fact["state"].as_str() {
        Some("ok") => {}
        Some("unknown") => return draw("Times you had to repeat yourself today: <small>not read</small>"),
        _ => return String::new(),
    }
    let count = fact["count"].as_u64().unwrap_or(0);
    let whole = fact["whole"] == true;
    // A 0 is said only when every message of his was read.
    if count == 0 && !whole { return draw("Times you had to repeat yourself today: <small>not all of your messages are read yet</small>"); }
    let tasks: Vec<(&str, &str)> = fact["tasks"].as_array().into_iter().flatten().filter_map(|t| {
        let id = t["id"].as_str()?;
        // No title the record gave (or none it still holds): the id is the task's words, as before.
        let words = t["title"].as_str().map(str::trim).filter(|w| !w.is_empty()).unwrap_or(id);
        Some((id, words))
    }).collect();
    let (least, times) = (if whole { "" } else { "At least " }, if count == 1 { "time" } else { "times" });
    let mut words = format!("{least}<b>{count}</b> {times} today you had to repeat yourself");
    if !tasks.is_empty() {
        let named: Vec<String> = tasks.iter().take(TASKS_SHOWN).map(|&(id, words)| format!("<a href=\"/work?q={}\" title=\"{}\">{}</a>", esc(id), esc(words), esc(&on_a_word(words)))).collect();
        let more = tasks.len().saturating_sub(TASKS_SHOWN);
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        words.push_str(&format!(": <small>{}{more}</small>", named.join("; ")));
    }
    draw(&words)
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
        let said = |now: &str| line(&fact_at(&global, &settings, at(now), &[]));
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
        let said = line(&fact_at(&global, &settings, at, &tasks));
        assert!(said.contains(r#"<a href="/work?q=task/7" title="Fix the heron dial and"#) && said.contains("long tail and...</a>"), "a long title is cut on a word, whole on hover: {said}");
        assert!(said.contains(r#"<a href="/work?q=task/9" title="task/9">task/9</a>"#), "a blank title falls back to the id: {said}");
        let _ = std::fs::remove_dir_all(&global);
    }
}
