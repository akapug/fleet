
use crate::chat::err_json;
use crate::pages_b2::qenc;
use crate::press::{form, END};
use crate::registry::post::PROJECTS_RULE;
use crate::render::{esc, local_time_tag};
use fleetd_chat::fleets::{Shared, OWNER};
use fleetd_chat::shared_rooms::kept_as;
use fleetd_infra::time::{UtcTimestamp, Zone};
use fleetd_room::{Answer, Caller, Entry, Fact, Op, Page, Refusal, Reply, RuleSet, RULES};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// The tab's word in the address, as `/projects?project=x&tab=rules` asks for it.
pub(crate) const TAB: &str = "rules";
/// The most recent changes one draw shows.
const CHANGES: usize = 20;
/// So many are read, so that the last change of a rule that was not changed lately is found too.
const READ: u64 = 200;
/// What the row says where he gave no reason; the page then says none.
const NO_REASON: &str = "changed in House rules";
pub(crate) const OWNERS_ALONE: &str = "Only an owner of the project may change a rule.";
const CHANGED_SINCE: &str = "This was changed again since. Load the page again.";
/// Of the choices of `who_may_call` the one that names people.
const NAMED: &str = "named";

/// A rule as a person sets it: the question, and for each value what it means and what then happens.
struct Asks { rule: &'static str, asks: &'static str, choices: &'static [(&'static str, &'static str, &'static str)] }

const ASKS: &[Asks] = &[
    Asks { rule: "who_may_call", asks: "Who may call the agents here", choices: &[
        ("members", "Everybody in the project, and their agents", ""), ("admins", "The project's owners and admins", ""), ("owner", "Only the project's owner", ""),
        ("nobody", "Nobody", "An answer to an agent's own question still reaches it."), (NAMED, "Only the people picked below", "")] },
    Asks { rule: "other_calls", asks: "How often others may call an agent", choices: &[("none", "No ceiling", ""), ("day", "Per day", "Everyone except the agent's owner shares this limit."), ("week", "Per week", "Everyone except the agent's owner shares this limit.")] },
    Asks { rule: "agent_calls_in_a_row", asks: "How often agents may call one another before a person speaks", choices: &[("0", "Never", ""), ("6", "6 times", ""), ("20", "20 times", "For long work among agents. Each call costs what a question of yours costs.")] },
    Asks { rule: "thread_reply", asks: "When a person replies in a thread and names nobody", choices: &[("last_agent", "The agent that spoke last in the thread is called", ""), ("named_only", "Nobody is called", "An agent hears only a message that names it.")] },
    Asks { rule: "call_ends_after_hours", asks: "How long a call waits for its answer", choices: &[
        ("24", "One day", "Then it is over, and a line says so. Nobody is called by that line."), ("168", "One week", "Then it is over, and a line says so."), ("720", "30 days", "Then it is over, and a line says so."), ("0", "As long as it takes", "It waits until the agent answers.")] },
    Asks { rule: "team_decision", asks: "How a room decides a vote", choices: &[
        ("one", "Whoever asks decides", "The one who asked for the vote decides it by their own choice."), ("majority", "Most of us decide", "A choice wins when more than half of those who may vote made it."), ("unanimous", "All of us must agree", "A choice wins only when everybody who may vote made it.")] },
];

fn asks(rule: &str) -> Option<&'static Asks> { ASKS.iter().find(|asks| asks.rule == rule) }

/// Who has the page before him or presses on it, and those of the project who may write there, by their ids.
pub(crate) struct Reader<'a> { pub me: &'a Caller, pub people: &'a BTreeMap<String, String>, pub writers: &'a [String] }

/// Whether the address asks for this tab.
pub(crate) fn asked(query: &Map<String, Value>) -> bool {
    query.get("tab").and_then(Value::as_str) == Some(TAB)
}

/// One change of a rule, as its row says it: whose, when, and what it was before and why.
struct Change {
    id: String,
    rule: String,
    from: String,
    to: String,
    reason: String,
    by: String,
    at: u64,
}

