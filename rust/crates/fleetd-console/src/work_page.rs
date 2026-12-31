
use crate::backing::PageData;
use crate::home_work::{being_worked_on, ledger_of, task_stage, STAGES};
use crate::look::{sheet, swatch, tab_on};
use crate::look_supply::{facts, folded, Fact};
use crate::pages_b2::{arr_field, bopt, fopt, now_epoch, qenc, qv, row_window, same_cli, sopt, sv, val_str};
use crate::render::{ago_words, esc};
use crate::settings::ConsoleSettings;
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::time::{UtcTimestamp, Zone};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(crate) const TABS: &[(&str, &str)] = &[("now", "Now"), ("byproject", "By project"), ("all", "All tasks"), ("take", "Who can take it"), ("unify", "Unify")];
const QUIET_S: f64 = 7.0 * 86_400.0;
const FIRST_SHOWN: usize = 12;
const PROJECTS_SHOWN: usize = 10;
const ROWS_A_PAGE: usize = 15;
/// A row of "Who can take it" is four lines high on a phone, so fewer of them fill it.
const TAKE_ROWS_A_PAGE: usize = 12;

/// The open tasks a Work read holds, or `None` when neither `tasks` nor `rows` is an array.
pub(crate) fn open_rows_opt(data: &PageData) -> Option<&[Value]> {
    let doc = data.facts.get("document").and_then(Value::as_object).unwrap_or(&data.facts);
    ["tasks", "rows"].iter().find_map(|k| doc.get(*k).and_then(Value::as_array)).map(Vec::as_slice)
}

/// The open tasks a Work read holds: under `tasks` from the task record, under `rows` from the live task list.
pub(crate) fn open_rows(data: &PageData) -> &[Value] { open_rows_opt(data).unwrap_or(&[]) }

