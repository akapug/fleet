
use crate::decisions::{fold_any, free_text, owner_when, stamp_epoch};
use fleetd_infra::time::{now_epoch, Zone};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

/// The file, under the fleet global folder.
pub(crate) const FILE: &str = ".state/his-asks.jsonl";

/// The six states as the file writes them, each with the word shown; late ones first.
const STATES: [(&str, &str); 6] = [
    ("nobody", "nobody has it"), ("waits", "waits for you"), ("work", "in work"),
    ("built", "built and unseen"), ("works", "works"), ("dropped", "dropped"),
];

/// The page's rows: the file's last row per id, each in the state its open task gives it. `owner_waits` says whether an
/// open task row waits for him. The missing line goes as `note`, a name whose words a reader without a session never gets.
pub(crate) fn rows(latest: &BTreeMap<String, Value>, tasks: &[Value], owner_waits: impl Fn(&Value) -> bool) -> Vec<Value> {
    let open: HashMap<&str, &Value> = tasks.iter().filter_map(|t| Some((t.get("id")?.as_str()?, t))).collect();
    latest.values().map(|row| {
        let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
        let state = match open.get(text("task")) {
            Some(task) if owner_waits(task) => "waits",
            Some(_) => "work",
            None => STATES.iter().map(|(key, _)| *key).find(|key| *key == text("state")).unwrap_or("nobody"),
        };
        json!({"id": text("id"), "at": text("at"), "gist": text("gist"), "state": state, "task": text("task"), "note": text("missing")})
    }).collect()
}

fn state(row: &Value) -> &str { row["state"].as_str().unwrap_or("") }

/// How many rows stand in each of [`STATES`], in that order.
fn counts(rows: &[Value]) -> [usize; 6] {
    STATES.map(|(key, _)| rows.iter().filter(|r| state(r) == key).count())
}

const LATE_S: i64 = 3600;

fn late_row(row: &Value, now: i64) -> bool {
    state(row) == "nobody"
        && stamp_epoch(row["at"].as_str().unwrap_or("")).is_some_and(|at| at < (now - LATE_S) as f64)
}

/// How many of the asks are late: nobody has them and he asked them over [`LATE_S`] ago.
fn late(rows: &[Value], now: i64) -> usize {
    rows.iter().filter(|r| late_row(r, now)).count()
}

/// Home's numbers: the asks that are late, the ones nobody has, those that wait for him, and all that are not finished.
pub(crate) fn tile(rows: &[Value]) -> Value {
    let [nobody, waits, work, built, ..] = counts(rows);
    let now = now_epoch() as i64;
    json!({"state": "ok", "record": true, "late": late(rows, now), "nobody": nobody, "waits": waits, "open": nobody + waits + work + built})
}

/// The counts in one line: the late ones first, then the six states. With `only` each is a press that shows those rows
/// alone (`late` shows the late ones), and the one that is on shows all.
fn count_line(rows: &[Value], only: Option<Option<&str>>, now: i64) -> String {
    let mut line = String::new();
    let n = late(rows, now);
    let (mark, more) = match only {
        Some(Some("late")) => (" ok\" aria-current=\"true", String::new()),
        Some(_) => ("", "&only=late".to_owned()),
        None => ("", String::new()),
    };
    let pill = if only.is_none() { format!("<span class=\"pill\">{n} late</span>") } else { format!("<a class=\"pill{mark}\" href=\"/on-you?tab=asked{more}\">{n} late</a>") };
    line.push_str(&pill);
    for ((key, word), n) in STATES.iter().zip(counts(rows)) {
        match only {
            Some(only) => {
                let on = only == Some(*key);
                let (mark, more) = if on { (" ok\" aria-current=\"true", String::new()) } else { ("", format!("&only={key}")) };
                let _ = write!(line, "<a class=\"pill{mark}\" href=\"/on-you?tab=asked{more}\">{n} {word}</a>");
            }
            None => { let _ = write!(line, "<span class=\"pill\">{n} {word}</span>"); }
        }
    }
    format!("<div class=\"chips\">{line}</div>")
}

/// The one line On You's first tab keeps in place of a second list; None while the file did not read.
pub(crate) fn link_line(facts: &Map<String, Value>) -> Option<String> {
    let rows = facts.get("his_asks")?.as_array()?;
    let said: Vec<String> = STATES.iter().zip(counts(rows)).filter(|(_, n)| *n > 0).map(|((_, word), n)| format!("{n} {word}")).collect();
    let said = if said.is_empty() { "nothing on record".to_owned() } else { said.join(", ") };
    Some(format!("<p class=\"sub\"><a href=\"/on-you?tab=asked\">What you asked</a>: {said}.</p>"))
}