impl Change {
    /// None for a row that is not about a rule: the tab shows those alone.
    fn of(entry: &Entry) -> Option<Self> {
        match entry.adds.body.as_ref() {
            Some(Fact::Rule { rule, from, to, reason, .. }) => Some(Self {
                id: entry.id.clone(),
                rule: rule.clone(),
                from: from.clone(),
                to: to.clone(),
                reason: Some(reason.clone()).filter(|why| why != NO_REASON).unwrap_or_default(),
                by: if entry.actor.name.is_empty() { entry.actor.id.clone() } else { entry.actor.name.clone() },
                at: entry.at,
            }),
            _ => None,
        }
    }
}

/// The home's projects are slugs (`store.rs:218` slugs each configured project, and its own map is keyed by that slug,
/// `shared_rooms.rs:402`), so a name of its own is compared by its slug: a project called `My.Shop` is kept under
/// `my-shop`. The home's own list cannot tell two of the registry's projects apart when their slugs come to one —
/// its map is already keyed by the slug — so the registry's own names decide, as `chat/visitor.rs:97` takes them and
/// `:102` says of neither where two projects have one name.
pub(crate) fn keeps(shared: Option<&Arc<Shared>>, global: &Path, project: &str) -> bool { kept(shared, global, project).is_some() }

/// Under which name the home keeps this project, by its key in the registry or by its name.
fn kept(shared: Option<&Arc<Shared>>, global: &Path, project: &str) -> Option<String> {
    let projects = fleetd_chat::owner_cards::registered_projects(global)?;
    let slug = kept_as(&projects, &key_of(&projects, project)?)?;
    shared?.home.projects().iter().any(|kept| fleetd_chat::store::slug(kept) == slug).then_some(slug)
}

/// The project's key in the registry, asked for by the key or by the name it gives itself; none where two come to that name.
pub(crate) fn key_of(projects: &Map<String, Value>, project: &str) -> Option<String> {
    if projects.contains_key(project) { return Some(project.to_owned()); }
    let slug = fleetd_chat::store::slug(project);
    projects.keys().find(|key| kept_as(projects, key).as_deref() == Some(slug.as_str())).cloned()
}

/// The rules of `project` as the bound home holds them, and the changes to them, newest first. The error is what the page says
/// where the home did not read; no rule value is invented for it.
fn read(shared: Option<&Arc<Shared>>, global: &Path, project: &str, me: &Caller) -> Result<(RuleSet, Vec<Change>), String> {
    let none = || "this Fleet keeps no room for this project".to_owned();
    let (shared, kept) = (shared.ok_or_else(none)?, kept(shared, global, project).ok_or_else(none)?);
    match shared.ask(&kept, me, Op::RuleBook(Page { limit: Some(READ), from: None })) {
        // The home's page comes oldest first (rules.rs reverses the back-window).
        Ok(Reply::Said(Answer::RuleBook { rules, changes })) => Ok((rules, changes.rows.iter().rev().filter_map(Change::of).collect())),
        Ok(Reply::Said(Answer::No(why))) => Err(unreadable(&why).to_owned()),
        Ok(_) | Err(_) => Err("it did not answer".to_owned()),
    }
}

/// What a home's refusal says of a read it would not make, in plain words.
fn unreadable(why: &Refusal) -> &'static str {
    match why {
        Refusal::NotFound => "this Fleet keeps no room for this project",
        Refusal::SignIn => "you are not signed in there",
        // The home is older than the rules the project was last decided under (types.rs:1342): a newer Fleet keeps it.
        Refusal::NewerRules => "a newer Fleet keeps this project's rules",
        // The client asking is older than these rules answer (types.rs:1344).
        Refusal::TooOld => "this page is older than these rules",
        _ => "it did not answer",
    }
}