pub(crate) fn draw(data: &PageData, door: Option<&str>, query: &Map<String, Value>, settings: &ConsoleSettings, signed_in: bool) -> String {
    let work_default = settings.work_default.as_str();
    let doc = data.facts.get("document").and_then(Value::as_object).unwrap_or(&data.facts);
    // A filter with no tab named is a question about the whole list.
    let filtered = ["q", "label", "project", "state", "priority", "owner", "quiet", "page"].iter().any(|k| !qv(query, k).is_empty());
    let on = if qv(query, "tab").is_empty() && filtered { "all" } else { tab_on(TABS, query) };
    let head = crate::navplan::strip_on("work", crate::navplan::Here { route: "/work", on: Some(on), ..Default::default() }, true);
    let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("");
    // The unify tab draws the tracker and nothing else, so a task list that did not read does not stand in its place.
    if !matches!(text("state"), "" | "ok") && on != "unify" {
        return format!(r#"<section class="panel" data-view="work">{head}<p class="notice warn">{}: {}</p>{}</section>"#, esc(text("state")), esc(text("why")), same_cli(&["fab task list --all-projects"]));
    }
    let rows = open_rows(data);
    let health = health_line_html(&data.facts, qv(query, "project"));
    let body = match on {
        // The unify tracker is the owner's private tracker: a visitor who has not signed in gets only the sign-in line.
        "unify" if !signed_in => format!(r#"<p class="sub">{}</p>"#, crate::signed::SIGN_IN),
        // The unify tracker reads by itself, so this tab stands when the task list does not.
        "unify" => unify_tab(data.facts.get("unify"), &crate::render::display_zone(settings)),
        "byproject" => projects_tab(rows),
        "all" => all_tab(rows, door, query, work_default),
        "take" => take_tab(data, query),
        // One task was asked for: his list of changes to take out stays on Work's own first tab, one press away.
        _ if !qv(query, "task").is_empty() || !qv(query, "force").is_empty() =>
            format!("{}{}", if crate::veto::draw_section(&data.facts, door).is_empty() { "" } else { r#"<p><a class="lone" href="/work">Changes you can take out</a></p>"# }, now_tab(rows, door, work_default, &health)),
        _ => format!("{}{}", crate::veto::draw_section(&data.facts, door), now_tab(rows, door, work_default, &health)),
    };
    let notes: String = doc.get("notes").and_then(Value::as_array).into_iter().flatten().map(|n| {
        let said = val_str(n);
        format!(r#"<p class="{}">{}</p>"#, if said.contains("UNKNOWN") { "notice warn" } else { "notice" }, esc(&said))
    }).collect();
    // No project of the fleet's own lists here: nothing is said of them, or of its code.
    let own = gate_projects(doc);
    let gate = doc.get("gate").and_then(Value::as_u64).map_or_else(|| "how many are on the ledgers fleet counts did not read".to_owned(), |g| own_list_words(g, &own));
    let gate = if own.is_empty() { String::new() } else { format!(" {gate};") };
    let age = doc.get("read_at").and_then(Value::as_f64).map_or_else(|| "read time unknown".into(), |at| format!("read {} ago", ago_words((now_epoch() - at).max(0.0) as i64)));
    let foot = if data.state == "unknown" {
        format!(r#"<p class="notice warn">The task list did not read: {}.</p>"#, esc(data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("no reason was given")))
    } else { format!(
        r#"<p class="sub">{};{gate} {age}. Closed tasks are not in this list; branches are on <a href="/lanes">Branches</a>, lands on <a href="/landed">Landed</a>.</p>"#,
        // The first tab has said the whole number once, in its top row.
        if on == "now" { "Every project is counted".to_owned() } else { format!("{} open tasks in every project", rows.len()) },
    ) };
    let top_health = if matches!(on, "now" | "unify") { "" } else { health.as_str() };
    // The reach check's count is for whoever builds fleet: folded at the foot.
    let dead_parts = match dead_parts_line(&data.facts) { line if line.is_empty() || own.is_empty() => String::new(), line => folded("How much of fleet's code is never run", &line) };
    format!(r#"<section class="panel" data-view="work">{head}{top_health}{}{notes}{foot}{dead_parts}{}</section>"#, sheet(on, &body), same_cli(&["fab task list --all-projects", "fab task show ID", "fab task health"]))
}

pub(crate) fn health_fact(read: &crate::home_work::TaskHealth) -> Value {
    let snap = match read() {
        Ok(snap) => snap,
        Err(why) => return serde_json::json!({"state": "unknown", "why": why}),
    };
    let lines: Vec<String> = snap
        .by_project
        .iter()
        .map(|(name, fig)| fleetd_tasks::health::line(name, fig))
        .collect();
    let old = |fig| fleetd_tasks::health::old_line(fig).unwrap_or_default();
    serde_json::json!({
        "state": "ok",
        "scope": "all projects",
        "line": fleetd_tasks::health::line("all projects", &snap.all),
        "lines": lines,
        "old": old(&snap.all),
        "old_lines": snap.by_project.iter().map(|(_, fig)| old(fig)).collect::<Vec<_>>(),
    })
}

pub(crate) fn health_line_html(facts: &Map<String, Value>, project: &str) -> String {
    let Some(h) = facts.get("task_health") else { return String::new() };
    match h.get("state").and_then(Value::as_str) {
        Some("ok") => {
            let head = format!("{project}: ");
            let (line, old) = if project.is_empty() { (h.get("line"), h.get("old")) } else {
                let at = h.get("lines").and_then(Value::as_array).and_then(|l| l.iter().position(|l| l.as_str().is_some_and(|l| l.starts_with(&head))));
                at.map_or((None, None), |i| (h["lines"].get(i), h["old_lines"].get(i)))
            };
            let line = line.and_then(Value::as_str).map_or_else(|| if project.is_empty() { String::new() } else { fleetd_tasks::health::line(project, &Default::default()) }, str::to_owned);
            [line.as_str(), old.and_then(Value::as_str).unwrap_or("")].into_iter().filter(|s| !s.is_empty())
                .map(|s| format!(r#"<p class="sub task-health">{}</p>"#, esc(s))).collect()
        }
        _ => {
            let why = h.get("why").and_then(Value::as_str).unwrap_or("task health did not read");
            format!(r#"<p class="notice warn">Task health did not read: {}.</p>"#, esc(why))
        }
    }
}

pub(crate) fn burndown_health_html(facts: &Map<String, Value>, project: &str) -> String {
    let lines = facts.get("task_health").and_then(|h| h.get("lines")).and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(|line| format!("<li>{}</li>", esc(line))).collect::<String>();
    let each = if lines.is_empty() || !project.is_empty() { String::new() } else { folded("Each project", &format!("<ul>{lines}</ul>")) };
    health_line_html(facts, project) + &each
}

fn dead_parts_line(facts: &Map<String, Value>) -> String {
    let dp = match facts.get("dead_parts") { Some(v) => v, None => return String::new() };
    match dp.get("state").and_then(Value::as_str) {
        Some("ok") => {
            let count = dp.get("count").and_then(Value::as_u64).unwrap_or(0);
            let sizes: Vec<u64> = dp.get("largest").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|p| p.get("lines").and_then(Value::as_u64)).filter(|l| *l > 0).collect();
            let size = match sizes.len() {
                0 => String::new(),
                1 => format!(", the largest has {} lines", crate::rainbow_compact::grouped(sizes[0])),
                n => format!(", the largest {n} hold {} lines together", crate::rainbow_compact::grouped(sizes.iter().sum())),
            };
            let head = dp.get("head").and_then(Value::as_str).map(|h| format!(", judged at {}", h.chars().take(12).collect::<String>())).unwrap_or_default();
            format!(r#"<p class="sub">{count} parts of fleet's code are never run{size}{head}.</p>"#)
        }
        Some("none") => format!(r#"<p class="sub">No count yet of fleet's code that nothing runs: {}.</p>"#, esc(dp.get("why").and_then(Value::as_str).unwrap_or("no count was taken"))),
        _ => {
            let why = dp.get("why").and_then(Value::as_str).unwrap_or("the count did not read");
            format!(r#"<p class="notice warn">Fleet's code that nothing runs was not counted: {why}.</p>"#)
        }
    }
}

fn moved(r: &Value) -> Option<f64> { fopt(r, "updated_at") }
/// The record's own answer: a row written "UNOWNED" or "-" has no owner, in the counts as in the list.
fn owner(r: &Value) -> &str { r.as_object().map_or("", fleetd_tasks::record::owner_of) }
/// Beside the count of tasks nobody owns: one of them that somebody stopped on purpose is not free to take.
fn free_note(rows: &[Value]) -> String {
    match rows.iter().filter(|r| owner(r).is_empty() && task_stage(r) == "held").count() { 0 => "free to take".into(), n => format!("free to take, but {n} on hold") }
}
fn priority(r: &Value) -> &str { match sv(r, "priority") { "" => "none", p => p } }
fn quiet(r: &Value, now: f64) -> bool { task_stage(r) == "building" && moved(r).is_some_and(|at| now - at > QUIET_S) }
fn age_words(r: &Value, now: f64) -> String { moved(r).map_or_else(|| "age unknown".into(), |at| format!("{} ago", ago_words((now - at).max(0.0) as i64))) }
fn stage_word(key: &str) -> &'static str { STAGES.iter().find(|(k, _)| *k == key).map_or("State not read", |(_, word)| *word) }

/// By where it stands (being worked on first, abandoned last), then priority, then the newest move.
fn order(a: &Value, b: &Value) -> std::cmp::Ordering {
    let at = |r: &Value| { let on = task_stage(r); STAGES.iter().position(|(k, _)| *k == on).unwrap_or(STAGES.len()) };
    at(a).cmp(&at(b)).then_with(|| priority(a).cmp(priority(b))).then_with(|| moved(b).unwrap_or(0.0).total_cmp(&moved(a).unwrap_or(0.0)))
}

type Counts = (usize, usize, usize);

fn now_tab(rows: &[Value], door: Option<&str>, work_default: &str, health: &str) -> String {
    let now = now_epoch();
    let count = |f: &dyn Fn(&Value) -> bool| rows.iter().filter(|r| f(r)).count() as u64;
    let building = |r: &Value| task_stage(r) == "building";
    let undated = count(&|r| building(r) && moved(r).is_none());
    let unread = count(&|r| task_stage(r) == "unread");
    let abandoned = count(&|r| task_stage(r) == "abandoned");
    let held = count(&|r| task_stage(r) == "held");
    let fact = |label, n, note: String, find: &str, warn| Fact { label, value: Some(n), note, href: format!("/work?tab=all&{find}"), warn };
    let on_hold = (held > 0).then(|| fact("on hold", held, "somebody stopped them on purpose".into(), "state=held", false));
    let numbers = if health.is_empty() {
        facts(&[
            fact("being worked on", being_worked_on(rows) as u64, if unread > 0 { format!("of {} open; {unread} more whose state did not read", rows.len()) } else { format!("of {} open", rows.len()) }, "state=building", false),
            fact("quiet over 7 days", count(&|r| quiet(r, now)), if undated > 0 { format!("of those; {undated} more of unknown age") } else { "of those".into() }, "quiet=1", true),
            fact("abandoned", abandoned, "nobody has spoken for them lately".into(), "state=abandoned", true),
            fact("nobody owns", count(&|r| owner(r).is_empty()), free_note(rows), "owner=none", false),
        ].into_iter().chain(on_hold).collect::<Vec<_>>())
    } else {
        // The task-health line already states open and quiet counts from one function, so it stands in the
        // repeated tiles' place inside the top row rather than pushing the page down above it.
        let doing_note = match (abandoned, unread) {
            (0, 0) => "in progress now".into(),
            (a, 0) => format!("{a} abandoned"),
            (0, u) => format!("{u} whose state did not read"),
            (a, u) => format!("{a} abandoned; {u} state not read"),
        };
        let rest = facts(&[
            fact("being worked on", being_worked_on(rows) as u64, doing_note, "state=building", false),
            fact("nobody owns", count(&|r| owner(r).is_empty()), free_note(rows), "owner=none", false),
        ].into_iter().chain(on_hold).collect::<Vec<_>>());
        rest.replacen(r#"<div class="facts">"#, &format!(r#"<div class="facts"><div class="fact health">{health}</div>"#), 1)
    };
    if rows.is_empty() { return format!(r#"{numbers}<p class="sub">No open task in any project.</p>"#); }
    // The P0s, then what else is worked on, as far as one screen goes.
    let (mut urgent, mut others): (Vec<&Value>, Vec<&Value>) = rows.iter().partition(|r| priority(r) == "P0");
    let p0 = urgent.len();
    urgent.sort_by(|a, b| order(a, b));
    others.sort_by(|a, b| order(a, b));
    urgent.extend(others.into_iter().take(FIRST_SHOWN.saturating_sub(p0)));
    let lines: String = urgent.iter().take(FIRST_SHOWN).map(|r| task_line(r, door, now, named(rows), work_default)).collect();
    let more = if p0 > FIRST_SHOWN { format!(r#"<a href="/work?tab=all&amp;priority=P0">{} more P0</a>"#, p0 - FIRST_SHOWN) }
        else { r#"<a href="/work?tab=all">all open tasks</a>"#.to_owned() };
    let urgent_html = format!(r#"<h2>Most urgent <small>{p0} marked P0, the highest priority</small></h2>{}<p class="sub">{more}</p>"#, task_table(&lines, named(rows)));
    if !named(rows) { return format!("{numbers}{urgent_html}"); }
    // Beside the tasks where there is room for both; a phone has the tab instead (console_supply.css .aside).
    let projects = by_project(rows);
    let first = &projects[..projects.len().min(PROJECTS_SHOWN)];
    let rest = match projects.len() - first.len() { 0 => String::new(), n => format!(r#"<p class="sub"><a class="lone" href="/work?tab=byproject">{n} more project{}</a></p>"#, if n == 1 { "" } else { "s" }) };
    format!(r#"{numbers}<div class="two"><div>{urgent_html}</div><div class="aside"><h2>Projects with open tasks <small>{}</small></h2>{}{rest}</div></div>"#, projects.len(), projects_table(first))
}

fn projects_tab(rows: &[Value]) -> String {
    let projects = by_project(rows);
    if projects.is_empty() { return r#"<p class="sub">No open task in any project.</p>"#.into(); }
    format!(r#"<p class="sub">{} project{} with open tasks, those worked on first.</p>{}"#, projects.len(), if projects.len() == 1 { "" } else { "s" }, projects_table(&projects))
}

/// Every project's open tasks: being worked on, other open, abandoned. The busiest project first.
fn by_project(rows: &[Value]) -> Vec<(String, Counts)> {
    let mut by: BTreeMap<String, Counts> = BTreeMap::new();
    for r in rows {
        let e = by.entry(ledger_of(r)).or_default();
        match task_stage(r) { "building" => e.0 += 1, "abandoned" => e.2 += 1, _ => e.1 += 1 }
    }
    let mut projects: Vec<(String, Counts)> = by.into_iter().collect();
    projects.sort_by(|(a, x), (b, y)| (y.0, y.1).cmp(&(x.0, x.1)).then_with(|| a.cmp(b)));
    projects
}

fn projects_table(some: &[(String, Counts)]) -> String {
    let lines: String = some.iter().map(|(p, (doing, other, left))| format!(
        r#"<tr><td><a href="/work?tab=all&amp;project={}">{}</a></td><td data-l="Working" class="num">{doing}</td><td data-l="Other open" class="num">{other}</td><td data-l="Abandoned" class="num">{left}</td></tr>"#, qenc(p), esc(p),
    )).collect();
    format!(r#"<div class="scroll"><table class="cols labelled projects"><thead><tr><th>Project</th><th class="num">Working</th><th class="num">Other open</th><th class="num">Abandoned</th></tr></thead><tbody>{lines}</tbody></table></div>"#)
}

/// Tasks that name no project need no column of dashes.
fn named(rows: &[Value]) -> bool { rows.iter().any(|r| !sv(r, "project").is_empty()) }

fn task_table(lines: &str, by_project: bool) -> String {
    let project = if by_project { "<th>Project</th>" } else { "" };
    format!(r#"<div class="scroll"><table class="cols labelled line"><thead><tr><th>What</th><th>Who</th>{project}<th>State</th><th>Last touched</th></tr></thead><tbody>{lines}</tbody></table></div>"#)
}

/// The owner's own forms for a task, pressed on the hub alone. A row that carries a verdict or a successor is an older ledger's: it is read-only.
fn acts(r: &Value, door: Option<&str>) -> String {
    let id = sv(r, "id");
    let closed = ["verdict", "successor", "continued_as"].iter().any(|k| sopt(r, k).is_some());
    if crate::pages_ops_supply::forms_door(door).is_none() || id.is_empty() || closed { return String::new(); }
    let mut out = format!(r#" <a class="pill" href="{}">read or comment</a>"#, esc(&crate::owner_forms::href("task", id)));
    if !owner(r).is_empty() { out.push_str(&format!(r#" <a class="pill" href="{}">force move</a>"#, esc(&crate::owner_forms::href("force", id)))); }
    out
}

/// The projects whose task lists the gate count, as the read carries them (`gate_projects`, beside `gate`).
fn gate_projects(doc: &Map<String, Value>) -> Vec<String> {
    doc.get("gate_projects").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// How many of the open tasks are on the task lists fleet counts as its own, in the words Home and Work both say: the
/// projects' names, so "which list" is answered, not guessed.
pub(crate) fn own_list_words(gate: u64, projects: &[String]) -> String {
    match projects {
        [] => format!("{gate} of them on the ledgers fleet counts"),
        [one] => format!("{gate} of them on the task list of {one}"),
        many => format!("{gate} of them on the task lists of {}", many.join(", ")),
    }
}

fn title_words(r: &Value) -> String {
    let id = sv(r, "id");
    let mut t = fleetd_infra::intent::bare(sv(r, "title")).trim().to_owned();
    while !id.is_empty() {
        let Some(rest) = t.strip_prefix(id) else { break };
        // The id counts only where a separator or the end follows: "task/9-2" is another name, not this row twice.
        let separated = rest.is_empty()
            || rest.starts_with(|c: char| c.is_whitespace() || c == ':' || c == '—')
            || rest.starts_with("- ");
        if !separated { break; }
        let mut rest = rest.trim_start();
        for sep in [":", "—", "- "] { if let Some(r2) = rest.strip_prefix(sep) { rest = r2.trim_start(); break; } }
        t = rest.to_owned();
    }
    t
}

/// A held task's own words: until when beside its state, and who stopped it, why and what ends it in the opened row.
fn hold_words(r: &Value) -> (String, String) {
    let Some(held) = r.get("held").filter(|h| h.is_object()) else { return Default::default() };
    let until = fopt(held, "until").map_or_else(String::new, |at| format!(" until {}", crate::outward::pacific(at)));
    let by = match sv(held, "by") { "" => String::new(), by => format!(" (by {by})") };
    let ends = match sv(held, "ends") { "" => String::new(), ends => format!(". What ends it: {ends}") };
    let mut why = sv(held, "why").to_owned();
    if let Some(first) = why.get_mut(..1) { first.make_ascii_uppercase(); }
    (until, format!(r#"<p class="sub">{}</p>"#, esc(&format!("{why}{by}{ends}"))))
}

fn task_line(r: &Value, door: Option<&str>, now: f64, by_project: bool, _work_default: &str) -> String {
    let title = match title_words(r) { t if t.is_empty() => "(no title written)".to_owned(), t => t };
    let project = if by_project { format!(r#"<td data-l="Project">{}</td>"#, esc(&ledger_of(r))) } else { String::new() };
    let who = match owner(r) { "" => "nobody yet", w => w };
    let verdict = [sopt(r, "verdict"), sopt(r, "successor").or_else(|| sopt(r, "continued_as"))].into_iter().flatten().collect::<Vec<_>>().join(", now ");
    let verdict = if verdict.is_empty() { String::new() } else { format!(" <small>{}</small>", esc(&verdict)) };
    let (until, hold) = hold_words(r);
    let waits = match sopt(r, "waits") { Some(w) => format!(", {}", esc(w)), None => String::new() };
    format!(
        r#"<tr><td class="cut"><details><summary><code>{}</code> {}</summary>{hold}</details>{}{verdict}</td><td data-l="Who">{}</td>{project}<td data-l="State">{}{waits}{until}</td><td data-l="Last touched">{}</td></tr>"#,
        esc(sv(r, "id")), esc(&title), acts(r, door), esc(who), stage_word(task_stage(r)), esc(&age_words(r, now)),
    )
}

fn all_tab(rows: &[Value], door: Option<&str>, query: &Map<String, Value>, work_default: &str) -> String {
    let now = now_epoch();
    let (q, label, project, state, prio) = (qv(query, "q"), qv(query, "label"), qv(query, "project"), qv(query, "state"), qv(query, "priority"));
    let (unowned, only_quiet) = (qv(query, "owner") == "none", qv(query, "quiet") == "1");
    let needle = q.to_lowercase();
    let labels = |r: &Value| -> Vec<String> { arr_field(r, "labels").iter().filter_map(Value::as_str).map(str::to_owned).collect() };
    let mut shown: Vec<&Value> = rows.iter().filter(|r| {
        (needle.is_empty() || sv(r, "title").to_lowercase().contains(&needle) || sv(r, "id").to_lowercase().contains(&needle))
            && (label.is_empty() || labels(r).iter().any(|l| l == label))
            && (project.is_empty() || ledger_of(r) == project)
            && (state.is_empty() || task_stage(r) == state)
            && (prio.is_empty() || priority(r) == prio)
            && (!unowned || owner(r).is_empty())
            && (!only_quiet || quiet(r, now))
    }).collect();
    shown.sort_by(|a, b| order(a, b));

    // Every choice names how many open tasks it holds, so none leads to an empty list by itself.
    let tally = |f: &dyn Fn(&Value) -> Vec<String>| {
        let mut m: BTreeMap<String, usize> = BTreeMap::new();
        for k in rows.iter().flat_map(f) { *m.entry(k).or_default() += 1; }
        m
    };
    let pick = |name: &str, all: &str, on: &str, counts: BTreeMap<String, usize>| {
        let options: String = counts.iter().map(|(k, n)| {
            let word = if name == "state" { stage_word(k) } else { k };
            format!(r#"<option value="{}"{}>{} ({n})</option>"#, esc(k), if k == on { " selected" } else { "" }, esc(word))
        }).collect();
        format!(r#"<select name="{name}" aria-label="{all}"><option value="">{all}</option>{options}</select>"#)
    };
    let kept = [(unowned, r#"<input type="hidden" name="owner" value="none">"#), (only_quiet, r#"<input type="hidden" name="quiet" value="1">"#)].iter().filter(|(on, _)| *on).map(|(_, h)| *h).collect::<String>();
    let form = format!(
        r#"<form class="find pick"><input type="hidden" name="tab" value="all">{kept}<input name="q" value="{}" placeholder="Find a task" aria-label="Find a task">{}{}{}{}<button>Show</button></form>"#,
        esc(q), pick("project", "every project", project, tally(&|r| vec![ledger_of(r)])), pick("state", "any state", state, tally(&|r| vec![task_stage(r).to_owned()])),
        pick("priority", "any priority", prio, tally(&|r| vec![priority(r).to_owned()])), pick("label", "any label", label, tally(&labels)),
    );
    let filtered = unowned || only_quiet || [q, label, project, state, prio].iter().any(|w| !w.is_empty());
    let says: String = [(unowned, ", nobody owns them"), (only_quiet, ", being worked on but not touched for 7 days")].iter().filter(|(on, _)| *on).map(|(_, w)| *w).collect();
    let count = format!(r#"<p class="sub">{} of {} open tasks{says}{}.</p>"#, shown.len(), rows.len(), if filtered { r#"; <a href="/work?tab=all">show them all</a>"# } else { "" });
    if shown.is_empty() { return format!(r#"{form}{count}<p class="sub">No open task matches.</p>"#); }
    let (page, nav) = row_window(&shown, query, "page", "/work", ROWS_A_PAGE);
    let lines: String = page.iter().map(|r| task_line(r, door, now, named(rows), work_default)).collect();
    format!("{form}{count}{}{nav}", task_table(&lines, named(rows)))
}

pub(crate) fn reconcile_plan_items(plan: &mut Value, tasks: &[Value]) {
    let Some(plan_obj) = plan.as_object_mut() else { return };
    let old_items = plan_obj.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut by_id: BTreeMap<String, Value> = BTreeMap::new();
    let mut by_proj: BTreeMap<String, (Value, Value)> = BTreeMap::new();
    for item in old_items {
        let id = sv(&item, "id").to_owned();
        let proj = sv(&item, "project").to_owned();
        if let (Some(now), Some(later)) = (item.get("now"), item.get("later")) {
            by_proj.entry(proj).or_insert_with(|| (now.clone(), later.clone()));
        }
        if !id.is_empty() {
            by_id.insert(id, item);
        }
    }
    let mut merged = Vec::with_capacity(tasks.len());
    for t in tasks {
        let id = sv(t, "id");
        let proj = sv(t, "project");
        let mut row = t.clone();
        if let Some(obj) = row.as_object_mut() {
            if let Some(prev) = by_id.get(id) {
                for k in ["now", "later", "why"] {
                    if let Some(v) = prev.get(k) {
                        obj.entry(k.to_owned()).or_insert_with(|| v.clone());
                    }
                }
            } else if let Some((now, later)) = by_proj.get(proj) {
                obj.entry("now".to_owned()).or_insert_with(|| now.clone());
                obj.entry("later".to_owned()).or_insert_with(|| later.clone());
            }
        }
        merged.push(row);
    }
    plan_obj.insert("items".into(), Value::Array(merged));
}

/// Which seat could start each task (the page /plan drew): the live board's free lanes in the task's project.
fn take_tab(data: &PageData, query: &Map<String, Value>) -> String {
    let plan = data.facts.get("plan").unwrap_or(&Value::Null);
    if !plan.is_object() || sopt(plan, "state").is_some_and(|s| s != "ok") {
        return format!(r#"<p class="notice warn">Who can take a task did not read: {}.</p>"#, esc(sopt(plan, "why").unwrap_or("no reason was given")));
    }
    // Only tasks still waiting to start belong here: building, in review, landed, on hold and abandoned are not waiting.
    let waiting_rows: Vec<&Value> = arr_field(plan, "items").iter().filter(|r| !matches!(task_stage(r), "building" | "review" | "landed" | "held" | "abandoned")).collect();
    let (kept, cut): (Vec<&Value>, Vec<&Value>) = waiting_rows.into_iter().partition(|r| sopt(r, "waits").map_or(true, |w| w.trim().is_empty()));
    let mut items = kept;
    let waiting_line = if cut.is_empty() { String::new() } else { format!(r#"<p class="sub">{} more wait for another task or a day.</p>"#, cut.len()) };
    if items.is_empty() { return format!(r#"<p class="sub">No task is waiting to start.</p>{waiting_line}"#); }
    let ready = |r: &Value| !arr_field(r, "now").is_empty();
    items.sort_by_key(|r| (!ready(r), !owner(r).is_empty()));
    let can = items.iter().filter(|r| ready(r)).count();
    let lanes_read = plan.pointer("/resources/state").and_then(Value::as_str) == Some("ok");
    let lead = if lanes_read { format!(r#"<p class="lead"><b>{can}</b> of {} waiting tasks have a seat with a free lane in their own project now.{}</p>"#, items.len(),
        // These are not in the All tab's "Not started", so they are named.
        match items.iter().filter(|r| task_stage(r) == "unread").count() {
            0 => String::new(),
            1 if items.len() == 1 => " Its state did not read.".to_owned(),
            n if n == items.len() => format!(" All {n} have a state that did not read."),
            n => format!(" {n} of them have a state that did not read."),
        }) }
        else { format!(r#"<p class="notice warn">The free lanes did not read: {}.</p>"#, esc(plan.pointer("/resources/why").and_then(Value::as_str).unwrap_or("no reason was given"))) };
    let lead = format!("{lead}{waiting_line}");
    // A free lane is not leave to take another agent's task, so a task that has one names it.
    let lead = match items.iter().filter(|r| !owner(r).is_empty()).count() {
        0 => lead,
        n => format!(r#"{lead}<p class="sub">Already with an agent: {n}, named in the row. Another takes one only when that agent gives it up.</p>"#),
    };
    // A reason every task shares is said once, not in every row.
    let shared = items.first().and_then(|r| sopt(r, "why")).filter(|why| items.len() > 1 && items.iter().all(|r| sopt(r, "why") == Some(*why)));
    let lead = shared.map_or_else(|| lead.clone(), |why| format!(r#"{lead}<p class="sub">Every one: {}</p>"#, esc(why)));
    let names = |r: &Value, key: &str| if lanes_read { plan_seats(r.get(key), key == "later") } else { "not read".to_owned() };
    // The row says how many; which seats, past the first two, and who could later, are in the row opened.
    let first = |r: &Value| match (lanes_read, arr_field(r, "now").len()) {
        (true, n @ 3..) => format!("{} and {} more", arr_field(r, "now")[..2].iter().map(|s| esc(sv(s, "seat"))).collect::<Vec<_>>().join(", "), n - 2),
        _ => names(r, "now"),
    };
    let opened = |r: &Value| format!("{}<p>Later: {}</p>", if lanes_read && arr_field(r, "now").len() > 2 { format!("<p>Free lane now: {}</p>", names(r, "now")) } else { String::new() }, names(r, "later"));
    let (page, nav) = row_window(&items, query, "page", "/work", TAKE_ROWS_A_PAGE);
    let lines: String = page.iter().map(|r| format!(
        r#"<tr><td class="cut"><details><summary><code>{}</code> {}</summary>{}</details></td><td data-l="Who has it">{}</td><td data-l="Project">{}</td><td data-l="Seats with a free lane" class="seats">{}</td></tr>"#,
        esc(sv(r, "id")), esc(&title_words(r)), opened(r), esc(match owner(r) { "" => "nobody", o => o }), esc(match sv(r, "project") { "" => "none named", p => p }), first(r),
    )).collect();
    format!(r#"{lead}<div class="scroll"><table class="cols labelled take"><thead><tr><th>What</th><th>Who has it</th><th>Project</th><th>Seats with a free lane</th></tr></thead><tbody>{lines}</tbody></table></div>{nav}"#)
}

fn plan_seats(v: Option<&Value>, later: bool) -> String {
    let Some(arr) = v.and_then(Value::as_array) else { return "UNKNOWN".into() };
    if arr.is_empty() { return "none".into(); }
    let mut groups: Vec<(String, Vec<&str>)> = Vec::new();
    for r in arr {
        let d = if later { sopt(r, "until").unwrap_or("").to_owned() } else { format!("{}{}", if bopt(r, "wake") { "once woken; " } else { "" }, sopt(r, "why").unwrap_or("")) };
        let seat = sopt(r, "seat").unwrap_or("");
        match groups.iter_mut().find(|(g, _)| *g == d) {
            Some((_, seats)) => seats.push(seat),
            None => groups.push((d, vec![seat])),
        }
    }
    groups.iter().map(|(d, seats)| {
        let names = seats.iter().map(|w| esc(w)).collect::<Vec<_>>().join(" ");
        format!("{names} <small>{}</small>", esc(d))
    }).collect::<Vec<_>>().join("<br>")
}

const UNIFY_FILE: &str = "unify.json";
const UNIFY_MAX_BYTES: u64 = 512 * 1024;
const PLAN_PARTS_FILE: &str = "plan-parts.json";
const PLAN_PARTS_MAX_BYTES: u64 = 512 * 1024;
/// A parts file this old may be out of date: the task clock rewrites it, so fifteen minutes without a rewrite is said.
const PLAN_PARTS_STALE_S: f64 = 15.0 * 60.0;
/// An open count whose `since` is over two hours old has not moved: the page says when it last changed.
const PLAN_PIECES_STALE_S: f64 = 2.0 * 3600.0;
/// Over two hours since the tracker last wrote, its numbers may be out of date — the old page's own bar.
const UNIFY_STALE_S: f64 = 2.0 * 3600.0;
/// The newest news the tab draws; the rest stay in the file.
const UNIFY_NEWS_SHOWN: usize = 8;

/// The tracker as a fact: `{"state":"ok","doc":...}` when it reads, else `"missing"` or `"unread"` with its why.
pub(crate) fn unify_fact(global: &std::path::Path, settings: &ConsoleSettings) -> Value {
    let path = crate::node_history::dir(settings).join(UNIFY_FILE);
    let tracker = match read_no_follow(&path, UNIFY_MAX_BYTES, false) {
        Ok((_, true)) => json!({"state": "unread", "why": format!("the file is over the {UNIFY_MAX_BYTES}-byte bound")}),
        Ok((bytes, false)) => serde_json::from_slice::<Value>(&bytes).map_or_else(
            |e| json!({"state": "unread", "why": e.to_string()}),
            |doc| if doc.is_object() { json!({"state": "ok", "doc": doc}) } else { json!({"state": "unread", "why": "the file holds no document" }) },
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"state": "missing"}),
        // No path in the words: a page says what it reads, never where the file stands.
        Err(e) => json!({"state": "unread", "why": e.to_string()}),
    };
    let parts = plan_parts_fact(global);
    let mut fact = tracker;
    if let Some(map) = fact.as_object_mut() { map.insert("parts".into(), parts); }
    fact
}

fn plan_parts_fact(global: &std::path::Path) -> Value {
    let path = global.join(PLAN_PARTS_FILE);
    match read_no_follow(&path, PLAN_PARTS_MAX_BYTES, false) {
        Ok((_, true)) => json!({"state": "unread", "why": format!("the file is over the {PLAN_PARTS_MAX_BYTES}-byte bound")}),
        Ok((bytes, false)) => serde_json::from_slice::<Value>(&bytes).map_or_else(
            |e| json!({"state": "unread", "why": e.to_string()}),
            |doc| if doc.is_object() { json!({"state": "ok", "doc": doc}) } else { json!({"state": "unread", "why": "the file holds no document" }) },
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"state": "missing"}),
        // No path in the words: a page says what it reads, never where the file stands.
        Err(e) => json!({"state": "unread", "why": e.to_string()}),
    }
}

/// A news item's moment, in milliseconds since the epoch. A number that is not there, or is not one, is UNKNOWN.
fn stamp_ms(v: &Value) -> Option<u64> {
    v.get("at").and_then(Value::as_u64).filter(|ms| *ms > 0)
}

/// A moment as the owner reads his own clock: `<time datetime="...Z">Dec 30, 3:48 AM PST</time>` — the day before it
/// when it is not today, the zone named once. A moment that does not read is UNKNOWN, never a guess.
fn day_tag(ms: u64, zone: &Zone) -> String {
    let secs = (ms / 1000) as i64;
    UtcTimestamp::from_unix_parts(secs, 0).map_or_else(
        || r#"<time class="unknown">UNKNOWN</time>"#.to_owned(),
        |ts| format!(r#"<time datetime="{}">{}, {}</time>"#, ts.format_utc_seconds(), zone.day_clock(secs, zone.date_at(now_epoch() as i64)), zone.abbr_at(secs)))
}

/// One check's status: its colour, and the word the legend gives it. A word that is not one of the three is neither
/// counted nor coloured as one of them.
fn check_status(s: &str) -> Option<(&'static str, &'static str)> {
    match s { "done" => Some(("var(--ok)", "seen working")), "now" => Some(("var(--warn)", "being worked on")), "open" => Some(("var(--line2)", "not started")), _ => None }
}

fn plan_parts_html(parts: Option<&Value>, zone: &Zone) -> String {
    let Some(fact) = parts else {
        return r#"<p class="sub">The parts are not counted yet.</p>"#.to_owned();
    };
    let Some(doc) = (fact.get("state").and_then(Value::as_str) == Some("ok")).then(|| fact.get("doc")).flatten().filter(|d| d.is_object()) else {
        // No file is said as such; one that does not read says why, and neither shows a number in its place.
        let missing = fact.get("state").and_then(Value::as_str) == Some("missing");
        if missing { return r#"<p class="sub">The parts are not counted yet.</p>"#.to_owned(); }
        let said = esc(fact.get("why").and_then(Value::as_str).unwrap_or("the parts did not read"));
        return format!(r#"<p class="notice warn">{said}.</p>"#);
    };
    let unread = doc.get("why").and_then(Value::as_str).map(|why| format!(r#"<p class="notice warn">The parts could not be read: {}.</p>"#, esc(why))).unwrap_or_default();
    let mut rows: Vec<&Value> = arr_field(doc, "parts").iter().collect();
    // A standing part comes first and red; a done part comes last, grey; the file's own order holds within each group.
    rows.sort_by_key(|p| if p.get("stands").and_then(Value::as_str).is_some() { 0 } else if p.get("done").and_then(Value::as_bool) == Some(true) { 2 } else { 1 });
    let stale = doc.get("at").and_then(Value::as_u64).map_or_else(
        || r#"<p class="notice warn">When this was last written is UNKNOWN, so it may be out of date.</p>"#.to_owned(),
        |at| if now_epoch() - at as f64 > PLAN_PARTS_STALE_S {
            format!(r#"<p class="notice warn">Not updated for {}, so this may be out of date.</p>"#, ago_words((now_epoch() - at as f64).max(0.0)))
        } else { String::new() },
    );
    let lines: String = rows.iter().map(|p| plan_part_row(p, zone)).collect();
    // The header row is the other tables' (console_supply.css): `data-l` labels are the phone's cells only, and on a
    // computer the heading is what names each column.
    format!(r#"<h2>Every part of the plan</h2>{unread}{stale}<div class="scroll"><table class="cols"><thead><tr><th>Part</th><th>Open</th><th>Landed in 2 h</th><th>Landed in 24 h</th><th>Last landing</th></tr></thead><tbody>{lines}</tbody></table></div>"#)
}

/// One part of the plan as one row: label and title, keeper, open pieces, lines landed in 2 h and in 24 h, and the
/// last landing in the owner's clock. A standing part is red with its words; a done part is grey.
fn plan_part_row(p: &Value, zone: &Zone) -> String {
    // The writer marks a part that stands under `stands`; when it could not read, the mark moves to `stood`.
    // `stands` may be present but null, so the fallback must look past it.
    let stands = p.get("stands").and_then(Value::as_str).or_else(|| p.get("stood").and_then(Value::as_str));
    let done = p.get("done").and_then(Value::as_bool) == Some(true);
    let word: String = match stands {
        Some("no task") => "no task".into(),
        Some("no keeper") => "no keeper".into(),
        // The writer marks this after two hours (planstand.rs STILL_S 7200); say what it does, not what the brief said.
        Some("no landing") => "nothing landed for over 2 hours".into(),
        Some("waits") | Some("waits for a clock") => match sopt(p, "waits") {
            Some(name) => format!("waits for a clock: {name}"),
            None => "waits for a clock".into(),
        },
        // A word this reader does not know is still said, in red: it stands for a reason unknown here.
        Some(w) => w.to_owned(),
        None => String::new(),
    };
    let mark = if !word.is_empty() { format!(" {}", crate::render::pill("bad", &word)) } else { String::new() };
    let grey = if done { r#" style="color:var(--mut)""# } else { "" };
    // A part whose reading failed says UNKNOWN with its reason, never 0.
    let (pieces, h2, h24) = match sopt(p, "why") {
        Some(why) => (format!("UNKNOWN: {why}"), format!("UNKNOWN: {why}"), format!("UNKNOWN: {why}")),
        None => (pieces_words(p.get("pieces"), zone), landed_words(p.get("h2")), landed_words(p.get("h24"))),
    };
    // The writer looks only 24 h back: a null `last` means none in that window, not never.
    let last = p.get("last").and_then(Value::as_u64).map_or_else(
        || "none in 24 h".to_owned(),
        |secs| day_tag(secs * 1000, zone),
    );
    format!(
        r#"<tr{grey}><td class="cut"><code>{}</code> {}{mark}<p class="sub">Keeper: {}</p></td><td data-l="Open">{pieces}</td><td data-l="Landed in 2 h">{h2}</td><td data-l="Landed in 24 h">{h24}</td><td data-l="Last landing">{last}</td></tr>"#,
        esc(sv(p, "label")), esc(sv(p, "title")), esc(match sopt(p, "keeper") { Some(k) => k, None => "nobody" }),
    )
}

/// The open pieces as the page says them: "6 of 7 open". An open count whose `since` is over two hours old has not
/// moved: the page says when it last changed, in the owner's clock. A number that did not read is UNKNOWN, never 0.
fn pieces_words(v: Option<&Value>, zone: &Zone) -> String {
    let Some(p) = v else { return "UNKNOWN".to_owned() };
    let (Some(all), Some(open)) = (p.get("all").and_then(Value::as_u64), p.get("open").and_then(Value::as_u64)) else { return "UNKNOWN".to_owned() };
    let moved = p.get("since").and_then(Value::as_u64).map_or_else(
        || "has not moved: the time is UNKNOWN".to_owned(),
        |secs| if now_epoch() - secs as f64 > PLAN_PIECES_STALE_S { format!("has not moved since {}", day_tag(secs * 1000, zone)) } else { String::new() },
    );
    let head = format!("{open} of {all} open");
    if moved.is_empty() { head } else { format!("{head}; {moved}") }
}

/// Lines landed in one window, as the page says them: "+410 -12 in 3 commits". A window that did not read is UNKNOWN.
fn landed_words(v: Option<&Value>) -> String {
    let Some(h) = v else { return "UNKNOWN".to_owned() };
    let (Some(added), Some(removed), Some(commits)) = (h.get("added").and_then(Value::as_u64), h.get("removed").and_then(Value::as_u64), h.get("commits").and_then(Value::as_u64)) else { return "UNKNOWN".to_owned() };
    format!("+{added} -{removed} in {commits} commit{}", if commits == 1 { "" } else { "s" })
}

/// The tracker's checks as one bar: a piece per check, its colour its status, its words the check itself.
fn unify_bar(checks: &[&Value]) -> String {
    let mut bar = String::from("<div class=\"sbar\">");
    for c in checks {
        let (color, _) = check_status(sv(c, "s")).unwrap_or(("var(--mut)", "state not read"));
        bar.push_str(&format!("<i title=\"{}\" style=\"background:{}\"></i>", esc(sv(c, "t")), color));
    }
    bar.push_str("</div>");
    bar
}

fn unify_tab(fact: Option<&Value>, zone: &Zone) -> String {
    let Some(fact) = fact else {
        return r#"<p class="notice warn">The unify numbers are UNKNOWN: the tracker did not read.</p>"#.to_owned();
    };
    let missing = fact.get("state").and_then(Value::as_str) == Some("missing");
    let parts = plan_parts_html(fact.get("parts"), zone);
    let Some(doc) = (fact.get("state").and_then(Value::as_str) == Some("ok")).then(|| fact.get("doc")).flatten().filter(|d| d.is_object()) else {
        // No file is said as such; one that does not read says why, and neither shows a number in its place.
        let said = if missing { "no unify tracker file was found".to_owned() } else { esc(fact.get("why").and_then(Value::as_str).unwrap_or("the tracker did not read")) };
        return format!(r#"<p class="notice warn">The unify numbers are UNKNOWN: {said}.</p>{parts}"#);
    };
    let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("");
    let steps = doc.get("steps").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let checks: Vec<&Value> = steps.iter().flat_map(|s| arr_field(s, "g")).collect();
    let count = |want: &str| checks.iter().filter(|c| sv(c, "s") == want).count();
    let (done, doing, open) = (count("done"), count("now"), count("open"));
    let unread = checks.len() - done - doing - open;
    // The counter is the whole of the tracker's checks; a tracker with no steps in it says so, never shows 0 of 0.
    let head = if checks.is_empty() {
        r#"<p class="lead">This tracker holds no steps.</p>"#.to_owned()
    } else {
        format!(r#"<div class="facts"><div class="fact whole"><b>{done} of {}</b> <span>checks seen working</span></div></div>"#, checks.len())
    };
    let bar = if checks.is_empty() { String::new() } else { unify_bar(&checks) };
    let legend = format!(r#"<p class="legend unify-legend"><span>{}seen working</span><span>{}being worked on</span><span>{}not started</span></p>"#,
        swatch("var(--ok)"), swatch("var(--warn)"), swatch("var(--line2)"));
    let unread_line = if unread == 0 { String::new() } else { format!(r#"<p class="sub">{unread} check{} whose state did not read.</p>"#, if unread == 1 { "" } else { "s" }) };
    // The tracker's own last writing: over two hours back, the numbers may be out of date; one that says no time
    // is UNKNOWN, and so stale.
    let at = doc.get("updated").and_then(Value::as_u64);
    // The tracker writes milliseconds; the ceiling is in seconds.
    let banner = match at {
        Some(ms) if now_epoch() - ms as f64 / 1000.0 > UNIFY_STALE_S => format!(
            r#"<p class="notice warn">Not updated for {} hours, so this may be out of date.</p>"#,
            ((now_epoch() - ms as f64 / 1000.0) / 3600.0).floor() as i64),
        Some(_) => String::new(),
        None => r#"<p class="notice warn">When this was last updated is UNKNOWN, so it may be out of date.</p>"#.to_owned(),
    };
    let rows: String = steps.iter().map(|s| {
        let own: Vec<&Value> = arr_field(s, "g").iter().collect();
        let here = own.iter().filter(|c| sv(c, "s") == "done").count();
        let whole = !own.is_empty() && here == own.len();
        let items: String = own.iter().map(|c| {
            let mark = check_status(sv(c, "s")).map(|(color, _)| format!("<i style=\"background:{color}\"></i>")).unwrap_or_default();
            let proof = match sopt(c, "e") { Some(e) => format!(" <small>{}</small>", esc(e)), None => String::new() };
            format!("<li>{mark}{}{proof}</li>", esc(sv(c, "t")))
        }).collect();
        format!(r#"<details><summary><code>{}</code> {} <small>{}</small></summary>{}<ul class="unify">{items}</ul></details>"#,
            esc(sv(s, "n")), esc(sv(s, "t")), if whole { "done".to_owned() } else { format!("{here} of {}", own.len()) }, unify_bar(&own))
    }).collect();
    let news: String = doc.get("news").and_then(Value::as_array).into_iter().flatten().take(UNIFY_NEWS_SHOWN).map(|n| {
        let when = stamp_ms(n).map_or_else(|| "<time class=\"unknown\">UNKNOWN</time>".to_owned(), |ms| day_tag(ms, zone));
        format!("<p>{when} {}</p>", esc(sv(n, "t")))
    }).collect();
    let updated = at.map_or_else(|| "<time class=\"unknown\">UNKNOWN</time>".to_owned(), |ms| day_tag(ms, zone));
    format!("<h2>{}</h2><p class=\"lead\">{}</p>{banner}{head}{bar}{legend}{unread_line}{parts}{rows}<h2>Latest</h2>{news}<p class=\"sub\">Updated {updated}.</p>",
        esc(text("title")), esc(text("mark")))
}

#[cfg(test)]
mod plan_seat_tests {
    use super::*;
    use serde_json::json;

    /// /plan was 68,922 bytes against a 65,536 bar and one Later cell was 840: the same reason spelled out for seat
    /// after seat (10 of 14 lines said asleep (once woken)). Seats sharing one reason now share one line: the reason
    /// once, then their names.
    #[test]
    fn seats_sharing_one_reason_are_named_once_under_it() {
        let v = json!([
            {"seat": "a", "until": "asleep (once woken)"},
            {"seat": "b", "until": "asleep (once woken)"},
            {"seat": "c", "until": "0 free lanes now"},
        ]);
        let html = plan_seats(Some(&v), true);
        assert_eq!(html.matches("asleep (once woken)").count(), 1, "{html}");
        assert!(html.contains("a b <small>asleep (once woken)</small>"), "{html}");
        assert!(html.contains("c <small>0 free lanes now</small>"), "{html}");
    }

    /// danger: false-green: without reconciling plan items onto /work's canonical tasks, /work?tab=take
    /// drifts from /work?tab=all ("Not started") when follow.jsonl lags live tasks.
    #[test]
    fn reconcile_plan_items_uses_canonical_work_tasks_and_keeps_project_lanes() {
        let mut plan = json!({"state": "ok", "items": [
            {"id": "task/1", "project": "proj-a", "state": "open", "now": [{"seat": "s1", "why": "1 free lane"}], "later": []}
        ]});
        let tasks = vec![
            json!({"id": "task/1", "title": "One", "project": "proj-a", "stage": "todo"}),
            json!({"id": "task/2", "title": "Two", "project": "proj-a", "stage": "todo"}),
        ];
        reconcile_plan_items(&mut plan, &tasks);
        let items = plan["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1]["now"][0]["seat"], "s1");
    }

    #[test]
    fn a_title_says_its_stage_mark_and_own_id_once() {
        assert_eq!(title_words(&json!({"id": "task/5674", "title": "[probe] task/5674 task/5674 fix the gate"})), "fix the gate");
        assert_eq!(title_words(&json!({"id": "task/9", "title": "[scale] meant to ship"})), "meant to ship");
        assert_eq!(title_words(&json!({"id": "task/9", "title": "task/9: with a colon"})), "with a colon");
        assert_eq!(title_words(&json!({"id": "task/9", "title": "task/9-2 keep the dash"})), "task/9-2 keep the dash");
        assert_eq!(title_words(&json!({"id": "task/9", "title": "plain words"})), "plain words");
    }

    /// danger: false-green: when every waiting task on /work?tab=take has an unread state, the lead
    /// must still say their states did not read so /work?tab=take never silently disagrees with All's "Not started".
    #[test]
    fn take_tab_names_unread_states_even_when_every_waiting_task_is_unread() {
        let mk = |items: Value| {
            let mut facts = Map::new();
            facts.insert("plan".into(), json!({"state": "ok", "resources": {"state": "ok"}, "items": items}));
            PageData::ready(Vec::new(), facts)
        };
        let one = take_tab(&mk(json!([{"id": "task/1", "title": "One", "project": "fleet", "state": "mystery", "now": [], "later": []}])), &Map::new());
        assert!(one.contains("state did not read"), "{one}");

        let all_two = take_tab(&mk(json!([
            {"id": "task/1", "title": "One", "project": "fleet", "state": "mystery", "now": [], "later": []},
            {"id": "task/2", "title": "Two", "project": "fleet", "state": "mystery", "now": [], "later": []},
        ])), &Map::new());
        assert!(all_two.contains("All 2 have a state that did not read."), "{all_two}");

        let mixed = take_tab(&mk(json!([
            {"id": "task/1", "title": "One", "project": "fleet", "state": "todo", "now": [], "later": []},
            {"id": "task/2", "title": "Two", "project": "fleet", "state": "mystery", "now": [], "later": []},
        ])), &Map::new());
        assert!(mixed.contains("1 of them have a state that did not read."), "{mixed}");
    }

    #[test]
    fn a_row_that_waits_is_not_offered_as_free_to_take() {
        let far = 4_000_000_000.0;
        let row = |id: &str, more: Value| {
            let mut row = json!({"id": id, "title": format!("title of {id}"), "project": "fleet", "state": "open", "at": 1.0});
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            crate::home_work::work_row(&row)
        };
        let tasks = [
            row("task/1", json!({})),
            row("task/2", json!({"after": ["task/9"]})),
            row("task/3", json!({"waits_for": "the first release", "due": far})),
            row("task/4", json!({"waits_for": "a day that has come", "due": 2.0})),
        ];
        let mut plan = json!({"state": "ok", "resources": {"state": "ok"}, "items": [
            {"id": "task/1", "project": "fleet", "now": [{"seat": "s1", "why": "1 free lane"}], "later": []}]});
        reconcile_plan_items(&mut plan, &tasks);
        let mut facts = Map::new();
        facts.insert("plan".into(), plan);
        let page = take_tab(&PageData::ready(Vec::new(), facts), &Map::new());
        assert!(page.contains("title of task/1") && page.contains("title of task/4"), "free rows stay offered: {page}");
        assert!(!page.contains("title of task/2"), "its blocker has not ended: {page}");
        assert!(!page.contains("title of task/3"), "its day has not come: {page}");
        assert!(page.contains("<b>2</b> of 2 waiting tasks"), "and the count is of those shown: {page}");
    }
}

#[cfg(test)]
mod dead_parts_line_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_page_names_the_tree_the_count_judged() {
        let mut facts = Map::new();
        facts.insert(
            "dead_parts".to_owned(),
            json!({"state": "ok", "count": 186, "lines": 1898, "head": "1f004207c7df6011abc6d982136102a8f2d16f99",
                   "largest": [{"file": "scripts/voice-ten-turns", "kind": "script", "line": 1, "lines": 269, "name": "voice-ten-turns"}]}),
        );
        let line = dead_parts_line(&facts);
        assert!(line.contains("186 parts"), "{line}");
        assert!(line.contains("the largest has 269 lines"), "{line}");
        assert!(line.contains("judged at 1f004207c7df"), "{line}");
        let mut two = Map::new();
        two.insert(
            "dead_parts".to_owned(),
            json!({"state": "ok", "count": 139, "head": "1f004207c7df6011abc6d982136102a8f2d16f99",
                   "largest": [{"file": "scripts/voice-ten-turns", "kind": "script", "line": 1, "lines": 269, "name": "voice-ten-turns"},
                               {"file": "src/other", "kind": "crate", "line": 1, "lines": 31, "name": "other"}]}),
        );
        let two = dead_parts_line(&two);
        assert!(two.contains("the largest 2 hold 300 lines together"), "{two}");
        // A reading with no head still reads: the count stands, and only the head is left out.
        facts.insert(
            "dead_parts".to_owned(),
            json!({"state": "ok", "count": 138, "largest": []}),
        );
        let bare = dead_parts_line(&facts);
        assert!(bare.contains("138 parts") && !bare.contains("judged at"), "{bare}");

        let now = 1_798_260_000.0;
        let row = json!({"id": "task/1", "kind": "task", "title": "t", "owner": "seat-a", "state": "open", "created": now - 3_600.0, "touched": now - 3_600.0, "project": "fleet"});
        let rows = [row.as_object().unwrap().clone()];
        let snap = fleetd_tasks::health::snapshot_rows(rows.iter(), now, &[], None);
        let expected_all = fleetd_tasks::health::line("all projects", &snap.all);
        let expected_fleet = fleetd_tasks::health::line("fleet", &snap.for_project("fleet"));
        let reader: crate::home_work::TaskHealth = std::sync::Arc::new(move || Ok(snap.clone()));

        let mut wf = Map::new();
        wf.insert("document".into(), json!({"state": "ok", "tasks": []}));
        wf.insert("task_health".into(), health_fact(&reader));
        let html_all = draw(&PageData::ready(Vec::new(), wf.clone()), None, &Map::new(), &ConsoleSettings::default(), true);
        assert!(html_all.contains(&esc(&expected_all)), "Work (all) must carry health::line: {html_all}");
        let burn_all = burndown_health_html(&wf, "");
        assert!(burn_all.contains(&esc(&expected_fleet)), "Burndown (all) must carry per-project health::line: {burn_all}");

        let mut q = Map::new();
        q.insert("project".into(), json!("fleet"));
        let html_proj = draw(&PageData::ready(Vec::new(), wf.clone()), None, &q, &ConsoleSettings::default(), true);
        assert!(html_proj.contains(&esc(&expected_fleet)) && !html_proj.contains(&esc(&expected_all)), "Work (?project=fleet) must carry project health::line: {html_proj}");
        let burn_proj = burndown_health_html(&wf, "fleet");
        assert!(burn_proj.contains(&esc(&expected_fleet)), "Burndown (?project=fleet) must carry project health::line: {burn_proj}");

        let failing: crate::home_work::TaskHealth = std::sync::Arc::new(|| Err("ledger unreadable".into()));
        let mut ef = Map::new();
        ef.insert("task_health".into(), health_fact(&failing));
        assert!(health_line_html(&ef, "").contains("Task health did not read: ledger unreadable."));
    }
}

#[cfg(test)]
mod unify_tab_tests {
    use super::*;
    use serde_json::json;

    /// A tracker of three steps and five checks: two done, one now, one open, one whose state did not read.
    /// Nine news, so the eight it draws is a real bound.
    fn doc() -> Value {
        let ms = (now_epoch() * 1000.0) as u64;
        json!({"title": "The two products", "mark": "First goal: our own project runs in the new chat.", "updated": ms - 60_000,
               "news": std::iter::once(json!({"at": ms - 60_000, "t": "The newest news <b>not markup</b>"}))
                   .chain((1..9).map(|i| json!({"at": ms - 60_000 * (i + 1) as u64, "t": format!("News number {i}")}))).collect::<Vec<_>>(),
               "steps": [
                   {"n": "1", "t": "One set of room rules", "g": [{"t": "The rules are one piece of code", "s": "done", "e": "f6f0ec85e600"}]},
                   {"n": "2", "t": "The new chat", "g": [{"t": "You write there", "s": "done"}, {"t": "An agent answers", "s": "now"}, {"t": "You see it on your phone", "s": "open"}]},
                   {"n": "3", "t": "What is left", "g": [{"t": "A check whose state did not read", "s": "?"}]}]})
    }

    /// danger: lost-data: without the counter, the steps and the news the tab would draw nothing of the tracker, and
    /// a missing file would look like a day with no work done. It draws the counter, the steps opened without a
    /// script, and the newest news in his own zone.
    #[test]
    fn the_unify_tab_draws_the_counters_the_steps_and_the_news() {
        let html = unify_tab(Some(&json!({"state": "ok", "doc": doc()})), &Zone::utc());
        assert!(html.contains("<b>2 of 5</b>"), "the counter counts every check of every step: {html}");
        assert!(html.contains("checks seen working") && html.contains("seen working</span>") && html.contains("not started</span>"), "{html}");
        assert!(
            html.contains(r#"<p class="legend unify-legend"><span><i style="background:var(--ok)"></i>seen working</span><span><i style="background:var(--warn)"></i>being worked on</span><span><i style="background:var(--line2)"></i>not started</span></p>"#),
            "each swatch sits inside its own label span so mobile layout keeps colours beside their labels: {html}"
        );
        assert!(html.contains("First goal: our own project runs in the new chat."), "{html}");
        assert!(html.contains("<details><summary><code>2</code> The new chat <small>1 of 3</small></summary>"), "{html}");
        assert!(html.contains("<details><summary><code>1</code> One set of room rules <small>done</small></summary>"), "{html}");
        assert!(html.contains("f6f0ec85e600</small>"), "a check's proof stays beside it: {html}");
        assert!(html.contains("1 check whose state did not read."), "{html}");
        assert!(html.contains("The newest news &lt;b&gt;not markup&lt;/b&gt;"), "a news text is escaped, never markup: {html}");
        assert!(html.contains("News number 7") && !html.contains("News number 8"), "only the newest eight are drawn: {html}");
        assert!(html.contains("Updated <time"), "the footer says when the tracker last wrote: {html}");
        assert!(!html.contains("out of date"), "an hour old is not stale: {html}");
    }

    /// danger: lost-data: a tracker that is missing, corrupt or unreadable must say UNKNOWN and never show 0 of 0 in
    /// the counter's place, so a lost file cannot pass for a day with nothing done.
    #[test]
    fn a_missing_or_corrupt_tracker_says_unknown_and_never_zero() {
        for (fact, want) in [
            (json!({"state": "missing"}), "no unify tracker file was found"),
            (json!({"state": "unread", "why": "the file is not a document"}), "the file is not a document"),
        ] {
            let html = unify_tab(Some(&fact), &Zone::utc());
            assert!(html.contains("UNKNOWN") && html.contains(want), "{want}: {html}");
            assert!(!html.contains("0 of") && !html.contains("checks seen working"), "{want} must draw no counter: {html}");
        }
        // A file that never arrived at all, and one the page was never given.
        let none = unify_tab(None, &Zone::utc());
        assert!(none.contains("UNKNOWN") && none.contains("the tracker did not read"), "{none}");
        assert!(unify_tab(Some(&json!({"state": "ok", "doc": {"steps": []}})), &Zone::utc()).contains("This tracker holds no steps."), "no steps says so, never 0 of 0");
    }

    /// danger: reached-people: a tracker two hours past its last writing looked like today's, and the owner reads this
    /// page every day, so a stale one must say so.
    #[test]
    fn a_stale_tracker_says_so_and_one_with_no_time_is_unknown() {
        let mut old = doc();
        old["updated"] = json!(((now_epoch() - 3.0 * 3600.0) as u64) * 1000);
        let html = unify_tab(Some(&json!({"state": "ok", "doc": old})), &Zone::utc());
        assert!(html.contains("Not updated for 3 hours, so this may be out of date."), "{html}");
        let mut bare = doc();
        bare.as_object_mut().unwrap().remove("updated");
        assert!(unify_tab(Some(&json!({"state": "ok", "doc": bare})), &Zone::utc()).contains("When this was last updated is UNKNOWN"), "no time is UNKNOWN");
    }

    /// A stamp says the day it was and names the zone once: a news item from three days back read as a bare clock
    /// said which hour, never which day.
    #[test]
    fn a_stamp_says_the_day_and_names_the_zone_once() {
        let zone = Zone::utc();
        let secs = (now_epoch() - 3.0 * 86_400.0) as i64;
        let want = format!("{}, {}", zone.day_clock(secs, zone.date_at(now_epoch() as i64)), zone.abbr_at(secs));
        let html = unify_tab(Some(&json!({"state": "ok", "doc": json!({"news": [{"at": (secs * 1000) as u64, "t": "Days ago"}]})})), &zone);
        let stamp = UtcTimestamp::from_unix_parts(secs, 0).unwrap().format_utc_seconds();
        assert!(html.contains(&format!("<time datetime=\"{stamp}\">{want}</time>")), "a stamp says its day and one zone: {html}");
    }

    #[test]
    fn the_unify_fact_reads_the_file_and_says_missing_when_there_is_none() {
        let dir = std::env::temp_dir().join(format!("fleet-unify-17472-{}", std::process::id()));
        let global = std::env::temp_dir().join(format!("fleet-parts-18055-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        let settings = ConsoleSettings { node_history_dir: dir.to_string_lossy().into_owned(), ..Default::default() };
        let fact = unify_fact(&global, &settings);
        assert_eq!(fact["state"], json!("missing"), "no file is missing, never a zero");
        assert_eq!(fact["parts"]["state"], json!("missing"), "no parts file is missing, never a zero");
        std::fs::write(dir.join("unify.json"), r#"{"title": "T", "steps": [{"n": "1", "g": []}]}"#).unwrap();
        let fact = unify_fact(&global, &settings);
        assert_eq!(fact["state"], json!("ok"));
        std::fs::write(global.join("plan-parts.json"), r#"{"schema": "plan-parts/1", "parts": []}"#).unwrap();
        let fact = unify_fact(&global, &settings);
        assert_eq!(fact["state"], json!("ok"));
        assert_eq!(fact["parts"]["state"], json!("ok"));
        std::fs::write(global.join("plan-parts.json"), "{ not json").unwrap();
        let fact = unify_fact(&global, &settings);
        assert_eq!(fact["parts"]["state"], json!("unread"));
        std::fs::write(dir.join("unify.json"), "{ not json").unwrap();
        let fact = unify_fact(&global, &settings);
        assert_eq!(fact["state"], json!("unread"));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&global).ok();
    }

    /// danger: reached-people: a part of the plan that stands (no task, no keeper, nothing landed) stood unseen on the
    /// owner's page; it must come first and red with its words, and a done part must come last, grey.
    #[test]
    fn a_standing_part_is_drawn_first_and_red_and_a_done_part_last() {
        let ms = (now_epoch() * 1000.0) as u64;
        let doc = json!({"schema": "plan-parts/1", "at": (ms / 1000), "why": null, "parts": [
            {"label": "A", "title": "the moving part", "tasks": ["task/1"], "keeper": "node-a",
             "pieces": {"all": 7, "open": 6, "since": (now_epoch() - 60.0) as u64},
             "h2": {"commits": 3, "added": 410, "removed": 12}, "h24": {"commits": 9, "added": 2100, "removed": 300},
             "last": (now_epoch() - 300.0) as u64, "stands": null, "stands_since": null, "done": false},
            {"label": "B", "title": "the done part", "tasks": ["task/2"], "keeper": "fleet-demovc-qwen-2",
             "pieces": {"all": 4, "open": 0, "since": (now_epoch() - 60.0) as u64},
             "h2": {"commits": 1, "added": 5, "removed": 0}, "h24": {"commits": 2, "added": 6, "removed": 1},
             "last": (now_epoch() - 3600.0) as u64, "stands": null, "stands_since": null, "done": true},
            {"label": "C", "title": "the standing part", "tasks": [], "keeper": "",
             "pieces": {"all": 2, "open": 2, "since": (now_epoch() - 3.0 * 3600.0) as u64},
             "h2": {"commits": 0, "added": 0, "removed": 0}, "h24": {"commits": 0, "added": 0, "removed": 0},
             "last": null, "stands": "no task", "stands_since": (now_epoch() - 4.0 * 3600.0) as u64, "done": false}]});
        let html = plan_parts_html(Some(&json!({"state": "ok", "doc": doc})), &Zone::utc());
        let at = |word: &str| html.find(word).unwrap_or_else(|| panic!("{word} not drawn: {html}"));
        assert!(at("the standing part") < at("the moving part"), "a standing part comes first: {html}");
        assert!(at("the moving part") < at("the done part"), "a done part comes last: {html}");
        assert!(html.contains("pill bad"), "a standing part is red: {html}");
        assert!(html.contains("no task"), "its words are said: {html}");
        assert!(html.contains("Keeper: nobody"), "a part with no keeper says nobody: {html}");
        assert!(html.contains("6 of 7 open"), "open pieces are drawn: {html}");
        assert!(html.contains("+410 -12 in 3 commits"), "lines landed are drawn: {html}");
        assert!(html.contains("has not moved since"), "an open count over two hours old says when it last changed: {html}");
        assert!(html.contains(r#"style="color:var(--mut)""#), "a done part is grey: {html}");
    }

    /// danger: reached-people: a part whose reading failed must say UNKNOWN with its reason, never 0; a file over fifteen minutes old says it may be out of date; a file that never arrived keeps the tab as it was.
    #[test]
    fn an_unknown_part_says_unknown_and_never_zero_and_no_file_keeps_the_tab() {
        let ms = (now_epoch() * 1000.0) as u64;
        let doc = json!({"schema": "plan-parts/1", "at": (ms / 1000) - 1200, "why": "the ledger did not read", "parts": [
            {"label": "D", "title": "the part whose reading failed", "keeper": "fleet-demomc",
             "pieces": null, "h2": null, "h24": null, "last": null,
             "stands": null, "stood": "no landing", "stands_since": null, "done": false}]});
        let html = plan_parts_html(Some(&json!({"state": "ok", "doc": doc})), &Zone::utc());
        assert!(html.contains("The parts could not be read: the ledger did not read"), "the writer's reason is drawn above the table: {html}");
        assert!(html.contains(">UNKNOWN<"), "a null count is UNKNOWN in its cell, never 0: {html}");
        assert!(html.contains("nothing landed for over 2 hours"), "a mark moved to `stood` keeps its red word: {html}");
        assert!(!html.contains(">0<") && !html.contains("0 of"), "never 0 in its place: {html}");
        assert!(html.contains("none in 24 h"), "a null last is none in the window the writer looks back, never never: {html}");
        assert!(html.contains("Not updated for 20m"), "a file over fifteen minutes old says so: {html}");
        assert!(html.contains("<thead>"), "the columns are named on a computer, as the other tables name them: {html}");
        // A file that never arrived at all, and one the page was never given.
        assert_eq!(plan_parts_html(Some(&json!({"state": "missing"})), &Zone::utc()), "<p class=\"sub\">The parts are not counted yet.</p>");
        assert!(plan_parts_html(None, &Zone::utc()).contains("The parts are not counted yet"), "{html}");
        assert!(plan_parts_html(Some(&json!({"state": "unread", "why": "not a document"})), &Zone::utc()).contains("not a document"), "an unread file says why: {html}");
    }

    #[test]
    fn a_part_waiting_for_a_clock_names_it_and_is_red() {
        let ms = (now_epoch() * 1000.0) as u64;
        let doc = json!({"schema": "plan-parts/1", "at": (ms / 1000), "why": null, "parts": [
            {"label": "E", "title": "the waiting part", "keeper": "fleet-demomc",
             "pieces": {"all": 1, "open": 1, "since": (now_epoch() - 60.0) as u64},
             "h2": null, "h24": null, "last": null, "stands": "waits", "waits": "the task clock", "done": false},
            {"label": "F", "title": "the waiting part spelled long", "keeper": "fleet-demomc",
             "pieces": {"all": 1, "open": 1, "since": (now_epoch() - 60.0) as u64},
             "h2": null, "h24": null, "last": null, "stands": "waits for a clock", "waits": "the task clock", "done": false}]});
        let html = plan_parts_html(Some(&json!({"state": "ok", "doc": doc})), &Zone::utc());
        assert_eq!(html.matches("waits for a clock: the task clock").count(), 2, "both spellings name the piece it waits for: {html}");
        assert!(html.contains("pill bad"), "it is red like the others: {html}");
    }
}
