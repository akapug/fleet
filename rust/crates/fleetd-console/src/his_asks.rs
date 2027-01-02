
use crate::decisions::{fold_any, free_text, owner_when, stamp_epoch, task_title};
use fleetd_chat::store::ChatStore;
use fleetd_infra::time::{now_epoch, Zone};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

/// The file, under the fleet global folder.
pub(crate) const FILE: &str = ".state/his-asks.jsonl";

/// The states, each with the word shown; late ones first. The file writes all but `stale`, which [`rows`] gives a word
/// that waited for him with no task and that nothing has looked at since.
const STATES: [(&str, &str); 8] = [
    ("nobody", "nobody has it"), ("waits", "waits for you"), ("work", "in work"),
    ("built", "built and unseen"), ("stale", "not looked at"), ("answered", "answered, no task"), ("works", "works"), ("dropped", "dropped"),
];

/// Whether every owner-word record backing `row` stands withdrawn. A row with no `records` stands (it names no record to
/// withdraw); a row backed by several records stands while at least one of them is not withdrawn.
pub(crate) fn withdrawn_row(row: &Value, is_withdrawn: &impl Fn(&str) -> bool) -> bool {
    let Some(records) = row.get("records").and_then(Value::as_array) else { return false };
    let mut any = false;
    for id in records.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
        any = true;
        if !is_withdrawn(id) { return false; }
    }
    any
}