/// The tab's HTML: each rule as it stands, with its last change, and under them every change with who made it and why. `may`:
/// he changes them here; everybody else of the project reads the same.
pub(crate) fn draw(shared: Option<&Arc<Shared>>, global: &Path, project: &str, reader: &Reader<'_>, may: bool) -> String {
    let project_q = qenc(project);
    // Of the owner's pages somebody else has his chat alone.
    let first = if reader.me.id == OWNER { format!(r#"<a href="/projects?project={project_q}">This project</a>"#) } else { r#"<a href="/chat">Chat</a>"#.to_owned() };
    let head = format!(r#"<h2 id="rules">House rules <small>{}</small></h2><p class="sub">{first} · <a href="/projects?project={project_q}&amp;tab={TAB}" aria-current="page">Rules</a></p>"#, esc(project));
    let (rules, changes) = match read(shared, global, project, reader.me) {
        Ok(read) => read,
        Err(why) => return format!(r#"<section class="panel proj" data-view="projects">{head}<p class="notice warn">The rules cannot be read now: {}.</p></section>"#, esc(&why)),
    };
    let known: String = RULES.iter().map(|rule| one(project, rule.name, rules.value(rule), changes.iter().find(|c| c.rule == rule.name), reader, may)).collect();
    // A rule newer than these names is drawn under its own name and the words the home wrote, never a word of ours.
    let newer = rules.values.iter().filter(|(name, _)| !RULES.iter().any(|rule| rule.name == name.as_str()));
    let newer: String = newer.map(|(name, value)| one(project, name, value, changes.iter().find(|c| c.rule == *name), reader, false)).collect();
    let every = if changes.is_empty() { r#"<p class="sub">Nothing has changed.</p>"#.to_owned() } else {
        let lines: String = changes.iter().take(CHANGES).map(|c| format!("<li>{}, {}: {}: {}</li>", at(c), esc(&c.by), esc(&label(&c.rule)), became(c, reader))).collect();
        format!("<details><summary>Every change</summary><ul>{lines}</ul></details>")
    };
    let who = if may { "" } else { OWNERS_ALONE };
    format!(r#"<section class="panel proj" data-view="projects">{head}<p class="sub">A change holds at once. {who}</p>{known}{newer}{every}</section>"#)
}

/// One rule: the question, how it stands, and for whoever may change it the form and the way back.
fn one(project: &str, name: &str, value: &str, last: Option<&Change>, reader: &Reader<'_>, may: bool) -> String {
    let seen = asks(name).and_then(|asks| asks.choices.iter().find(|(word, ..)| *word == choice_of(name, value))).map_or("", |(.., seen)| *seen);
    let seen = if seen.is_empty() { String::new() } else { format!(r#"<p class="sub">{}</p>"#, esc(seen)) };
    let stands = match asks(name).filter(|_| may) {
        None => format!("<p><b>{}</b></p>{seen}", esc(&word(name, value, reader))),
        Some(asks) => {
            let now = choice_of(name, value);
            let mut options: String = asks.choices.iter().map(|(word, says, _)| format!(r#"<option value="{word}"{}>{}</option>"#, if *word == now { " selected" } else { "" }, esc(says))).collect();
            // A value the site has no words for stands as it is.
            if !asks.choices.iter().any(|(word, ..)| *word == now) { options += &format!(r#"<option value="{}" selected>{}</option>"#, esc(now), esc(&word(name, value, reader))); }
            let more = match name {
                "other_calls" => format!(r#"<label class="calls">Calls per agent<input name="count" type="number" min="1" inputmode="numeric" value="{}"></label>"#, esc(value.split_once(':').map_or("", |(_, n)| n))),
                "who_may_call" => {
                    let picked = fleetd_room::named_people(value).unwrap_or_default();
                    let gone: String = picked.iter().filter(|id| !reader.writers.contains(id)).map(|id| format!(r#"<p class="sub">{} can no longer write here.</p>"#, esc(name_of(id, reader)))).collect();
                    let boxes: String = reader.writers.iter().map(|id| format!(r#"<label class="tick"><input type="checkbox" name="people.{}"{}> {}</label>"#, esc(id), if picked.contains(id) { " checked" } else { "" }, esc(name_of(id, reader)))).collect();
                    format!(r#"<div class="who">{boxes}{gone}</div>"#)
                }
                _ => String::new(),
            };
            format!(r#"{}<label><select name="value" aria-label="{}">{options}</select></label>{more}{seen}<label><input name="why" maxlength="500" placeholder="Why? (not needed)" aria-label="Why: {}"></label><button data-busy="Saving…">Save</button>{END}"#,
                form(PROJECTS_RULE, &format!("rule-{name}"), &json!({"project": project, "rule": name, "was": value})), esc(asks.asks), esc(asks.asks))
        }
    };
    let last = last.map_or_else(String::new, |c| {
        let back = if may && c.to == value { format!(r#"{}<button data-busy="Putting back…">Put back</button>{END}"#, form(PROJECTS_RULE, &format!("back-{name}"), &json!({"project": project, "rule": name, "put_back": c.id}))) } else { String::new() };
        format!(r#"<p class="sub">Changed by {}, {}, {}</p>{back}"#, esc(&c.by), at(c), became(c, reader))
    });
    format!(r#"<section class="rule" data-rule="{}"><h3>{}</h3>{stands}{last}</section>"#, esc(name), esc(&label(name)))
}

fn became(change: &Change, reader: &Reader<'_>) -> String {
    let why = if change.reason.is_empty() { String::new() } else { format!(", because: {}", esc(&change.reason)) };
    format!("from \u{201c}{}\u{201d} to \u{201c}{}\u{201d}{why}", esc(&word(&change.rule, &change.from, reader)), esc(&word(&change.rule, &change.to, reader)))
}

/// Our own finished `<time>` tag, or plain words.
fn at(change: &Change) -> String { UtcTimestamp::from_unix_parts((change.at / 1000) as i64, 0).map_or_else(|| "a day that does not read".to_owned(), |at| local_time_tag(at, &Zone::local())) }

fn name_of<'a>(id: &'a str, reader: &'a Reader<'_>) -> &'a str {
    reader.people.get(id).map_or_else(|| if fleetd_infra::people_list::is_id(id) { "Somebody who left" } else { id }, String::as_str)
}

/// The words a rule is named by. A rule these names do not know keeps its own name, never a word invented for it.
fn label(name: &str) -> String { asks(name).map_or(name, |asks| asks.asks).to_owned() }

/// Which of the choices this value is one of: a limit by its period, named people by that word.
fn choice_of<'v>(name: &str, value: &'v str) -> &'v str {
    match (name, value.split_once(':')) { ("other_calls", Some((period, _))) => period, ("who_may_call", Some((NAMED, _))) => NAMED, _ => value }
}

/// What a rule's value allows, in words. A value these words do not cover stands as the home wrote it.
fn word(name: &str, value: &str, reader: &Reader<'_>) -> String {
    if let Some(ids) = fleetd_room::named_people(value).filter(|_| name == "who_may_call") { return ids.iter().map(|id| name_of(id, reader)).collect::<Vec<_>>().join(", "); }
    if let Some((_, says, _)) = asks(name).and_then(|asks| asks.choices.iter().find(|(word, ..)| *word == value)) { return (*says).to_owned(); }
    match (name, value) {
        ("who_may_call", "everyone") => "Everybody in the room, guests too".to_owned(),
        ("other_calls", v) => match v.split_once(':') {
            Some(("day", n)) => count(n, "call", "calls", "a day"),
            Some(("week", n)) => count(n, "call", "calls", "a week"),
            _ => v.to_owned(),
        },
        ("agent_calls_in_a_row", v) => count(v, "time", "times", ""),
        ("call_ends_after_hours", v) => count(v, "hour", "hours", ""),
        _ => value.to_owned(),
    }
}

/// A number with its word, in the singular or the plural as it is: the `s` sits on the word alone, never on the whole
/// phrase. The last part is empty where none stands.
fn count(digits: &str, one: &'static str, many: &'static str, tail: &'static str) -> String {
    let n = match digits.parse::<u32>() {
        Ok(1) => format!("1 {one}"),
        Ok(n) => format!("{n} {many}"),
        // A digit that is no number stands as the home wrote it, never as a count.
        Err(_) => return digits.to_owned(),
    };
    format!("{n} {tail}").trim().to_owned()
}

/// A press on the tab: one rule to another value, with why, or its last change taken back. Whether he may, the caller looked at,
/// and the home judges him again. The value to go back to comes from the book, never from what was sent, and only the rule's
/// latest change is taken back.
pub(crate) fn press(shared: &Arc<Shared>, global: &Path, project: &str, reader: &Reader<'_>, sent: &Map<String, Value>) -> (u16, Value) {
    let field = |key: &str| sent.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("");
    let Some(rule) = RULES.iter().find(|rule| rule.name == field("rule")) else { return err_json(400, "There is no such rule.") };
    let (rules, changes) = match read(Some(shared), global, project, reader.me) { Ok(read) => read, Err(why) => return err_json(503, format!("The rules cannot be read now: {why}. Nothing was set.")) };
    let now = rules.value(rule);
    let last = changes.iter().find(|change| change.rule == rule.name);
    let (value, reason) = if !field("put_back").is_empty() {
        let Some(last) = last.filter(|last| last.id == field("put_back") && last.to == now) else { return err_json(409, CHANGED_SINCE) };
        (last.from.clone(), "put back".to_owned())
    } else {
        if field("was") != now { return err_json(409, CHANGED_SINCE); }
        let value = match (rule.name, field("value")) {
            ("who_may_call", NAMED) => {
                let picked: Vec<&String> = sent.get("people").and_then(Value::as_object).into_iter().flatten().filter(|(_, on)| **on == Value::Bool(true)).map(|(id, _)| id).collect();
                if picked.is_empty() || picked.iter().any(|id| !reader.writers.contains(id)) { return err_json(400, "Pick at least one person who can write in this project."); }
                format!("{NAMED}:{}", json!(picked))
            }
            ("other_calls", period @ ("day" | "week")) => {
                let count = sent.get("count").map(|n| n.as_str().map_or_else(|| n.to_string(), str::to_owned)).unwrap_or_default();
                if !count.parse::<u32>().is_ok_and(|n| n > 0) { return err_json(400, "Enter a whole number from 1 up."); }
                format!("{period}:{count}")
            }
            (_, value) => value.to_owned(),
        };
        if value == now { return err_json(400, "It stands so already. Nothing was changed."); }
        (value, Some(field("why")).filter(|why| !why.is_empty()).unwrap_or(NO_REASON).chars().take(500).collect())
    };
    let (Some(kept), Ok(request_id)) = (kept(Some(shared), global, project), Shared::fresh()) else { return err_json(503, "The rules cannot be read now. Nothing was set.") };
    match shared.ask(&kept, reader.me, Op::SetRule { request_id, rule: rule.name.to_owned(), value: value.clone(), reason }) {
        Ok(Reply::New(_) | Reply::Said(Answer::Repeat(_))) => (200, json!({"ok": true, "said": format!("Saved: {}.", word(rule.name, &value, reader)), "rule": rule.name, "value": value})),
        // Whom the rules do not let change one, they answer as if there were no such thing.
        Ok(Reply::Said(Answer::No(Refusal::NotFound))) => err_json(403, OWNERS_ALONE),
        Ok(Reply::Said(Answer::No(Refusal::Bad(why)))) => err_json(400, why),
        Ok(Reply::Said(Answer::No(why))) => err_json(503, format!("Not set: {}.", unreadable(&why))),
        _ => err_json(503, "The room did not answer. Look here again before pressing twice."),
    }
}
