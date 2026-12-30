
use crate::backing::PageData;
use crate::look::{self, Ink, Layer, Track};
use crate::look_seats::Hand;
use crate::look_supply::share;
use crate::pages_b1::{code, code_path};
use crate::pages_b2::{arr_field, bopt, fopt, now_epoch, qenc, qopt, row_window, same_cli, sopt, sv_any, uopt, val_str};
use crate::render::{ago_words, esc, utc_ymdhm};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

const LIGHTS: &[&str] = &["red", "orange", "yellow", "green"];

/// The project the address names, when the list read and holds none of that name: no form is drawn for it.
pub(crate) fn no_project<'a>(data: &PageData, query: &'a Map<String, Value>) -> Option<&'a str> {
    let asked = qopt(query, "project").map(str::trim).filter(|p| !p.is_empty())?;
    let doc = data.facts.get("document")?;
    if data.state == "unknown" || sopt(doc, "state").is_some_and(|s| s != "ok") { return None; }
    let raw = doc_array(doc, &["rows", "projects"]);
    (!raw.is_empty() && !raw.iter().any(|r| proj_name(r) == asked)).then_some(asked)
}

/// Where the form that adds a project goes, open on a fleet with none and folded on one with some; crate::http puts it
/// there for the signed-in owner only.
pub(crate) const ADD_FIRST: &str = "<!--add-project:first-->";
pub(crate) const ADD_MORE: &str = "<!--add-project:more-->";

pub(crate) fn add_form(open: bool) -> String {
    let typed = r#"autocapitalize="off" autocorrect="off" spellcheck="false""#;
    format!(
        r#"<details{}><summary>Add a project</summary><div class="presses">{}<label>Folder<input name="folder" required placeholder="/home/op/app" {typed}></label><label>Name<input name="name" placeholder="The folder's last part" {typed}></label><button>Add it</button>{}</div></details>"#,
        if open { " open" } else { "" }, crate::press::form("/api/owner/projects/add", "project-add", &serde_json::json!({})), crate::press::END,
    )
}