fn table(out: &mut String, rows: &[&Value], zone: &Zone, now: i64) {
    if rows.is_empty() { return; }
    out.push_str("<div class=\"scroll\"><table class=\"cols\"><tr><th>What you asked</th><th class=\"nowrap\">State</th><th class=\"nowrap\">Since</th><th class=\"nowrap\">Task</th></tr>");
    for row in rows {
        let text = |key: &str| row[key].as_str().unwrap_or("");
        let word = STATES.iter().find(|(key, _)| *key == state(row)).map_or("", |(_, word)| word);
        let missing = match text("note") { "" => String::new(), m => format!("<p class=\"sub\">missing: {}</p>", free_text(m)) };
        // Only a task's own id becomes a link.
        let task = text("task");
        let link = match task.strip_prefix("task/").filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            Some(_) => format!("<a href=\"/work#{task}\">{task}</a>"),
            None => "no task".to_owned(),
        };
        let _ = write!(out, "<tr><td>{}{missing}</td><td class=\"nowrap\" data-l>{word}</td><td class=\"nowrap\" data-l>{}</td><td class=\"nowrap\" data-l>{link}</td></tr>",
            free_text(text("gist")), owner_when(text("at"), zone, now));
    }
    out.push_str("</table></div>");
}

/// The view's body, for rows that read. A reader without a session gets the counts alone.
pub(crate) fn draw(out: &mut String, rows: &[Value], facts: &Map<String, Value>, only: Option<&str>, zone: &Zone, now: i64) {
    let n = rows.len();
    let _ = write!(out, "<p class=\"lead\">{n} thing{} you asked, and what became of each.</p>", if n == 1 { "" } else { "s" });
    if facts.contains_key("hidden") {
        out.push_str(&count_line(rows, None, now));
        out.push_str("<p class=\"sub\">Sign in to read them.</p>");
        return;
    }
    let only = only.filter(|only| *only == "late" || STATES.iter().any(|(key, _)| key == only));
    out.push_str(&count_line(rows, Some(only), now));
    if facts.get("tasks_unread") == Some(&Value::Bool(true)) {
        out.push_str("<p class=\"sub\">The tasks were not read: each state is as it was last written.</p>");
    }
    // Nobody's first, then his own move, then what is being done by age, oldest first; what is over comes last.
    let group = |row: &Value| match state(row) { "nobody" => 0, "waits" => 1, "work" | "built" => 2, "works" => 3, _ => 4 };
    let mut shown: Vec<&Value> = rows.iter().filter(|r| only.is_none_or(|only| if only == "late" { late_row(r, now) } else { state(r) == only })).collect();
    shown.sort_by_cached_key(|r| (group(r), stamp_epoch(r["at"].as_str().unwrap_or("")).map_or(0, |at| at as i64), r["id"].as_str().unwrap_or("").to_owned()));
    if only.is_some() { return table(out, &shown, zone, now); }
    let over = shown.split_off(shown.partition_point(|r| group(r) < 3));
    table(out, &shown, zone, now);
    for (key, title) in [("works", "Works"), ("dropped", "Dropped")] {
        let rows: Vec<&Value> = over.iter().copied().filter(|r| state(r) == key).collect();
        if !rows.is_empty() { fold_any(out, title, rows.len(), false, |o| table(o, &rows, zone, now)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::time::now_epoch;

    #[test]
    fn an_ask_nobody_holds_past_an_hour_is_late() {
        let now = now_epoch() as i64;
        let row = |state: &str, at: i64| json!({"id": format!("{state}-{at}"), "at": at.to_string(), "state": state});
        let rows = vec![row("nobody", now - 7200), row("nobody", now - 60), row("waits", now - 7200)];
        assert_eq!(late(&rows, now), 1, "nobody holds it and he asked it over an hour ago");
        assert_eq!(tile(&rows)["late"], json!(1), "Home's tile must hear what the page shows");
        assert_eq!(tile(&rows)["nobody"], json!(2));
        // The page shows the same number: the count line carries the late pill, and the `late` press shows the late rows alone.
        let mut out = String::new();
        draw(&mut out, &rows, &Map::new(), Some("late"), &Zone::utc(), now);
        assert!(out.contains(">1 late</a>"), "{out}");
        assert_eq!(out.matches("no task").count(), 1, "{out}");
    }
}