/// Whether a row's gist says nothing: every word of it is a bare token of eight or more hex characters, as an id is.
fn token_gist(gist: &str) -> bool {
    let words: Vec<&str> = gist.split_whitespace().collect();
    !words.is_empty()
        && words.iter().all(|w| w.len() >= 8 && w.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The page's rows: the file's last row per id whose backing records are not all withdrawn, each in the state its open
/// task gives it. `owner_waits` says whether an open task row waits for him. The missing line goes as `note`, a name
/// whose words a reader without a session never gets.
///
/// A row whose gist is only an id is no ask he can read, so it stands nowhere on the page: not in the table, not in
/// [`tile`]'s counts, not in the late count. A row with no gist at all stands: a missing gist is a gap to fill, while an
/// id in its place is a number pretending to be a sentence.
pub(crate) fn rows(
    latest: &BTreeMap<String, Value>,
    tasks: &[Value],
    owner_waits: impl Fn(&Value) -> bool,
    is_withdrawn: impl Fn(&str) -> bool,
) -> Vec<Value> {
    let open: HashMap<&str, &Value> = tasks.iter().filter_map(|t| Some((t.get("id")?.as_str()?, t))).collect();
    let now = now_epoch() as i64;
    // A row a task names stands whatever its gist says: the task is the ask's own, and its words stand where an id
    // stood. One the file holds with no task and an id for a gist is no ask to show.
    let keeps = |row: &Value| !token_gist(row.get("gist").and_then(Value::as_str).unwrap_or("")) || open.contains_key(row.get("task").and_then(Value::as_str).unwrap_or(""));
    latest.values().filter(|row| !withdrawn_row(row, &is_withdrawn) && row.get("same").and_then(Value::as_str).unwrap_or("").is_empty() && keeps(row))
        .map(|row| {
        let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
        let state = match open.get(text("task")) {
            Some(task) if owner_waits(task) => "waits",
            Some(_) => "work",
            None => STATES.iter().map(|(key, _)| *key).find(|key| *key == text("state")).unwrap_or("nobody"),
        };
        let looked = row.get("ts").map(|ts| ts.as_str().map_or_else(|| ts.to_string(), str::to_owned)).unwrap_or_default();
        let old = !open.contains_key(text("task")) && stamp_epoch(&looked).is_some_and(|ts| ts < (now - LOOKED_S) as f64);
        let state = if state == "waits" && old { "stale" } else { state };
        let card = text("card");
        let gist = text("gist");
        let gist = if token_gist(gist) { open.get(text("task")).map(|task| task_title(task)).unwrap_or(gist) } else { gist };
        let parts = row.get("parts").and_then(Value::as_array).map(|p| fleetd_infra::ownerwords::part_index(p)).unwrap_or_default();
        json!({"id": text("id"), "at": text("at"), "gist": gist, "state": state, "task": text("task"), "note": text("missing"), "parts": parts, "card": card, "looked": looked})
    }).collect()
}

/// How long what he wrote to a lead stands on the page.
const WISH_S: i64 = 7 * 86_400;

/// What he wrote to the leads of his projects from any page, for a fleet where nobody files his asks in [`FILE`]; where
/// somebody does, that file is the whole list. A lead answers in their lane or, far more often, in its own window: `answered`
/// is its first row there after his, or words it ended a turn with once his had reached it. `ended` gives each lead's last
/// such words (crate::sensors::statuses). Where those read and hold none, it is `no answer yet`; where that cannot be known,
/// `sent`. Thanks and a short yes ask nothing, by the voice's own reader. These rows are for this page and Home's count
/// alone: no agent owes or is woken for more than its [ACT] rows (fleetd_tasks::books), which these never are.
pub(crate) fn wishes(chat: &ChatStore, names: &[String], is_withdrawn: impl Fn(&str) -> bool, ended: impl Fn(&[&str]) -> Vec<Value>) -> Vec<Value> {
    let since = now_epoch() as i64 - WISH_S;
    let mut out = Vec::new();
    let leads: BTreeSet<String> = crate::said::population(chat).into_iter().filter(|p| !p.retired).filter_map(|p| p.lead.ok()?).collect();
    for lead in &leads {
        let mut answer = Value::Null;
        for row in crate::voice::room_watch::recent_rows(chat, &fleetd_chat::store::dm_room(lead), usize::MAX) {
            let word = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
            let Some(at) = stamp_epoch(word("ts")) else { continue };
            if (at as i64) < since { break; }
            if word("from") == lead {
                if !row.contains_key("helper") && !crate::chat::automatic(&row) { answer = json!({"at": at, "text": crate::chat::opening(word("text"))}); }
                continue;
            }
            let (said, id) = (word("text").trim(), fleetd_chat::ownerproof::record_id(word("id")));
            if !fleetd_chat::needs_act::owner_message_with_names(&row, names) || crate::chat::console_note(word("from"), said, names).is_some()
                || crate::voice_front::is_pure_small_talk(said) || is_withdrawn(&id) { continue; }
            // Shown to it by the record of that; one from before that record begins was shown before it does.
            let reached = if answer.is_null() { let (shown, begins) = crate::chat::shown_at(chat, lead, word("id")); shown.or(begins.filter(|b| *b > at)) } else { None };
            out.push(json!({"id": id, "at": word("ts"), "gist": crate::look_home::clipped(said, 200), "state": if answer.is_null() { "sent" } else { "answered" }, "seat": lead, "said": answer, "reached": reached}));
        }
    }
    let open: BTreeSet<&str> = out.iter().filter(|w| w["reached"].is_f64()).filter_map(|w| w["seat"].as_str()).collect();
    let open: Vec<&str> = open.into_iter().collect();
    let told: HashMap<String, Value> = if open.is_empty() { HashMap::new() } else { open.iter().map(|s| (*s).to_owned()).zip(ended(&open)).collect() };
    for wish in &mut out {
        let (Some(reached), Some(told)) = (wish["reached"].as_f64(), wish["seat"].as_str().and_then(|s| told.get(s))) else { continue };
        // Newest first: the last of those after his is the nearest to it.
        let words = told["answers"].as_array().into_iter().flatten().rfind(|s| s["at"].as_f64().is_some_and(|at| at > reached));
        if let Some(words) = words {
            wish["said"] = json!({"at": words["at"], "text": crate::chat::opening(words["text"].as_str().unwrap_or(""))});
            wish["state"] = json!("answered");
        } else if told["why"].is_null() { wish["state"] = json!("no answer yet"); }
    }
    out
}

/// How many of these stand without an answer.
pub(crate) fn unanswered(wishes: &[Value]) -> usize { wishes.iter().filter(|w| state(w) != "answered").count() }

/// His [`wishes`] where no record of his asks is kept: the open ones, then the answered ones in their fold.
pub(crate) fn draw_wishes(out: &mut String, wishes: &[Value], zone: &Zone, now: i64) {
    let (mut over, mut open): (Vec<&Value>, Vec<&Value>) = wishes.iter().partition(|w| state(w) == "answered");
    for part in [&mut open, &mut over] { part.sort_by_key(|w| std::cmp::Reverse(stamp_epoch(w["at"].as_str().unwrap_or("")).map_or(0, |at| at as i64))); }
    table(out, &open, zone, now);
    if !over.is_empty() { fold_any(out, "Answered in the conversation", over.len(), false, |o| table(o, &over, zone, now)); }
}

fn state(row: &Value) -> &str { row["state"].as_str().unwrap_or("") }

/// The word a state reads as on the page: the one [`STATES`] gives it, or "" for a word the file does not hold.
pub(crate) fn state_word(key: &str) -> &'static str {
    STATES.iter().find(|(s, _)| *s == key).map_or("", |(_, word)| word)
}

/// How many rows stand in each of [`STATES`], in that order.
fn counts(rows: &[Value]) -> [usize; 8] {
    STATES.map(|(key, _)| rows.iter().filter(|r| state(r) == key).count())
}

/// How long a word that waits for him with no task stands unlooked-at.
const LOOKED_S: i64 = 2 * 86_400;

const LATE_S: i64 = 3600;

fn late_row(row: &Value, now: i64) -> bool {
    state(row) == "nobody"
        && stamp_epoch(row["at"].as_str().unwrap_or("")).is_some_and(|at| at < (now - LATE_S) as f64)
}

/// How many of the asks are late: nobody has them and he asked them over [`LATE_S`] ago.
fn late(rows: &[Value], now: i64) -> usize {
    rows.iter().filter(|r| late_row(r, now)).count()
}

/// Home's numbers: the asks that are late, the ones nobody has, those that wait for him, and all that are not finished. One
/// answered in the conversation is no open one.
pub(crate) fn tile(rows: &[Value]) -> Value {
    let [nobody, waits, work, built, stale, ..] = counts(rows);
    let now = now_epoch() as i64;
    json!({"state": "ok", "record": true, "late": late(rows, now), "nobody": nobody, "waits": waits, "open": nobody + waits + work + built + stale})
}

/// The counts in one line. With `only` each is a press that shows those rows alone, and the one that is on shows all.
fn count_line(rows: &[Value], only: Option<Option<&str>>) -> String {
    let mut line = String::new();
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

fn table(out: &mut String, rows: &[&Value], zone: &Zone, now: i64) {
    if rows.is_empty() { return; }
    out.push_str("<div class=\"scroll\"><table class=\"cols\"><tr><th>What you asked</th><th class=\"nowrap\">State</th><th class=\"nowrap\">Since</th><th class=\"nowrap\">Task</th></tr>");
    for row in rows {
        let text = |key: &str| row[key].as_str().unwrap_or("");
        // What [`wishes`] says of one of its own is the word itself.
        let mut word = match state_word(state(row)) { "" => state(row), known => known }.to_owned();
        if state(row) == "stale" { let _ = write!(word, " since {}", owner_when(text("looked"), zone, now)); }
        let mut missing = String::new();
        if !text("parts").is_empty() { let _ = write!(missing, "<p class=\"sub\">Parts: {}</p>", free_text(text("parts"))); }
        if !text("note").is_empty() { let _ = write!(missing, "<p class=\"sub\">missing: {}</p>", free_text(text("note"))); }
        // What he wrote to a lead leads to their talk.
        let to = match text("seat") { "" => String::new(), s => format!("<p class=\"sub\">to <a href=\"/chat/{}\">{}</a></p>", crate::pages_b2::qenc(&fleetd_chat::store::dm_room(s)), crate::render::esc(s)) };
        let said = row["said"]["text"].as_str().map_or_else(String::new, |words| {
            let at = row["said"]["at"].as_f64().map_or_else(String::new, |at| owner_when(&at.to_string(), zone, now));
            format!("<p>{} <small>it said {at}</small></p>", free_text(words))
        });
        // Only a task's own id becomes a link.
        let task = text("task");
        let link = match task.strip_prefix("task/").filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            Some(_) => format!("<a href=\"{}\">{task}</a>", crate::owner_forms::href("task", task)),
            None => "no task".to_owned(),
        };
        let _ = write!(out, "<tr><td>{}{missing}{to}{said}</td><td class=\"nowrap\" data-l>{word}</td><td class=\"nowrap\" data-l>{}</td><td class=\"nowrap\" data-l>{link}</td></tr>",
            free_text(text("gist")), owner_when(text("at"), zone, now));
    }
    out.push_str("</table></div>");
}

/// So many rows of a fold are drawn; its last line leads to them all.
const FOLD_ROWS: usize = 100;

/// The view's body, for rows that read. A reader without a session gets the counts alone.
pub(crate) fn draw(out: &mut String, rows: &[Value], facts: &Map<String, Value>, only: Option<&str>, zone: &Zone, now: i64) {
    let n = rows.len();
    let late = late(rows, now);
    // The attribute is the number for a program that reads this page, such as his front door: also when it is 0.
    let _ = write!(out, "<p class=\"lead\" data-asks-late=\"{late}\">{n} thing{} you asked, and what became of each.</p>", if n == 1 { "" } else { "s" });
    let visitor = facts.contains_key("hidden");
    if late > 0 {
        let said = if visitor { format!("{late} late") } else { format!("<a href=\"/on-you?tab=asked&only=late\">{late} late</a>") };
        let _ = write!(out, "<p>{said}: nobody has had {} for more than an hour since you asked.</p>", if late == 1 { "it" } else { "them" });
    }
    if visitor {
        out.push_str(&count_line(rows, None));
        out.push_str("<p class=\"sub\">Sign in to read them.</p>");
        return;
    }
    let only = only.filter(|only| *only == "late" || STATES.iter().any(|(key, _)| key == only));
    out.push_str(&count_line(rows, Some(only)));
    if facts.get("tasks_unread") == Some(&Value::Bool(true)) {
        out.push_str("<p class=\"sub\">The tasks were not read: each state is as it was last written.</p>");
    }
    // Nobody's first, then his own move, then what is being done by age, oldest first. What was answered in the conversation and
    // what is over stand folded behind them, the newest first.
    let group = |row: &Value| match state(row) { "nobody" => 0, "waits" => 1, "work" | "built" | "stale" => 2, "answered" => 3, "works" => 4, _ => 5 };
    let mut shown: Vec<&Value> = rows.iter().filter(|r| only.is_none_or(|only| if only == "late" { late_row(r, now) } else { state(r) == only })).collect();
    shown.sort_by_cached_key(|r| {
        let at = stamp_epoch(r["at"].as_str().unwrap_or("")).map_or(0, |at| at as i64);
        (group(r), if group(r) < 3 { at } else { -at }, r["id"].as_str().unwrap_or("").to_owned())
    });
    if only.is_some() { return table(out, &shown, zone, now); }
    let over = shown.split_off(shown.partition_point(|r| group(r) < 3));
    table(out, &shown, zone, now);
    for (key, title) in [("answered", "Answered in the conversation"), ("works", "Works"), ("dropped", "Dropped")] {
        let rows: Vec<&Value> = over.iter().copied().filter(|r| state(r) == key).collect();
        if rows.is_empty() { continue; }
        fold_any(out, title, rows.len(), false, |o| {
            table(o, &rows[..rows.len().min(FOLD_ROWS)], zone, now);
            if rows.len() > FOLD_ROWS { let _ = write!(o, "<p><a href=\"/on-you?tab=asked&amp;only={key}\">All {}</a></p>", rows.len()); }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::time::now_epoch;

    #[test]
    fn directive_keeps_its_part_index() {
        let latest = [("one".into(), json!({"id":"one", "state":"work", "gist":"finish the rollout",
            "missing":"B: still testing (task/12)", "parts":[{"what":"A: ready", "task":"task/11"},
                {"what":"B: still testing", "task":"task/12"}, {"what":"C: ready", "task":"task/13"}]}))].into();
        let kept = rows(&latest, &[], |_| false, |_| false);
        let mut out = String::new();
        draw(&mut out, &kept, &Map::new(), None, &Zone::utc(), now_epoch() as i64);
        assert!(out.contains("Parts: A: task/11; B: task/12; C: task/13"), "{out}");
        assert!(out.contains("missing: B: still testing (task/12)") && out.contains(">in work</td>"), "{out}");
    }

    #[test]
    fn an_ask_nobody_holds_past_an_hour_is_late() {
        let now = now_epoch() as i64;
        let row = |state: &str, at: i64| json!({"id": format!("{state}-{at}"), "at": at.to_string(), "state": state});
        let rows = vec![row("nobody", now - 7200), row("nobody", now - 60), row("waits", now - 7200)];
        let old: BTreeMap<String, Value> = [("a".to_owned(), json!({"id": "a", "gist": "a fan to unplug", "state": "waits", "task": "", "ts": (now - LOOKED_S - 60).to_string()}))].into();
        let old = super::rows(&old, &[], |_| false, |_| false);
        assert_eq!((state(&old[0]), tile(&old)["waits"].as_u64(), late(&old, now)), ("stale", Some(0), 0));
        assert_eq!(late(&rows, now), 1, "nobody holds it and he asked it over an hour ago");
        assert_eq!(tile(&rows)["late"], json!(1), "Home's tile must hear what the page shows");
        assert_eq!(tile(&rows)["nobody"], json!(2));
        // The page shows the same number, in a line and for a program, and its press shows the late rows alone.
        let mut out = String::new();
        draw(&mut out, &rows, &Map::new(), Some("late"), &Zone::utc(), now);
        assert!(out.contains(">1 late</a>: nobody has had it for more than an hour") && out.contains("data-asks-late=\"1\""), "{out}");
        assert_eq!(out.matches(">no task</td>").count(), 1, "{out}");
        // An ask answered in its own session is not late, not nobody's and not open: it is folded, the newest first. One that
        // nobody answered is never folded.
        let mut rows: Vec<Value> = (0..101).map(|i| row("answered", now - 7200 - i)).collect();
        rows.push(row("nobody", now - 60));
        assert_eq!((late(&rows, now), tile(&rows)["open"].as_u64()), (0, Some(1)));
        let mut out = String::new();
        draw(&mut out, &rows, &Map::new(), None, &Zone::utc(), now);
        let (open, folded) = out.split_once("<details").expect("one fold");
        assert!(open.contains("101 answered, no task<") && open.contains(">nobody has it</td>") && !open.contains(">answered, no task</td>"), "{out}");
        assert!(folded.contains("Answered in the conversation <small>101</small>") && folded.contains("only=answered\">All 101</a>"), "{out}");
        assert_eq!(folded.matches(">answered, no task</td>").count(), FOLD_ROWS);
    }

    #[test]
    fn a_gist_that_is_only_an_id_stands_on_no_part_of_his_page() {
        let now = now_epoch() as i64;
        let ask = |id: &str, gist: &str, state: &str, at: i64| {
            (id.to_owned(), json!({"id": id, "at": at.to_string(), "records": [format!("{id}-record")], "gist": gist, "state": state, "task": "", "card": ""}))
        };
        // Control: the same shape with a real gist stands, so a filter that dropped every row would not pass either half.
        let latest: BTreeMap<String, Value> = [
            ask("aa0000000001", "799fefd4cb83", "nobody", now - 7200),
            ask("aa0000000002", "mend the ledger status", "nobody", now - 7200),
        ].into_iter().collect();
        let kept = rows(&latest, &[], |_| false, |_| false);
        assert_eq!(kept.len(), 1, "the id-as-gist row must stand nowhere: {kept:?}");
        assert_eq!(kept[0]["gist"], json!("mend the ledger status"));
        // The tile and the late count read the same rows, so neither counts an id as an ask he is owed an answer to:
        // one row stands and is late, where the file holds two.
        let mut out = String::new();
        draw(&mut out, &kept, &Map::new(), None, &Zone::utc(), now);
        assert!(!out.contains("799fefd4cb83"), "a bare id must not be printed as the ask: {out}");
        assert!(out.contains("mend the ledger status"), "{out}");
        let tile = tile(&kept);
        assert_eq!((tile["nobody"].as_u64(), tile["late"].as_u64()), (Some(1), Some(1)), "the tile counts the row the file holds, not the one it hides: {tile}");
    }

    #[test]
    fn an_ask_in_work_whose_gist_is_only_an_id_stands_by_the_words_of_its_task() {
        let now = now_epoch() as i64;
        let tasks = [json!({"id": "task/7", "title": "mend the ledger status"})];
        let worked: BTreeMap<String, Value> = [("aa0000000003".to_owned(), json!({"id": "aa0000000003", "at": (now - 7200).to_string(), "records": ["aa0000000003-record"], "gist": "799fefd4cb83", "state": "nobody", "task": "task/7", "card": ""}))].into();
        let kept = rows(&worked, &tasks, |_| false, |_| false);
        assert_eq!(kept.len(), 1, "an ask in work whose gist is only an id left the page: {kept:?}");
        assert_eq!(state(&kept[0]), "work", "the open task gives the row its state: {kept:?}");
        assert_eq!(kept[0]["gist"], json!("mend the ledger status"), "the task's words stand where the id stood: {kept:?}");
        // The counts hear it, and the id is still not printed as the ask.
        let mut out = String::new();
        draw(&mut out, &kept, &Map::new(), None, &Zone::utc(), now);
        assert!(out.contains("mend the ledger status") && out.contains(">in work</td>") && out.contains("task/7"), "{out}");
        assert!(!out.contains("799fefd4cb83"), "a bare id must not be printed as the ask: {out}");
        let tile = tile(&kept);
        assert_eq!(tile["open"].as_u64(), Some(1), "the counts must hear the ask in work: {tile}");
    }
}