pub(crate) fn draw_projects(data: &PageData, query: &Map<String, Value>) -> String {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    if let Some(name) = no_project(data, query) {
        return format!(r#"<h1>Projects</h1><p class="notice">There is no project named {}.</p><p><a href="/projects">Every project</a></p>"#, esc(name));
    }
    let age = age_phrase(doc, data);
    if let Some(st) = sopt(doc, "state").filter(|&s| s != "ok") {
        return format!(r#"<h1>Projects <span class="pill warn">UNKNOWN</span></h1><p class="notice warn">{}: {}</p>{}"#, esc(st), esc(sopt(doc, "why").unwrap_or("")), same_cli(&["fleet projects list"]));
    }
    let raw = doc_array(doc, &["rows", "projects"]);
    let (lf, qf) = (qopt(query, "light").or_else(|| sopt(doc, "light")).unwrap_or(""), qopt(query, "q").or_else(|| sopt(doc, "q")).unwrap_or(""));
    let needle = qf.to_ascii_lowercase();
    let (total, retired, shelf, lights) = project_counts(doc, raw);
    // The red ones are named right under their count.
    let red: Vec<&str> = raw.iter().filter(|r| proj_light(r).0 == "red" && !bopt(r, "retired") && !bopt(r, "shelf")).map(proj_name).collect();
    let red = match red.len() { 0 => None, n if n <= 6 => Some(red.join(", ")), n => Some(format!("{} and {} more", red[..6].join(", "), n - 6)) };
    let tiles: String = LIGHTS.iter().filter_map(|&c| lights.get(c).map(|&n| {
        let sub = red.clone().filter(|_| c == "red").unwrap_or_else(|| format!("{} marked {c}", if n == 1 { "project" } else { "projects" }));
        tile(&format!("?light={}", qenc(c)), c, &n.to_string(), &sub, matches!(c, "red" | "orange"))
    })).collect();
    let form = format!(r#"<form class="find"><input type="hidden" name="light" value="{}"><input name="q" value="{}" placeholder="Find a project" aria-label="Find a project"></form>"#, esc(lf), esc(qf));
    let which = if !lf.is_empty() {
        format!(r#"showing marked {} only, <a href="/projects">every project</a>"#, esc(lf))
    } else if retired + shelf > 0 {
        format!("left out: {retired} retired projects and {shelf} repositories nobody works on")
    } else { String::new() };
    let sep = if which.is_empty() { "" } else { "; " };
    let ws = doc.get("work_state");
    let listed: Vec<&Value> = raw.iter().filter(|r| {
        let (nm, col) = (proj_name(r), proj_light(r).0);
        (lf.is_empty() || col == lf) && (needle.is_empty() || nm.to_ascii_lowercase().contains(&needle)) && (!needle.is_empty() || (!bopt(r, "retired") && !bopt(r, "shelf")))
    }).collect();
    let (page, nav) = row_window(&listed, query, "page", "/projects", 8);
    let cards: String = page.iter().map(|r| project_card(r, ws, crate::signed::withheld(data))).collect();
    let mut note = String::new();
    let failed = bopt(doc, "lands_failed");
    if failed { note.push_str(r#"<p class="notice warn">Landed changes could not be read.</p>"#); }
    let missing: Vec<&str> = [(ws.and_then(|w| sopt(w, "state")) == Some("reading")).then_some("open work"), (!failed && doc.get("lands_read").and_then(Value::as_bool) == Some(false)).then_some("landed changes")].into_iter().flatten().collect();
    if !missing.is_empty() { note.push_str(&format!(r#"<p class="notice">Still reading {}; it fills in on the next refresh.</p>"#, missing.join(", "))); }
    if let Some(w) = ws.filter(|w| sopt(w, "state").is_some_and(|s| s != "ok" && s != "reading")) { note.push_str(&format!(r#"<p class="notice warn">Open work was not read: {}</p>"#, esc(sopt(w, "why").or_else(|| sopt(w, "state")).unwrap_or("unknown")))); }
    for l in str_list(doc, "work_notes") { note.push_str(&format!(r#"<p class="notice warn">{}</p>"#, esc(&l))); }
    if let Some(sum) = doc.get("unscoped_work").and_then(Value::as_object).map(|m| m.values().filter_map(Value::as_u64).sum::<u64>()).filter(|&n| n > 0) { note.push_str(&format!(r#"<p class="sub">(no project) {sum} open tasks, listed on Work.</p>"#)); }
    let old = old_tasks_clause(doc.get("old_tasks"));
    if let Some(burn) = doc.get("burndown").filter(|b| b.is_object()) {
        let mut tot = burn.get("total").and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(day) = burn.get("day") { tot.insert("day".into(), day.clone()); }
        let clause = old.as_deref().map_or_else(String::new, |c| format!("; {c}"));
        note.push_str(&format!(r#"<p class="sub">Burn-down: {}; {}{}.</p>"#, esc(&burndown_scope(burn)), esc(&burndown_line(Some(&Value::Object(tot)))), esc(&clause)));
    } else if !listed.iter().any(|r| r.get("burndown").is_some_and(|b| b.is_object())) {
        match &old {
            Some(c) => note.push_str(&format!(r#"<p class="sub">No day counted yet; {}.</p>"#, esc(c))),
            None => note.push_str(r#"<p class="sub">No day counted yet.</p>"#),
        }
    }
    let fab_now = doc.get("fab_now").filter(|f| f.is_object()).map_or_else(String::new, fab_now_html);
    let ship_card = doc.get("ship").filter(|s| s.is_object()).map_or_else(String::new, |s| ship_card_html(s, crate::signed::withheld(data)));
    let s = if total == 1 { "" } else { "s" };
    let cards = if !cards.is_empty() { cards } else if !needle.is_empty() || !lf.is_empty() { r#"<p class="sub">No project matches.</p>"#.to_owned() } else {
        let none = match retired + shelf { 0 => "No projects yet.".to_owned(), 1 => "1 is retired or not worked on.".to_owned(), n => format!("{n} are retired or not worked on.") };
        format!(r#"<p class="sub">{none}</p>"#)
    };
    let add = if total + retired + shelf == 0 { ADD_FIRST } else { ADD_MORE };
    format!(r#"<h1>Projects <small>{total} project{s} the registry knows, not retired or shelved, {age}{sep}{which}</small></h1>{fab_now}<div class="tiles">{tiles}</div>{note}{form}<div class="nodes">{}</div>{nav}{add}{ship_card}{}"#, cards, same_cli(&["fleet projects list", "fleet team KEY", "fleet ship mode --project P --json", "fab task list --all-projects --json"]))
}

fn project_counts(doc: &Value, rows: &[Value]) -> (u64, u64, u64, BTreeMap<String, u64>) {
    if let Some(c) = doc.get("counts").filter(|v| v.is_object()) {
        let read_map = |k| c.get(k).and_then(Value::as_object).map(|m| m.iter().filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n))).collect()).unwrap_or_default();
        return (uopt(doc, "total").or_else(|| uopt(c, "total")).unwrap_or(rows.len() as u64), uopt(c, "retired").unwrap_or(0), uopt(c, "shelf").unwrap_or(0), read_map("lights"));
    }
    let ((mut tot, mut ret, mut sh), mut lights) = ((0, 0, 0), BTreeMap::new());
    for r in rows {
        if bopt(r, "retired") { ret += 1; } else if bopt(r, "shelf") { sh += 1; } else {
            tot += 1;
            let col = proj_light(r).0;
            if LIGHTS.contains(&col) { *lights.entry(col.to_owned()).or_default() += 1; }
        }
    }
    (tot, ret, sh, lights)
}

fn proj_name(r: &Value) -> &str { sv_any(r, &["project", "name", "key", "id"]) }

pub(crate) fn proj_light(r: &Value) -> (&str, bool, &str, &str) {
    if let Some(l) = r.get("light").filter(|v| v.is_object()) {
        return (sopt(l, "colour").or_else(|| sopt(l, "color")).unwrap_or(""), bopt(l, "authored"), sopt(l, "by").unwrap_or("?"), sopt(l, "reason").unwrap_or(""));
    }
    (sopt(r, "light").or_else(|| sopt(r, "colour")).or_else(|| sopt(r, "state")).unwrap_or(""), false, "?", "")
}

/// How many of a project's lanes an agent holds, in the words Lanes and Projects both say.
pub(crate) fn lanes_words(held: Option<u64>, total: Option<u64>) -> String {
    if total == Some(0) { return "no branches".into(); }
    let (held, of) = (held.map_or_else(|| "not read".to_owned(), |n| n.to_string()), total.map_or_else(|| "?".to_owned(), |n| n.to_string()));
    if total == Some(1) { format!("{held} of 1 branch has an agent") } else { format!("{held} of {of} branches have an agent") }
}

/// Its light as a pill.
fn light_pill(r: &Value, more: &str) -> String {
    let col = proj_light(r).0;
    if col.is_empty() { return String::new(); }
    format!(r#"<span class="pill {}">{}{more}</span>"#, match col { "red" => "bad", "orange" => "warn", "green" => "ok", _ => "" }, esc(col))
}

/// Who set its light, and why; empty where nobody did.
fn light_said(r: &Value, withheld: bool) -> String {
    match proj_light(r) {
        (_, false, ..) => String::new(),
        (_, _, by, "") => format!("set by {by}; {}", if withheld { crate::signed::SIGN_IN_WHY } else { "no reason was given" }),
        (_, _, by, why) => format!("set by {by}: {why}"),
    }
}

/// The agents that lead it, or why its team does not read.
fn leads(r: &Value) -> Result<Vec<&str>, &str> {
    let team = r.get("team").unwrap_or(&Value::Null);
    match sopt(team, "problem").filter(|p| *p != "authored team absent") {
        Some(why) => Err(why),
        None => Ok(arr_field(team, "members").iter().filter(|m| m["role"] == "lead").filter_map(|m| m["seat"].as_str()).collect()),
    }
}

/// HTML.
fn ship_words(r: &Value) -> String {
    r.get("ship").filter(|v| v.is_object()).map_or_else(|| esc(sopt(r, "ship_mode").or_else(|| sopt(r, "mode")).unwrap_or("gated, the default")), |s| ship_mode_line(Some(s)))
}

/// Opens the fold of what is set once on a project's page; its forms (crate::owner_forms) go in behind it (http.rs).
pub(crate) const SET_ONCE: &str = "<details><summary>Settings of this project</summary>";

/// The row of the project the address names, on a list that read.
pub(crate) fn named<'a>(data: &'a PageData, query: &Map<String, Value>) -> Option<&'a Value> {
    let asked = qopt(query, "project").map(str::trim).filter(|p| !p.is_empty())?;
    let doc = data.facts.get("document").filter(|doc| data.state != "unknown" && sopt(doc, "state").is_none_or(|s| s == "ok"))?;
    doc_array(doc, &["rows", "projects"]).iter().find(|r| proj_name(r) == asked)
}

/// What a project's page says where its lead is a name that reads no message.
fn unread_lead(lead: &str, project: &str) -> String {
    format!(r#"<p>{} leads it, and no agent of that name reads messages here. <a href="/seats?tab=team&amp;project={}">Choose its lead</a></p>"#, esc(lead), qenc(project))
}

/// One project's own page, for the one whose project it is: how it stands, what landed last (`land`: when, and its title),
/// what is under way, and the box to its lead. What is set once stands folded at the end (crate::navplan). `reads` says whether a message to an agent
/// of that name is read (chat's own rule): a project added from a shell is led by `admin`, who is none.
pub(crate) fn draw_project(data: &PageData, r: &Value, land: Option<(i64, String)>, reads: impl Fn(&str) -> bool, hand: Hand<'_>) -> String {
    let (name, withheld, now) = (proj_name(r), crate::signed::withheld(data), now_epoch());
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let (own_q, home_q) = (qenc(name), qenc(sopt(r, "home").unwrap_or(name)));
    let ago = |at: f64| format!("{} ago", ago_words((now - at).max(0.0) as i64));
    let seat = |s: &str| format!(r#"<a href="/seats?seat={}">{}</a>"#, qenc(s), esc(s));
    let leads = leads(r);
    let lead = leads.as_ref().ok().and_then(|all| all.first().copied());
    let word = r.get("said").unwrap_or(&Value::Null);
    let word = match (sopt(word, "text").filter(|t| !t.trim().is_empty()), fopt(word, "ts")) {
        (Some(text), Some(ts)) => format!(r#"<p class="say">{}</p><p class="sub">{}{}, {}</p>"#, esc(text), if bopt(word, "stuck") { r#"<span class="pill warn">something is in the way</span> "# } else { "" }, seat(sopt(word, "by").or(lead).unwrap_or("its lead")), ago(ts)),
        _ if lead.is_none() => String::new(),
        _ if withheld => format!(r#"<p class="sub">What its lead says of it: {}.</p>"#, crate::signed::SIGN_IN),
        _ => r#"<p class="sub">Its lead has not said yet how it stands.</p>"#.to_owned(),
    };
    let landed = match &land {
        Some((at, title)) => (format!(" <small>{}</small>", ago(*at as f64)), format!(r#"<a href="/landed?project={home_q}">{}</a>"#, esc(if title.is_empty() { "a change" } else { title }))),
        None if r.get("land").is_some_and(Value::is_object) || bopt(doc, "lands_failed") || r.get("land_problem").is_some_and(Value::is_object) => (String::new(), "Its landed changes could not be read just now.".to_owned()),
        None if doc.get("lands_read") == Some(&Value::Bool(false)) => (String::new(), "Still being read.".to_owned()),
        None => (String::new(), "Nothing has landed yet.".to_owned()),
    };
    let count = |key: &str| r.get("work").and_then(|w| uopt(w, key)).unwrap_or(0);
    let (building, review, todo) = (count("building"), count("review"), count("todo"));
    let work = doc.get("work_state").and_then(|w| sopt(w, "state"));
    let under = if work != Some("ok") && !r.get("work").is_some_and(Value::is_object) {
        format!("<h2>Under way</h2><p>{}</p>", if work == Some("reading") { "Still being read." } else { "Its open work was not read." })
    } else {
        let titles: Vec<String> = arr_field(r, "doing").iter().map(|t| format!("<li>{}</li>", esc(fleetd_infra::intent::bare(sopt(t, "title").unwrap_or("a task"))))).collect();
        let more = (building + review).saturating_sub(titles.len() as u64);
        let more = if more > 0 && !titles.is_empty() { format!("{more} more under way, ") } else { String::new() };
        let head = if building + review == 0 { "nothing now".to_owned() } else { [(building, "being built"), (review, "in review")].iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{n} {what}")).collect::<Vec<_>>().join(", ") };
        format!(r#"<h2>Under way <small>{head}</small></h2>{}<p class="sub"><a href="/work?project={own_q}">{more}{todo} to do</a></p>"#, if titles.is_empty() { String::new() } else { format!("<ul>{}</ul>", titles.concat()) })
    };
    let team = format!("/seats?tab=team&amp;project={own_q}");
    let tell = match (&leads, lead) {
        (Err(why), _) => format!(r#"<p>Its team did not read ({}), so there is nobody to write to. <a href="{team}">Its team</a></p>"#, esc(why)),
        (_, None) => format!(r#"<p>Nobody leads it yet, so nobody would read what you want. <a href="{team}">Choose its lead</a></p>"#),
        (_, Some(lead)) if !reads(lead) => unread_lead(lead, name),
        (_, Some(lead)) if hand.signed_in && hand.can_dm => format!(r#"{}<p class="sub"><a href="/on-you?tab=asked">What you asked</a> shows what became of it.</p>"#, crate::look_seats::write_box(lead, hand)),
        (_, Some(lead)) => format!(r#"<p>{} leads it. {}</p>"#, seat(lead), if hand.signed_in { "This page cannot write to it." } else { "Sign in to write to it." }),
    };
    let light = light_said(r, withheld);
    let no_press = data.facts.get("no_door").and_then(Value::as_str).filter(|_| !hand.press).map_or_else(String::new, |why| format!(r#"<p class="notice warn">{}</p>"#, esc(why)));
    format!(
        r#"<section class="panel proj" data-view="projects"><h1>{} {}{}</h1>{word}<h2>Last landed{}</h2><p>{}</p>{under}<!--project-lead--><h2>Tell the lead what you want</h2>{tell}<!--stop-press-->{SET_ONCE}{no_press}<dl><dt>Light</dt><dd>{}</dd><dt>Ships</dt><dd>{}</dd><dt>Team</dt><dd><a href="{team}">Change the team</a></dd>{}</dl></details><p class="sub"><a href="/projects">Every project</a></p></section>"#,
        esc(name), light_pill(r, ""), if bopt(r, "retired") { r#" <span class="pill">retired</span>"# } else { "" }, landed.0, landed.1,
        if light.is_empty() { "nobody has set one".to_owned() } else { esc(&light) }, ship_words(r),
        sopt(r, "path").map_or_else(String::new, |p| format!("<dt>Folder</dt><dd>{}</dd>", code_path(p))),
    )
}

fn project_card(r: &Value, ws: Option<&Value>, withheld: bool) -> String {
    let (name, home) = (proj_name(r), sopt(r, "home").unwrap_or_else(|| proj_name(r)));
    let (pill, said) = (light_pill(r, if proj_light(r).1 { " SET" } else { "" }), light_said(r, withheld));
    // Who else is on it stands on the Team page alone (crate::pages_people_trace team).
    let lead = match leads(r).as_deref() {
        Err(p) => format!("team: {p}"),
        Ok([]) => "no lead".to_owned(),
        Ok([one]) => (*one).to_owned(),
        Ok(several) => format!("{} leads: {}", several.len(), several.join(", ")),
    };
    let work_line = if let Some(w) = ws.filter(|w| sopt(w, "state") != Some("ok")) {
        let st = sopt(w, "state").unwrap_or("unknown");
        if st == "reading" { "reading".into() } else { format!("not read: {}", sopt(w, "why").unwrap_or(st)) }
    } else if let Some(w) = r.get("work").filter(|v| v.is_object()) {
        let more = |key: &str, word: &str| uopt(w, key).filter(|&n| n > 0).map_or_else(String::new, |n| format!(", {n} {word}"));
        let counts = |key: &str| uopt(w, key).map_or_else(|| "not read".to_owned(), |n| n.to_string());
        format!("{} to do, {} being built, {} in review{}{}{}", counts("todo"), counts("building"), counts("review"), more("held", "on hold"), more("abandoned", "abandoned"), more("unread", "with no state read"))
    } else { "no open task read".into() };
    let lane_line = r.get("lanes").filter(|v| v.is_object()).map_or_else(|| "not read".into(), |l| lanes_words(uopt(l, "held"), uopt(l, "total")));
    let land_line = if let Some(p) = r.get("land_problem").filter(|v| v.is_object()) { format!("{}: {}", sopt(p, "state").unwrap_or("unknown"), sopt(p, "why").unwrap_or("")) }
        else if let Some(l) = r.get("land").filter(|v| v.is_object()) { format!("landed {} ago", ago_words(iopt(l, "age_s").unwrap_or(0))) } else { "no land on file".into() };
    let ship_line = ship_words(r);
    let (own_q, home_q) = (qenc(name), qenc(home));
    let also = if home != name && !home.is_empty() { format!(r#" <small>filed under <a href="/projects?q={}">{}</a></small>"#, esc(&home_q), esc(home)) } else { String::new() };
    let ret = if bopt(r, "retired") { r#" <span class="pill">retired</span>"# } else { "" };
    // A folder path is a path: it must break after each slash only, never inside a
    // segment ("…avoca / do-finance"). code_path (pages_b1.rs:33) gives the <wbr> after
    // each slash inside <code>; the prose fallbacks are not paths, so they stay esc.
    let foot_html = match sopt(r, "path") {
        Some(p) => code_path(p),
        None => esc(sopt(r, "summary").or_else(|| sopt(r, "description")).or_else(|| sopt(r, "why")).unwrap_or("")),
    };
    let lnk = |p: String, t: &str| format!(r#"<a href="{}">{}</a>"#, esc(&p), esc(t));
    let mut burn = burndown_line(r.get("burndown"));
    if let Some(v) = r.get("old_tasks").filter(|v| v.is_object()) {
        if uopt(v, "open").unwrap_or(0) != 0 {
            if let Some(c) = old_tasks_clause_where(Some(v), "") {
                if !burn.is_empty() { burn.push_str("; "); }
                burn.push_str(&c);
            }
        }
    }
    let burn_pair = if burn.is_empty() { String::new() } else { format!(r#"<dt>Burn-down</dt><dd>{}</dd>"#, esc(&burn)) };
    format!(r#"<div class="node"><h3>{pill} <a href="/projects?project={own_q}">{}</a>{ret}{also}</h3><p class="sub">{}</p><dl><dt>Lead</dt><dd>{}</dd><dt>Work</dt><dd>{}</dd>{burn_pair}<dt>Branches</dt><dd>{}</dd><dt>Last land</dt><dd>{}</dd><dt>Ship</dt><dd>{}</dd></dl><p class="sub">{}</p></div>"#, esc(name), esc(&said), lnk(format!("/seats?tab=team&project={own_q}"), &lead), lnk(format!("/work?project={own_q}"), &work_line), lnk(format!("/lanes?project={home_q}"), &lane_line), lnk(format!("/landed?project={home_q}"), &land_line), ship_line, foot_html)
}

fn fab_now_html(card: &Value) -> String {
    let st = sopt(card, "state").unwrap_or("reading");
    let body = if st == "reading" { r#"<p class="sub">Reading fab capacity. It fills in on the next refresh.</p>"#.into() }
        else if st != "ok" { format!(r#"<p class="notice warn">{}: {}</p>"#, esc(st), esc(sopt(card, "why").unwrap_or(""))) }
        else {
            let cards: String = arr_field(card, "nodes").iter().map(|n| {
                let tone = sopt(n, "tone").unwrap_or("");
                let pill = if tone.is_empty() { String::new() } else { format!(r#" <span class="pill {}">held/used {}</span>"#, esc(tone), fopt(n, "ratio").map_or_else(|| "over".into(), |r| if r.is_infinite() { "over".into() } else { format!("{r:.2}") })) };
                let use_s = fopt(n, "use").map_or_else(String::new, |u| format!(" (used/budget {}%)", (100.0 * u).round() as i64));
                let over = match fopt(n, "grant_ratio") { None => "?".into(), Some(r) if r.is_infinite() => "over".into(), Some(r) => format!("{r:.2}") };
                let past = n.get("window").filter(|w| fopt(w, "held_used").is_some()).map_or_else(String::new, |w| format!("; {}h held/used {:.2} by core-seconds over {} runs", fmt_g(fopt(w, "window_s").unwrap_or(0.0) / 3600.0), fopt(w, "held_used").unwrap_or(0.0), uopt(w, "runs").unwrap_or(0)));
                format!(r#"<div class="node"><h3>{}{pill}</h3><p class="sub">grant {} (grant/used {over}), held {}, used {}, free {}, budget {}{use_s}{}</p></div>"#, esc(sopt(n, "host").unwrap_or("?")), opt_cores(n, "granted"), opt_cores(n, "claimed"), opt_cores(n, "used"), opt_cores(n, "free"), opt_cores(n, "budget"), esc(&past))
            }).collect();
            // An absent `queued` is not-read, never 0 (a card without the field is a partial or older read, and
            // "0 queued" would be a count nobody took); an absent oldest wait is unknown, never "0s".
            let (queued, oldest) = match (uopt(card, "queued"), iopt(card, "oldest_s")) {
                (Some(q), Some(o)) => (q.to_string(), ago_words(o)),
                (Some(q), None) => (q.to_string(), "unknown".to_owned()),
                (None, o) => ("not read".to_owned(), o.map_or_else(|| "unknown".to_owned(), ago_words)),
            };
            let (qt, qt_word) = match (sopt(card, "queue_tone"), iopt(card, "oldest_s")) {
                (Some(qt), _) => (qt, if qt == "ok" { "under 10 min" } else { "10 min or more" }),
                (None, Some(_)) => ("ok", "under 10 min"),
                (None, None) => ("unknown", "not read"),
            };
            format!(r#"<div class="nodes">{}</div><p>Queued {queued}, oldest {oldest} <span class="pill {}">{}</span></p>"#, if cards.is_empty() { r#"<p class="sub">No node in this capacity read.</p>"# } else { &cards }, esc(qt), qt_word)
        };
    format!(r#"<h2 id="fab-now">Fab now <small>held/used at most 2.0, oldest wait under 10 min</small></h2>{body}<p class="sub">{}</p><p class="sub">{}</p>{}"#, esc(sopt(card, "lag").unwrap_or("release lag unread")), esc(sopt(card, "reds").unwrap_or("timing reds unread")), same_cli(&["fab capacity --json", "fleet q pulse"]))
}

fn ship_card_html(ship: &Value, withheld: bool) -> String {
    if sopt(ship, "state") != Some("ok") { return format!(r#"<h2 id="ship">Ship mode</h2><p class="notice warn">{}</p>"#, esc(sopt(ship, "why").unwrap_or("ship modes unread"))); }
    let modes = || ship.get("modes").and_then(Value::as_object).into_iter().flatten();
    let because = |m| crate::signed::said(withheld, m, &["because"]);
    let col = crate::signed::Column::of("Because", modes().map(|(_, m)| because(m)));
    let rows: String = modes().map(|(n, m)| {
        let mode = if m.is_null() { "reading".into() } else { ship_mode_line(Some(m)) };
        format!("<tr>{}</tr>", col.row(vec![format!("<td><b>{}</b></td>", esc(n)), format!("<td>{mode}</td>"), format!("<td>{}</td>", esc(because(m).unwrap_or("no reason was given")))], 2).concat())
    }).collect();
    let inner = if rows.is_empty() { r#"<p class="sub">Every project ships gated.</p>"#.into() } else { format!(r#"{}<div class="scroll"><table class="cols"><thead><tr>{}</tr></thead><tbody>{rows}</tbody></table></div>"#, col.line(), col.row(vec!["<th>Project</th>", "<th>Mode</th>", "<th>Because</th>"], 2).concat()) };
    format!(r#"<h2 id="ship">Ship mode <small>a project ships gated unless it carries a fast word; a fast word expires</small></h2>{inner}"#)
}

/// HTML. A fast word's end is a `<time>`, so it reads in his own local time, as the press's answer does.
fn ship_mode_line(mode: Option<&Value>) -> String {
    let Some(m) = mode.filter(|v| v.is_object()) else { return "gated, the default".into() };
    if let Some(e) = sopt(m, "error") { return format!("gated (its word did not read: {})", esc(e)); }
    let ends = || {
        let at = match m.get("expires_at") {
            Some(Value::String(s)) => fleetd_infra::time::UtcTimestamp::parse_iso_utc(s),
            v => v.and_then(Value::as_f64).and_then(|f| fleetd_infra::time::UtcTimestamp::from_unix_parts(f as i64, 0)),
        };
        at.map_or_else(|| esc(&fmt_date(m.get("expires_at"))), |at| crate::render::local_time_tag(at, &fleetd_infra::time::Zone::local()))
    };
    if sopt(m, "effective") == Some("fast") { return format!("fast until {}, set by {}", ends(), esc(sopt(m, "set_by").unwrap_or("?"))); }
    if sopt(m, "mode") == Some("fast") { format!("gated (its fast word expired {})", ends()) } else { "gated".into() }
}

fn burndown_line(b: Option<&Value>) -> String {
    // "No day counted yet" is said once for the page (draw_projects), never on every card that lacks one.
    let Some(b) = b.filter(|v| v.is_object()) else { return String::new() };
    let o = uopt(b, "open").unwrap_or(0);
    format!("{o} open problem{} on {}; opened {}, closed {}, net {:+}", if o == 1 { "" } else { "s" }, sopt(b, "day").unwrap_or("?"), uopt(b, "opened").unwrap_or(0), uopt(b, "closed").unwrap_or(0), iopt(b, "net").unwrap_or(0))
}

fn old_tasks_clause(v: Option<&Value>) -> Option<String> {
    old_tasks_clause_where(v, " in working projects")
}

/// The same clause on one project's card names no wider scope: the card is the scope.
fn old_tasks_clause_where(v: Option<&Value>, scope: &str) -> Option<String> {
    let v = v.filter(|v| v.is_object())?;
    let n = uopt(v, "open")?;
    let (k, m) = (uopt(v, "undated").unwrap_or(0), uopt(v, "week_ago").unwrap_or(0));
    Some(format!("{} open task{} older than 30 days{}, {} a week ago, of them {} without a date", n, if n == 1 { "" } else { "s" }, scope, m, k))
}

fn burndown_scope(burn: &Value) -> String {
    let ns: Vec<&str> = burn.get("projects").and_then(Value::as_object).map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default();
    let when = fopt(burn, "at").map_or_else(|| "at an unknown time".into(), |at| format!("{} ago", ago_words((now_epoch() - at).max(0.0) as i64)));
    format!("{} only, counted {when}", if ns.is_empty() { "no project".into() } else { ns.join(" and ") })
}

pub(crate) fn break_identities(s: &str) -> String {
    let e = esc(s);
    let mut out = String::with_capacity(e.len() + 8);
    // Walk the escaped string token by token (a token runs to the next whitespace).
    // A token is breakable when it carries an "@" (an account name) or an "_" (a
    // setting name like "capacity.banked_resets"); the lookahead is what lets the
    // "." BEFORE the "_" break too. In a breakable token a <wbr> is offered after
    // "@" and "_", and before each ".". A token with neither (a number like
    // "0.50%/h", a plain word) is never broken, so the cure never splits it.
    for token in e.split_inclusive(' ') {
        let breakable = token.contains('@') || token.contains('_');
        if !breakable { out.push_str(token); continue; }
        for ch in token.chars() {
            match ch {
                '@' | '_' => { out.push(ch); out.push_str("<wbr>"); }
                '.' => { out.push_str("<wbr>"); out.push('.'); }
                _ => out.push(ch),
            }
        }
    }
    out
}

/// The Accounts tab of /capacity: each pool's accounts, the budgets he declared and what the accounts cost.
pub(crate) fn accounts_tab(doc: &Value, door: Option<&str>, query: &Map<String, Value>, withheld: bool) -> String {
    let more = draw_supply(doc, door, query, withheld);
    if let Some(st) = sopt(doc, "state").filter(|&s| s != "ok") {
        return format!(r#"<p class="notice warn">No pool reading: {}.</p>{more}"#, esc(sopt(doc, "why").unwrap_or(st)));
    }
    let cards: String = if let Some(pools) = doc.get("pools").and_then(Value::as_array) {
        pools.iter().map(|p| quota_pool_card(p, doc.get("reset_inventory"))).collect()
    } else if let Some(accts) = doc.get("accounts").and_then(Value::as_array) {
        let mut by_fam: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
        for a in accts { by_fam.entry(sopt(a, "family").unwrap_or("pool").to_owned()).or_default().push(a); }
        by_fam.iter().map(|(f, rs)| flat_family_card(f, rs)).collect()
    } else { String::new() };
    let pools = if cards.is_empty() && more.is_empty() { r#"<p class="sub">No quota accounts recorded.</p>"#.into() } else { cards };
    let gave = doc.get("plan_value").map_or_else(String::new, crate::plan_value::draw);
    format!("{gave}{pools}{more}")
}

/// Whether the planner's word for a pool is to use it up before it refills.
pub(crate) fn planned_burn(p: &Value) -> bool { sopt(p, "state") == Some("BURN") }

/// The word a pool's budget was given; crate::capacity_page `verdict` is what a page shows. AHEAD is ahead of its budget: it burns too fast, which is
/// never good news. UNKNOWN is about its speed; a pool can be empty, or its room read, all the same.
pub(crate) fn pool_words(p: &Value) -> (&str, &'static str) {
    match sopt(p, "state").unwrap_or("UNKNOWN") {
        _ if sopt(p, "act") == Some("spent") => ("empty", "bad"),
        "SPENT" => ("empty", "bad"),
        "AHEAD" => ("burning too fast", "warn"),
        "BEHIND" => ("room to spare", "ok"),
        "ON PACE" => ("on pace", "ok"),
        "UNKNOWN" => match fopt(p, "left_pct") {
            Some(left) if left <= 0.0 => ("empty", "bad"),
            Some(_) => ("speed not read", "unknown"),
            None => ("not read", "unknown"),
        },
        "BURN" => ("spend it before it refills", "ok"),
        "MIDDLE" => ("spend it evenly", "ok"),
        "SIP" => ("spend it slowly", "ok"),
        "RESERVED" => ("kept in reserve", "ok"),
        "WALLED" | "EMPTY" => ("empty", "bad"),
        other => (other, "ok"),
    }
}

/// What the accounts cost a month. A row with no price is left out of the sum, so the sum is a floor and says so, with
/// the newest date anyone edited a row.
fn monthly_words(acc: &Value, rows: &[Value]) -> String {
    let sum = fmt_g(fopt(acc, "monthly").unwrap_or(0.0));
    let unpriced = rows.iter().filter(|r| r.get("price_month").and_then(val_num_or_str).is_none_or(|p| p.trim().is_empty())).count();
    let edited = rows.iter().filter_map(|r| sopt(r, "updated_at")).filter_map(|at| at.get(..10)).max().map_or_else(String::new, |d| format!(", last edited {d}"));
    if unpriced == 0 { format!("about ${sum} a month{edited}") } else { format!("at least ${sum} a month, {unpriced} with no price set{edited}") }
}

fn quota_pool_card(p: &Value, reset_inv: Option<&Value>) -> String {
    let spent = sopt(p, "act") == Some("spent");
    let floor_note = if !spent && fopt(p, "left_pct").is_none() {
        fopt(p, "left_floor_pct").map(|_| {
            let total = uopt(p, "accounts").unwrap_or(0);
            let unread = uopt(p, "unread_count").unwrap_or(0);
            if total > 0 && unread > 0 && total > unread {
                format!(" (floor across {} of {total} read)", total - unread)
            } else {
                " (floor)".into()
            }
        }).unwrap_or_default()
    } else {
        String::new()
    };
    let left = if p["weekly"] == true {
        fopt(p, "left_pct").zip(fopt(p, "capacity_pct")).map_or_else(|| "no reading".into(), |(left, cap)| format!("{:.0}% left", share(left, Some(cap))))
    } else if spent {
        "spent".into()
    } else if let Some(pct) = fopt(p, "left_pct") {
        format!("{:.0}% left", share(pct, fopt(p, "capacity_pct")))
    } else if let Some(floor) = fopt(p, "left_floor_pct") {
        format!("≥{:.0}% left", share(floor, fopt(p, "capacity_pct")))
    } else {
        "no reading".into()
    };
    let (st_w, st_cls) = crate::capacity_page::verdict(p);
    let fam = sopt(p, "family").unwrap_or("");
    // The banked-resets column exists only where the family has banked resets (codex); a pool without that feature has
    // nothing to bank, so the column is left out whole (header and cells) rather than filled with "none".
    let has_banked = fam == "codex";
    let banked_th = if has_banked { r#"<th>Banked resets</th>"#.to_owned() } else { String::new() };
    let rows: String = p.get("draw").or_else(|| p.get("account_rows")).and_then(Value::as_array).map_or(&[][..], Vec::as_slice).iter().map(|a| {
        let (lbl, rc) = (sopt(a, "label").or_else(|| sopt(a, "account")).unwrap_or(""), quota_resets_cell(fam, a, reset_inv));
        let banked_td = if has_banked { format!(r#"<td class="nowrap" data-l="Banked resets">{}</td>"#, if rc.is_empty() { r#"<span class="sub">none</span>"#.to_owned() } else { rc }) } else { String::new() };
        if let Some(why) = sopt(a, "why") {
            let pn = fopt(a, "pool_pct").map_or_else(String::new, |v| format!("; counts {} in the pool", pct_str(Some(v))));
            let ag = aged_text(a);
            let an = if ag.is_empty() { String::new() } else { format!("; last reading {ag}") };
            format!(r#"<tr><td data-l="Account">{}</td><td colspan="4" class="sub">not drawn: {}{}{}</td>{}</tr>"#, break_identities(lbl), esc(why), esc(&pn), esc(&an), banked_td)
        } else {
            let rate = fopt(a, "use_pct_per_h").map_or_else(|| "--".into(), |v| format!("{v:.1}%"));
            let rst = a.get("reset_h").and_then(Value::as_str).map_or_else(|| fopt(a, "reset_h").map_or_else(|| "--".into(), fleetd_infra::time::span_hours), String::from);
            format!(r#"<tr><td data-l="Account">{}</td><td class="num" data-l="Its own left">{}</td><td class="num" data-l="Counts in the pool">{}</td><td class="num" data-l="Resets in">{}</td><td class="num" data-l="Can spend an hour">{}</td>{}</tr>"#, break_identities(lbl), pct_str(fopt(a, "left_pct")), share_str(a), esc(&rst), esc(&rate), banked_td)
        }
    }).collect();
    let tbl = if rows.is_empty() { String::new() } else { format!(r#"<div class="scroll"><table class="cols cols-quota labelled"><thead><tr><th>Account</th><th>Its own left</th><th>Counts in the pool</th><th>Resets in</th><th>Can spend an hour</th>{}</tr></thead><tbody>{rows}</tbody></table></div>"#, banked_th) };
    let says = [sopt(p, "says").unwrap_or("").to_owned(), uopt(p, "accounts").map_or_else(String::new, |n| format!("{n} account{}", if n == 1 { "" } else { "s" }))];
    // What the pool is to do stands behind how it does.
    let planner = sopt(p, "state").filter(|s| matches!(*s, "MIDDLE" | "SIP" | "RESERVED")).map(|_| pool_words(p).0).filter(|plan| *plan != st_w).map_or_else(String::new, |plan| format!("the plan: {plan}"));
    let says = says.iter().chain([&planner]).filter(|s| !s.is_empty()).map(String::as_str).collect::<Vec<_>>().join("; ");
    format!(r#"<details class="pool"><summary>{} <span class="pill {}">{}</span> <b>{}</b><small>{}</small></summary><p class="sub">{}</p>{tbl}</details>"#, esc(sopt(p, "name").unwrap_or("pool")), st_cls, esc(st_w), esc(&left), esc(&floor_note), esc(&says))
}

fn flat_family_card(fam: &str, accts: &[&Value]) -> String {
    // The banked-resets column exists only where the family has banked resets (codex); left out whole otherwise.
    let has_banked = fam == "codex";
    let banked_th = if has_banked { r#"<th>Banked resets</th>"#.to_owned() } else { String::new() };
    let rows: String = accts.iter().map(|a| {
        let banked_td = if has_banked {
            let rc = banked_cell(uopt(a, "banked_resets").unwrap_or(0));
            format!(r#"<td class="nowrap" data-l="Banked resets">{}</td>"#, if rc.is_empty() { r#"<span class="sub">none</span>"#.to_owned() } else { rc })
        } else { String::new() };
        format!(r#"<tr><td data-l="Account">{}</td><td class="num" data-l="Its own left">{}</td><td class="num" data-l="Counts in the pool">{}</td><td class="num" data-l="Resets in">{}</td><td class="num" data-l="Can spend an hour">{}</td>{}</tr>"#, break_identities(&pick(a, &["account", "label", "name", "id"])), esc(&pick(a, &["left", "remaining"])), esc(&pick(a, &["pool"])), esc(&pick(a, &["resets_in", "resets"])), esc(&pick(a, &["use_per_hour", "rate"])), banked_td)
    }).collect();
    format!(r#"<div class="node"><h3>{} <span class="pill ok">pool</span></h3><p class="sub">{} account{}</p><div class="scroll"><table class="cols cols-quota labelled"><thead><tr><th>Account</th><th>Its own left</th><th>Counts in the pool</th><th>Resets in</th><th>Can spend an hour</th>{}</tr></thead><tbody>{rows}</tbody></table></div></div>"#, esc(fam), accts.len(), if accts.len() == 1 { "" } else { "s" }, banked_th)
}

fn quota_resets_cell(fam: &str, a: &Value, inv: Option<&Value>) -> String {
    if fam != "codex" { return String::new(); }
    let Some(m) = sopt(a, "member_key") else { return r#"<span class="sub">Banked: UNKNOWN</span>"#.into() };
    let Some(n) = inv.and_then(|i| i.get("rows")).and_then(|rs| rs.get(m)).and_then(|x| x.get("balance")).and_then(|b| uopt(b, "available")) else {
        if inv.and_then(|i| sopt(i, "state")) == Some("ok") {
            return r#"<span class="sub">not in reset ledger</span>"#.into();
        }
        return r#"<span class="sub">Banked: UNKNOWN</span>"#.into();
    };
    banked_cell(n)
}

// The relative device door supports budget declarations and Work's take-out list, not loopback forms.
pub(crate) fn forms_door(door: Option<&str>) -> Option<&str> {
    door.filter(|d| d.starts_with("http://"))
}

/// How many resets an account has banked: the count alone. fleet spends one by itself when the account's week is empty
/// (`codex.autoreset`), and the owner door's own route refuses every press, so no button stands here.
fn banked_cell(n: u64) -> String {
    // A codex account with zero banked resets says "none", not "Banked: 0" and not "not set".
    if n == 0 { r#"<span class="sub">none</span>"#.into() } else { format!("Banked: {n}") }
}

fn draw_supply(doc: &Value, door: Option<&str>, query: &Map<String, Value>, withheld: bool) -> String {
    let mut out = String::new();
    if let Some(h) = doc.get("history").filter(|v| v.is_object()) {
        if sopt(h, "state") == Some("ok") {
            let hrs = uopt(h, "hours").unwrap_or(168).max(1);
            let (shown, nav) = row_window(arr_field(h, "accounts"), query, "history_page", "/capacity", 10);
            if shown.is_empty() { out.push_str(&format!(r#"<h2>The last {hrs} hours</h2><p class="sub">No reading in the window.</p>"#)); } else {
                let rows: String = shown.iter().map(|a| format!(r#"<tr><td>{}<p class="sub">{}</p></td><td data-l="Gauge">{}</td><td data-l="Used now">{}%</td><td>{}</td></tr>"#, esc(sopt(a, "account").unwrap_or("")), esc(sopt(a, "provider").unwrap_or("")), esc(sopt(a, "label").unwrap_or("")), esc(&a.get("now_pct").and_then(val_num_or_str).unwrap_or_else(|| "?".into())), spark_svg(arr_field(a, "points"), hrs))).collect();
                out.push_str(&format!(r#"<h2>The last {hrs} hours <small>each account's used percent, hourly; the top line is 100%</small></h2>{nav}<div class="scroll"><table class="labelled cols"><thead><tr><th>Account</th><th>Gauge</th><th>Used now</th><th>Week</th></tr></thead><tbody>{rows}</tbody></table></div>"#));
            }
        } else { out.push_str(&format!(r#"<h2>History</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(h, "why").unwrap_or("reading")))); }
    }
    if let Some(dec) = doc.get("declared").filter(|v| v.is_object()) {
        if sopt(dec, "state") == Some("ok") {
            let now = now_epoch();
            let (live, ended): (Vec<&Value>, Vec<&Value>) = arr_field(dec, "rows").iter().partition(|r| bopt(r, "live"));
            let lhtml = if live.is_empty() { r#"<p class="sub">None in force.</p>"#.into() } else { declared_table(&live, now, withheld) };
            let ehtml = if ended.is_empty() { String::new() } else { format!(r#"<details><summary>{} ended</summary>{}</details>"#, ended.len(), declared_table(&ended, now, withheld)) };
            let btn = door.map_or_else(String::new, |_| format!(r#"<p><a class="button" href="{}">Declare a budget</a></p>"#, esc(&crate::owner_forms::href("declare", "1"))));
            out.push_str(&format!(r#"<h2>Declared budgets <small>your colour for a family, until it ends</small></h2>{lhtml}{ehtml}{btn}"#));
        } else { out.push_str(&format!(r#"<h2>Declared budgets</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(dec, "why").unwrap_or("reading")))); }
    } else if door.is_some() && doc.get("accounts").is_some_and(Value::is_array) {
        out.push_str(&format!(r#"<h2>Declared budgets <small>your colour for a family, until it ends</small></h2><p><a class="button" href="{}">Declare a budget</a></p>"#, esc(&crate::owner_forms::href("declare", "1"))));
    }
    if let Some(acc) = doc.get("accounts").filter(|v| v.is_object()) {
        if sopt(acc, "state") == Some("ok") {
            let door = forms_door(door);
            let all = arr_field(acc, "rows");
            let (shown, nav) = row_window(all, query, "accounts_page", "/capacity", 10);
            let rows: String = shown.iter().map(|r| {
                let id = sopt(r, "id").unwrap_or("");
                let edit = door.filter(|_| !id.is_empty()).map_or_else(String::new, |_| format!(r#" <a href="{}">edit</a>"#, esc(&crate::owner_forms::href("account", id))));
                let plan_s = match uopt(r, "count") { Some(c) if c != 1 => format!("{} x{c}", sopt(r, "plan").unwrap_or("")), _ => sopt(r, "plan").unwrap_or("").to_owned() };
                let price = r.get("price_month").and_then(val_num_or_str).map_or_else(|| "not set".into(), |p| format!("${p}"));
                let nf = sopt(r, "not_for").map_or_else(String::new, |s| format!("Not for: {s}"));
                format!(r#"<tr><td data-l="Account">{}{edit}<p class="sub">{}</p></td><td data-l="Plan">{}</td><td data-l="A month">{}</td><td data-l="What it is for">{}<p class="sub">{}</p></td></tr>"#, code(id), esc(sopt(r, "vendor").unwrap_or("")), esc(&plan_s), esc(&price), esc(sopt(r, "good_for").unwrap_or("")), esc(&nf))
            }).collect();
            let add = door.map_or_else(String::new, |_| format!(r#"<p><a class="button" href="{}">Add an account</a></p>"#, esc(&crate::owner_forms::href("account", ""))));
            out.push_str(&format!(r#"<details{}><summary>Accounts we pay for <small>{} rows, {}</small></summary>{nav}<div class="scroll"><table class="labelled cols"><thead><tr><th>Account</th><th>Plan</th><th>A month</th><th>What it is for</th></tr></thead><tbody>{rows}</tbody></table></div>{add}</details>"#, if query.contains_key("accounts_page") { " open" } else { "" }, all.len(), esc(&monthly_words(acc, all))));
        } else { out.push_str(&format!(r#"<h2>Accounts we pay for</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(acc, "why").unwrap_or("reading")))); }
    }
    if let Some(hm) = doc.get("homes").filter(|v| v.is_object()) {
        if sopt(hm, "state") == Some("ok") { out.push_str(&format!(r#"<h2>Credential homes <small>Claude identity metadata only</small></h2><p>{} locations read; {} identified, {} identity unknown. Authentication not inspected.</p>"#, uopt(hm, "locations").unwrap_or(0), uopt(hm, "identified").unwrap_or(0), uopt(hm, "unidentified").unwrap_or(0))); }
        else { out.push_str(&format!(r#"<h2>Credential homes</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(hm, "why").unwrap_or("reading")))); }
    }
    out
}

fn declared_table(rows: &[&Value], now: f64, withheld: bool) -> String {
    let why = |r| crate::signed::said(withheld, r, &["why"]);
    let col = crate::signed::Column::of("Why", rows.iter().map(|r| why(*r)));
    let body: String = rows.iter().map(|r| {
        let colour = sopt(r, "colour").unwrap_or("?");
        let cls = match colour { "GREEN" => "ok", "YELLOW" | "ORANGE" => "warn", "RED" => "bad", _ => "" };
        let until = if bopt(r, "live") { fopt(r, "until").map_or_else(|| "?".into(), |u| format!("in {}", ago_words((u - now).max(0.0) as i64))) } else { "ended".into() };
        let cells = vec![format!("<td>{}</td>", esc(sopt(r, "family").unwrap_or(""))), format!(r#"<td data-l="Colour"><span class="pill {cls}">{}</span></td>"#, esc(colour)), format!(r#"<td data-l="Until">{}</td>"#, esc(&until)), format!(r#"<td data-l="Why">{}</td>"#, esc(why(r).unwrap_or("no reason was given")))];
        format!("<tr>{}</tr>", col.row(cells, 3).concat())
    }).collect();
    format!(r#"{}<div class="scroll"><table class="labelled cols"><thead><tr>{}</tr></thead><tbody>{body}</tbody></table></div>"#, col.line(), col.row(vec!["<th>Family</th>", "<th>Colour</th>", "<th>Until</th>", "<th>Why</th>"], 3).concat())
}

/// Each hour's used percent under a dashed line at 100; a reading holds over two hours nobody read.
fn spark_svg(points: &[Value], hours: u64) -> String {
    let mut used: Vec<Option<f64>> = vec![None; hours as usize];
    for (at, pct) in points.iter().filter_map(|p| Some((p.get(0)?.as_f64()?, p.get(1)?.as_f64()?))) {
        for slot in used.iter_mut().skip(at as usize).take(3) { *slot = Some(pct); }
    }
    if used.iter().all(Option::is_none) { return String::new(); }
    let line = |label: &str, color, ink, values| Layer { label: label.into(), said: String::new(), color, ink, values };
    let layers = [line("used", "var(--accent)", Ink::Line, used), line("full", "var(--line2)", Ink::Dash, vec![Some(100.0); hours as usize])];
    let name = format!("used percent over {hours} hours");
    format!(r#"<div style="width:180px">{}</div>"#, look::spark(&Track { name: &name, top: 100.0, from: 0.0, to: 1.0, layers: &layers, bands: &[] }))
}

/// Precompute compaction, a harness setting of each account home, on Configs.
pub(crate) fn precompute_section(pre: &Value, query: &Map<String, Value>) -> String {
    let body = if sopt(pre, "state") == Some("ok") { draw_precompute(pre, query) }
        else { format!(r#"<h2>Precompute compaction</h2><p class="sub">Not read: {}.</p>"#, esc(sopt(pre, "why").unwrap_or("reading"))) };
    format!(r#"<details{}><summary>Precompute compaction</summary>{body}</details>"#, if query.contains_key("precompute_page") { " open" } else { "" })
}

fn draw_precompute(pre: &Value, query: &Map<String, Value>) -> String {
    let now = now_epoch();
    let mut rows: Vec<Value> = pre.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
    let rank = |w: &str| match w { "OFF" => 0, "UNKNOWN" => 1, "FORCED" => 2, "NATURAL" => 3, _ => 1 };
    rows.sort_by(|a, b| (rank(&pre_word(sopt(a, "mode"))), sopt(a, "account").unwrap_or(""), sopt(a, "home").unwrap_or("")).cmp(&(rank(&pre_word(sopt(b, "mode"))), sopt(b, "account").unwrap_or(""), sopt(b, "home").unwrap_or(""))));
    let mut cnts: BTreeMap<String, usize> = BTreeMap::new();
    for r in &rows { *cnts.entry(pre_word(sopt(r, "mode"))).or_default() += 1; }
    let mut tally: Vec<(String, usize)> = cnts.into_iter().collect();
    tally.sort_by(|a, b| (rank(&a.0), &a.0).cmp(&(rank(&b.0), &b.0)));
    let tally_s = tally.into_iter().map(|(w, n)| format!("{n} {w}")).collect::<Vec<_>>().join(", ");
    let mut head = format!("{} account home{}{}", rows.len(), if rows.len() == 1 { "" } else { "s" }, if tally_s.is_empty() { String::new() } else { format!(" ({tally_s})") });
    if let Some(at) = pre.get("last_run").and_then(|l| fopt(l, "at")) { head.push_str(&format!("; the last fetch was {} ago", ago_words((now - at).max(0.0) as i64))); }
    if rows.is_empty() { return format!(r#"<h2>Precompute compaction <small>{}</small></h2><p class="sub">No account home is named by the state file.</p>"#, esc(&head)); }
    let (shown, nav) = row_window(&rows, query, "precompute_page", "/configs", 10);
    let body: String = shown.iter().map(|r| {
        let w = pre_word(sopt(r, "mode"));
        let cls = match w.as_str() { "NATURAL" | "FORCED" => "ok", "UNKNOWN" => "warn", _ => "" };
        let seats = str_list(r, "seats");
        let chk = fopt(r, "checked_at").map_or_else(|| "never".into(), |at| format!("{} ago", ago_words((now - at).max(0.0) as i64)));
        let mut bits = Vec::new();
        if bopt(r, "proxy") { bits.push(format!("proxy home, flags from {}", sopt(r, "borrowed_from").unwrap_or("its own cache"))); }
        else if let Some(nat) = r.get("natural").and_then(Value::as_object) { bits.push(format!("natural {}", nat.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", "))); }
        if let Some(e) = sopt(r, "error") { bits.push(format!("last fetch failed: {e}")); }
        if bopt(r, "gone") { bits.push("its .claude.json is gone; this is the last state written there".into()); }
        let home = sopt(r, "home").unwrap_or("");
        let name = seats.first().map_or_else(|| home_name(home), |s| s.clone());
        let shown_home = if home.is_empty() { String::new() } else { code_path(home) };
        format!(r#"<tr><td title="{}">{}<p class="sub">{}</p></td><td data-l="State"><span class="pill {cls}">{}</span></td><td data-l="Seats">{}</td><td data-l="Checked">{}</td><td>{}</td></tr>"#, esc(home), esc(&name), shown_home, esc(&w), esc(&if seats.is_empty() { "no launch recorded".into() } else { seats.join(", ") }), esc(&chk), esc(&bits.join("; ")))
    }).collect();
    format!(r#"<h2>Precompute compaction <small>{}</small></h2><p class="sub">NATURAL: the account reads the flag true on its own, so fleet drops its force. FORCED: fleet writes the flag true in that home's cached flags. OFF: fleet does not force that home. UNKNOWN: nothing was written for it.</p>{nav}<div class="scroll"><table class="labelled cols"><thead><tr><th>Account</th><th>State</th><th>Seats</th><th>Checked</th><th>Note</th></tr></thead><tbody>{body}</tbody></table></div>"#, esc(&head))
}

fn pre_word(m: Option<&str>) -> String { match m { None | Some("") => "UNKNOWN".into(), Some("natural") => "NATURAL".into(), Some("forced") => "FORCED".into(), Some("off") => "OFF".into(), Some(o) => o.to_ascii_uppercase() } }

fn home_name(home: &str) -> String {
    let parts: Vec<&str> = home.trim_end_matches('/').split('/').collect();
    let n = parts.len();
    if n >= 2 && parts[n - 1] == "claude" {
        if n >= 3 && parts[n - 2] == "instances" { return parts[n - 3].to_string(); }
        return parts[n - 2].to_string();
    }
    parts.last().copied().unwrap_or("").to_string()
}

fn aged_text(a: &Value) -> String {
    if fopt(a, "weekly_used_pct").is_some() { return String::new(); }
    let Some(ag) = a.get("aged").filter(|v| v.is_object()) else { return String::new() };
    let age = ago_words(iopt(ag, "age_s").unwrap_or(0));
    if sopt(ag, "state") == Some("refilled") { format!("refilled at {}, unread since (last read {age} ago)", fopt(ag, "reset_at").map_or_else(|| "?".into(), |t| fmt_utc_epoch(t as i64))) }
    else { format!("≥{}% used, read {age} ago", fmt_g(fopt(ag, "used_floor_pct").unwrap_or(0.0))) }
}

fn share_str(a: &Value) -> String {
    let Some(p) = fopt(a, "pool_pct") else { return "--".into() };
    match fopt(a, "size") { Some(sz) if (sz - 1.0).abs() > 1e-9 => format!("{} (size {sz:.2})", pct_str(Some(p))), _ => pct_str(Some(p)) }
}

fn pct_str(v: Option<f64>) -> String { v.map_or_else(|| "--".into(), |n| format!("{}%", n.round() as i64)) }

pub(crate) fn age_phrase(doc: &Value, data: &PageData) -> String {
    let secs = iopt(doc, "age_s")
        .or_else(|| fopt(doc, "read_at").or_else(|| fopt(doc, "at")).map(|at| (now_epoch() - at).max(0.0) as i64))
        .or_else(|| data.facts.get("age_s").and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64))))
        .or_else(|| data.facts.get("read_at").and_then(Value::as_f64).map(|at| (now_epoch() - at).max(0.0) as i64));
    secs.map_or_else(|| "read time unknown".into(), |s| format!("read {} ago", ago_words(s.max(0))))
}

fn tile(href: &str, lab: &str, big: &str, sub: &str, warn: bool) -> String { format!(r#"<a class="tile{}" href="{}"><span class="lab">{}</span><span class="big">{}</span><span class="sub">{}</span></a>"#, if warn { " warn" } else { "" }, esc(href), esc(lab), esc(big), crate::decisions::free_text(sub)) }
fn iopt(v: &Value, k: &str) -> Option<i64> { v.get(k).and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f.round() as i64))) }
fn opt_cores(v: &Value, k: &str) -> String { fopt(v, k).map_or_else(|| "-".into(), fmt_g) }
fn str_list(v: &Value, k: &str) -> Vec<String> { arr_field(v, k).iter().filter_map(Value::as_str).map(String::from).collect() }
fn doc_array<'a>(doc: &'a Value, keys: &[&str]) -> &'a [Value] { doc.as_array().or_else(|| keys.iter().find_map(|&k| doc.get(k).and_then(Value::as_array))).map_or(&[], Vec::as_slice) }
fn pick(v: &Value, keys: &[&str]) -> String { keys.iter().find_map(|&k| v.get(k).map(val_str).filter(|s| !s.is_empty())).unwrap_or_default() }
fn val_num_or_str(v: &Value) -> Option<String> { match v { Value::Number(n) => n.as_f64().map(fmt_g).or_else(|| Some(n.to_string())), Value::String(s) if !s.is_empty() => Some(s.clone()), _ => None } }
fn fmt_g(v: f64) -> String { if (v - v.round()).abs() < 1e-9 && v.abs() < 1e15 { format!("{}", v.round() as i64) } else { format!("{v:.2}").trim_end_matches('0').trim_end_matches('.').to_owned() } }
fn fmt_date(v: Option<&Value>) -> String { match v { Some(Value::String(s)) if !s.is_empty() => s.clone(), Some(Value::Number(n)) => n.as_f64().map_or_else(|| "?".into(), |f| fmt_utc_epoch(f as i64)), _ => "?".into() } }

fn fmt_utc_epoch(secs: i64) -> String {
    let (y, mo, d, h, m) = utc_ymdhm(secs);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02} UTC")
}

#[cfg(test)]
mod free_text_tests {
    use super::*;

    /// A tile's sub is free text too: a long path in it breaks at its separators, and plain words and the markup-free
    /// escaping are unchanged.
    #[test]
    fn a_tile_sub_breaks_a_long_path_at_its_separators() {
        let long = "/srv/node-a/var/lib/project-p/builds/release-2026-12-16/crates/console/src/decisions.rs";
        let html = tile("/nodes", "Nodes", "2 of 3", long, false);
        assert!(html.contains("srv/<wbr>node-a"), "{html}");
        assert!(html.contains("<wbr>."), "{html}");
        let plain = tile("/nodes", "Nodes", "2 of 3", "no reading yet", false);
        assert!(plain.contains(">no reading yet</span>") && !plain.contains("<wbr>"), "{plain}");
    }
}
