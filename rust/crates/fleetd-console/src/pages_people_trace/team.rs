
use super::*;
use fleetd_infra::teamstyle::Style;
use std::collections::HashMap;
use serde_json::json;

struct Tree<'a> {
    rows: &'a [AgentRow<'a>],
    project: &'a str,
    /// What waits for the person, newest first: its title and who asks.
    waits: Vec<(String, String)>,
    /// Every open task row as its ledger holds it.
    open: Vec<Value>,
    /// Who waits for each agent ([`waiting`] by name); null until it was read.
    waited: Value,
    tasks: Result<Vec<Value>, String>,
    owner: &'a str,
    hand: Hand<'a>,
    /// What he last asked of each agent, by name, and who he writes to now (`&to=NAME`).
    lanes: HashMap<&'a str, Value>,
    to: &'a str,
    now_s: f64,
    zone: &'a fleetd_infra::time::Zone,
    /// The team style whose words name the posts, one read for all cards.
    style: &'a Option<Style>,
}

/// Nothing to look at now: its line folds away. One that is down, deaf or walled stands with those at work.
fn rests(r: &AgentRow<'_>) -> bool { matches!(r.word(), "At rest" | "Not read") || r.raw["asleep"].is_string() || is_left_out(&r.state) }

/// At work or able to be: what a card tells the doing of, and who can be added to a team.
pub(super) fn is_here(r: &AgentRow<'_>) -> bool { !rests(r) && !is_proven_down(&r.state) }

/// What a count of "up" counts: no Deaf one, which no message reaches.
fn is_up(r: &AgentRow<'_>) -> bool { is_here(r) && r.word() != "Deaf" }

fn name_link(r: &AgentRow<'_>) -> String {
    let face = if r.face.is_empty() { String::new() } else { format!("<i>{}</i> ", esc(&r.face)) };
    format!(r#"{face}<a href="/seats?seat={}">{}</a>"#, qenc(&r.seat), esc(&r.seat))
}

const A_MEETING: &str = "A meeting";

fn plural(n: usize, one: &str) -> String { format!("{n} {one}{}", if n == 1 { "" } else { "s" }) }

pub(super) fn waiting(reading: &fleetd_tasks::waits::Reading) -> Value {
    use fleetd_tasks::waits::Kind;
    let who: Vec<(&str, f64, String, Option<&str>)> = reading.waits.iter().map(|w| match w.kind {
        Kind::Row => match w.what.split_once(" ← ").and_then(|(id, from)| Some((id, from.split_once(" (")?))) {
            Some((id, (name, room))) => {
                let room = room.trim_end_matches(')');
                (name, w.at, format!("row {id} in {room}"), Some(room))
            }
            None => (w.what.as_str(), w.at, String::new(), Some("")),
        },
        _ => (A_MEETING, w.at, w.what.clone(), None),
    }).collect();
    json!({"who": who, "faults": reading.faults})
}

fn post(style: &Option<Style>, place: &str, area: &str) -> String {
    style.as_ref().map(|style| style.title(place, area)).filter(|post| *post != place).map_or_else(String::new, |post| format!("{} · ", esc(post)))
}

impl Tree<'_> {
    fn row(&self, office: &Value) -> Option<&AgentRow<'_>> { let name = office["name"].as_str()?; self.rows.iter().find(|r| r.seat == name) }
    fn here(&self, r: &AgentRow<'_>) -> bool { r.project.is_empty() || r.project == self.project }

    /// What it is here, and with `area` what for: on a card the area has a line of its own.
    fn place(&self, office: &Value, area: bool) -> String {
        let place = match office["place"].as_str().unwrap_or("worker") { "front" => "front door", place => place };
        let said = match office["area"].as_str() { Some(said) if area => format!(" for {}", esc(said)), Some(_) => String::new(), None if place == "expert" => " · no area written down yet".into(), None => String::new() };
        format!("{}{}{said}", post(self.style, place, office["area"].as_str().unwrap_or("")), esc(place))
    }

    fn card(&self, office: &Value, r: &AgentRow<'_>) -> String {
        let word = r.word();
        let tone = match word { "Burning" => " on", "Stuck" | "Walled" | "Down" | "Deaf" | "Cut off" => " bad", _ => "" };
        let age = if word == "Burning" || r.last_str == "-" { String::new() } else { format!(" <small>last turn {}</small>", esc(&r.last_str)) };
        let helpers: Vec<&TeamAgent> = r.ordinary.iter().chain(r.swarms.values().flatten()).collect();
        let write = if self.lanes.contains_key(r.seat.as_str()) {
            let (to, word) = if self.to == r.seat { (String::new(), "Close") } else { (format!("&amp;to={}#write", qenc(&r.seat)), "Write") };
            format!(r#" · <a class="pill" href="/seats?tab=team&amp;project={}{to}">{word}</a>"#, qenc(self.project))
        } else { String::new() };
        let mut out = format!(r#"<div class="tm-c" data-seat="{}"><p class="n"><b>{}</b><span class="s{tone}">{}{age}</span></p><p class="pl">{}{}{write}</p>"#, esc(&r.seat), name_link(r), esc(word), self.place(office, false), if helpers.is_empty() && !rests(r) { format!(" · {}{}", esc(&crate::look_seats::helpers_said(&r.helpers())), if r.running.or(r.kids).is_some_and(|n| n > 0) { ", names not known" } else { "" }) } else { String::new() });
        if let Some(area) = office["area"].as_str() { let _ = write!(out, r#"<p class="ar" title="{0}">Area: {0}</p>"#, esc(area)); }
        let trouble = trouble_of(r, self.now_s, self.zone).filter(|t| !t.starts_with("Unhappy"));
        if self.hand.signed_in && is_here(r) {
            let (doing, named, since) = doing_since(r, &self.tasks);
            let since = since.map(|since| match since {
                Since::Helper(Some(age)) => format!("a helper, moved {} ago", ago_words(age)),
                Since::Helper(None) => "a helper".to_owned(),
                Since::Moved(at) => format!("moved {} ago", ago_words(age_since(self.now_s, at))),
            });
            let open = match &self.tasks { Ok(rows) if !named => tasks_of(rows, &r.seat).len(), _ => 0 };
            let _ = write!(out, r#"<p{}>{doing}{}{}</p>"#, if named { "" } else { r#" class="sub""# }, since.map_or_else(String::new, |s| format!(" <small>{s}</small>")), if open > 0 { format!(", {open} open in its name") } else { String::new() });
        }
        if let Some(why) = trouble {
            let _ = write!(out, r#"<p class="bad">{}</p>"#, why.strip_prefix("Stuck").map_or_else(|| why.clone(), |rest| format!("Blocked{rest}")));
        }
        // Deaf is said of one that runs and is not held: Relaunch is the press for it, the same one its page has (look_seats::acts).
        if word == "Deaf" {
            let press = if self.hand.door.is_some() { format!(r#" <span class="ag-act">{}</span>"#, look_seats::act(&r.seat, "relaunch", "Relaunch", self.hand)) } else { String::new() };
            let _ = write!(out, r#"<p class="bad">Messages do not reach it.{press}</p>"#);
        }
        let asks: Vec<&str> = self.waits.iter().filter(|(_, seat)| *seat == r.seat).map(|(title, _)| title.as_str()).collect();
        if let Some(first) = asks.first() {
            let said = if self.hand.signed_in { format!("{}{}", esc(&clip(first, 110)), if asks.len() > 1 { format!(" and {} more", asks.len() - 1) } else { String::new() }) } else { asks.len().to_string() };
            let _ = write!(out, r#"<p class="warn">Needs you: <a href="/on-you">{said}</a></p>"#);
        }
        out.push_str(&self.waiting_line(r));
        out.push_str(&self.asked(r));
        if !helpers.is_empty() {
            let _ = write!(out, r#"<details><summary>{}</summary>{}</details>"#, esc(&crate::look_seats::helpers_said(&r.helpers())), helpers.iter().map(|h| format!("<p>{}</p>", helper_html(h))).collect::<String>());
        }
        out + "</div>"
    }

    /// What it said since he last wrote to it: its answer (`true`), else its newest words.
    fn answer<'r>(&'r self, r: &'r AgentRow<'_>) -> Option<(&'r Value, bool)> {
        let lane = self.lanes.get(r.seat.as_str())?;
        let at = lane["at"].as_f64()?;
        [(&lane["said"], true), (&r.raw["said"], false)].into_iter().find(|(said, _)| said["at"].as_f64().is_some_and(|then| then > at))
    }

    /// Who waits for the agent and for how long, a sentence each; more than two stand behind their names. A visitor gets the
    /// count alone, never a name, a room or an id.
    fn waiting_line(&self, r: &AgentRow<'_>) -> String {
        let waits = &self.waited[r.seat.as_str()];
        // His word waits no more once the card shows its answer, or what the agent said as its turn ended: more than a status
        // line, and after it was shown his word. That answer is in their DM lane only, so rows in other rooms and newer rows
        // stay visible.
        let shown = self.lanes.get(r.seat.as_str()).and_then(|lane| lane["shown"].as_f64());
        let answered = self.answer(r).filter(|(said, sure)| *sure || !matches!(r.word(), "Burning" | "Deaf") && fleetd_infra::statusline::is_reply(said["text"].as_str().unwrap_or("")) && shown.zip(said["at"].as_f64()).is_some_and(|(shown, at)| at > shown)).and_then(|(said, _)| said["at"].as_f64());
        let dm = fleetd_chat::store::dm_room(&r.seat);
        let his_name = |name: &str| name.eq_ignore_ascii_case(self.owner);
        let mut who: Vec<(&str, f64, &str, usize, bool)> = Vec::new();
        for w in waits["who"].as_array().into_iter().flatten() {
            let name = w[0].as_str().unwrap_or("somebody");
            let at = w[1].as_f64().unwrap_or(self.now_s);
            let what = w[2].as_str().unwrap_or("");
            let room = w[3].as_str();
            if his_name(name) && room.is_some_and(|rm| rm.eq_ignore_ascii_case(&dm)) && answered.is_some_and(|ans| w[1].as_f64().is_some_and(|since| since < ans)) {
                continue;
            }
            let is_row = room.is_some();
            match who.iter_mut().find(|(known, .., row)| is_row && *row && *known == name) {
                Some((_, _, _, more, _)) => *more += 1,
                None => who.push((name, at, what, 0, is_row)),
            }
        }
        let seat = esc(&r.seat);
        if !self.hand.signed_in { return if who.is_empty() { String::new() } else { format!(r#"<p class="warn">{} {} on it</p>"#, who.len(), if who.len() == 1 { "waits" } else { "wait" }) }; }
        let since = |at: f64| match (self.now_s - at).max(60.0) as u64 { s @ ..3600 => format!("{} min", s / 60), s @ ..86_400 => format!("{} h", s / 3600), s => plural((s / 86_400) as usize, "day") };
        let label = |name: &str| if his_name(name) { "You".to_owned() } else { esc(name) };
        let mut out: String = who.iter().map(|&(name, at, what, more, _)| format!(r#"<p class="warn" title="{}">{} {} for {seat}{}, {}{}</p>"#, esc(what), label(name), if his_name(name) { "wait" } else { "waits" }, if name == A_MEETING { "" } else { "'s answer" }, since(at), if more > 0 { format!(" and {more} more") } else { String::new() })).collect();
        if who.len() > 2 { out = format!(r#"<details><summary class="warn">{}, {} and {} more wait for {seat}, {}</summary>{out}</details>"#, label(who[0].0), label(who[1].0), who.len() - 2, since(who[0].1)); }
        for why in waits["faults"].as_array().into_iter().flatten().filter_map(Value::as_str) { let _ = write!(out, r#"<p class="bad">{}</p>"#, esc(why)); }
        out
    }

    /// What he last asked of the agent and its answer, a line each, or its newest words since, named so; where he writes to
    /// it, their lane as Chat draws it, over the one box of the page.
    fn asked(&self, r: &AgentRow<'_>) -> String {
        let Some(lane) = self.lanes.get(r.seat.as_str()) else { return String::new() };
        if self.to == r.seat { return format!(r#"<div class="tm-talk">{}{}</div>"#, lane["talk"].as_str().unwrap_or(""), look_seats::write_box(&r.seat, self.hand)); }
        if lane["at"].is_null() { return String::new(); }
        let line = |who: &str, more: &str, said: &Value| Some(format!("<p><b>{}</b> <small>{}{more}</small> {}</p>", esc(who), local_time_html(said["at"].as_f64()? as i64, self.zone), esc(&crate::chat::answer_line(&json!({"said": said, "face": r.face}))?.0)));
        line("You", "", lane).unwrap_or_default() + &self.answer(r).and_then(|(said, sure)| line(&r.seat, if sure { "" } else { ", its newest words" }, said)).unwrap_or_else(|| r#"<p class="sub">No answer here yet.</p>"#.into())
    }

    /// It rests and he asked it nothing: its line folds away.
    fn folds(&self, r: &AgentRow<'_>) -> bool { rests(r) && self.to != r.seat && self.lanes.get(r.seat.as_str()).is_none_or(|lane| lane["at"].is_null()) }

    /// What the person asked of this team: the project's open rows that carry their words, the first five by priority, then
    /// by age, the newest first.
    fn wanted(&self, label: &str) -> String {
        let word = |row: &Value, key: &str| row[key].as_str().unwrap_or("").to_owned();
        let has = |row: &Value, key: &str, fits: &dyn Fn(&str) -> bool| row[key].as_array().into_iter().flatten().filter_map(Value::as_str).any(fits);
        let mut rows: Vec<&Value> = self.open.iter().filter(|row| [word(row, "project"), word(row, "about")].into_iter().find(|p| !p.is_empty()).as_deref() == Some(self.project))
            .filter(|row| has(row, "refs", &|r| r.starts_with("owner-words:")) || (!label.is_empty() && has(row, "labels", &|l| l == label))).collect();
        if rows.is_empty() { return String::new(); }
        rows.sort_by_key(|row| (Some(word(row, "priority")).filter(|p| !p.is_empty()).unwrap_or_else(|| "P9".into()), std::cmp::Reverse(word(row, "ts"))));
        let lines: String = rows.iter().take(5).map(|row| if self.hand.signed_in {
            let owner = word(row, "owner");
            format!("<li>{} <small>{}</small></li>", task_link(row), if owner.is_empty() || owner.eq_ignore_ascii_case("unowned") { "nobody has it".into() } else { esc(&owner) })
        } else { format!("<li>{}</li>", esc(&clip(&word(row, "title"), 110))) }).collect();
        format!(r#"<div class="tm-w"><p><b>Wanted from this team</b> <small>{} of {}, the most urgent first</small></p><ol>{lines}</ol></div>"#, rows.len().min(5), rows.len())
    }

    /// One group of agents: those at work first, then what else is up, and those at rest in one line.
    fn group(&self, title: &str, mut group: Vec<(&Value, &AgentRow<'_>)>) -> String {
        if group.is_empty() { return String::new(); }
        group.sort_by_key(|(_, r)| (self.folds(r), !says_working(&r.state), sort_key(r, "last").is_none(), sort_key(r, "last")));
        let up = group.iter().position(|(_, r)| self.folds(r)).unwrap_or(group.len());
        let mut out = format!(r#"<li class="tm-h">{title} <small>{} up</small></li>"#, group.iter().filter(|(_, r)| is_up(r)).count());
        for (office, r) in &group[..up] { let _ = write!(out, "<li>{}</li>", self.card(office, r)); }
        if up < group.len() {
            let (mut unread, mut gone) = (0, 0);
            for (_, r) in &group[up..] { unread += usize::from(is_unread(&r.state)); gone += usize::from(is_left_out(&r.state)); }
            let said = [(group.len() - up - unread - gone, "at rest"), (unread, "not read"), (gone, "gone")].iter().filter(|(n, _)| *n > 0).map(|(n, word)| format!("{n} {word}")).collect::<Vec<_>>().join(", ");
            let names: String = group[up..].iter().map(|(office, r)| format!(r#"<p data-seat="{}"><b>{}</b> <small>{}, {}</small></p>"#, esc(&r.seat), name_link(r), esc(r.word()), self.place(office, true))).collect();
            let _ = write!(out, r#"<li class="tm-f"><details class="tm-r"><summary>{said}</summary>{names}</details></li>"#);
        }
        out
    }

    // The chart and the table refresh separately. Only explicit unread evidence fills a gap in the table.
    fn unread_card(&self, office: &Value) -> Option<String> {
        let name = office["name"].as_str().filter(|name| !name.is_empty())?;
        let unread = office["awake"] == "unknown" || office["state"].as_str().is_some_and(|s| !s.trim().is_empty() && is_unread(s));
        unread.then(|| format!(r#"<p><b>{}</b> <small>Not read, {}</small></p>"#, esc(name), self.place(office, true)))
    }

    fn draw(&self, chart: &Value, out: &mut String) {
        let (mut experts, mut others, mut guests, mut nobody) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut unread = String::new();
        for office in chart["agents"].as_array().into_iter().flatten().filter(|office| office["name"] != chart["chief"]["name"]) {
            match self.row(office) {
                Some(r) if !self.here(r) => guests.push(name_link(r)),
                Some(r) if office["place"] == "expert" => experts.push((office, r)),
                Some(r) => others.push((office, r)),
                None => match self.unread_card(office) {
                    Some(card) => { let _ = write!(unread, "<li>{card}</li>"); }
                    None => nobody.extend(office["name"].as_str().map(esc)),
                },
            }
        }
        let below = format!("{}{}{unread}", self.group("Experts", experts), self.group("Workers", others));
        let until = |s: &Map<String, Value>| opt_str(s, "until").and_then(crate::decisions::stamp_epoch).map_or_else(String::new, |at| format!(" until {}", local_time_html(at as i64, self.zone)));
        let lead = &chart["lead"];
        let lead_row = self.row(lead);
        let unread_lead = if lead_row.is_none() { self.unread_card(lead) } else { None };
        let lead_unread = lead_row.is_some_and(|r| is_unread(&r.state)) || unread_lead.is_some();
        let mut head = match (chart["lead_says"].as_str(), lead_row) {
            (Some("no lead named"), _) => r#"<p class="warn">No lead.</p>"#.to_owned(),
            (Some(says), _) => format!(r#"<p class="warn">{}{}.</p>"#, says[..1].to_uppercase(), esc(&says[1..])),
            (None, Some(r)) if self.here(r) => self.card(lead, r),
            (None, Some(r)) => format!("<p>Led by {}, who works in {}.</p>", name_link(r), esc(&r.project)),
            (None, None) => unread_lead.unwrap_or_else(|| format!(r#"<p class="warn">Led by {}, and no such agent is here.</p>"#, esc(lead["name"].as_str().unwrap_or("nobody")))),
        };
        let lead_is = match lead_row {
            _ if lead_unread => "Its lead was not read and ".to_owned(),
            _ if !chart["lead_says"].is_null() => String::new(),
            None => "Its lead is not here and ".to_owned(),
            // One that works on another computer is here, as the cards below count it (`is_up`), unless it went silent there
            // (the reader writes `silent`, not `asleep`, for that: roster.rs).
            Some(r) => match r.word() {
                "Burning" | "Idle" => String::new(),
                fleetd_seats::state::ELSEWHERE if r.raw["silent"].is_string() => "Its lead went silent on another computer and ".to_owned(),
                fleetd_seats::state::ELSEWHERE => String::new(),
                // No watch wakes it: with a turn in the last hour it is here all the same.
                "Deaf" => if r.raw["last_turn_age"].as_u64().is_some_and(|age| age <= STALE_TURN_S) { String::new() } else { "Messages do not reach its lead and ".to_owned() },
                word => format!("Its lead is {} and ", word.to_lowercase()),
            },
        };
        match &chart["stands_in"] {
            Value::Object(s) => { let _ = write!(head, "<p>{} stands in{}.</p>", esc(opt_str(s, "seat").unwrap_or("somebody")), until(s)); }
            said if said != "nobody" => { let _ = write!(head, r#"<p class="warn">{lead_is}{} stands in was not read.</p>"#, if lead_is.is_empty() { "Who" } else { "who" }); }
            _ if lead_is.is_empty() => {}
            _ => { let _ = write!(head, r#"<p class="warn">{lead_is}nobody stands in.</p>"#); }
        }
        let mut tree = format!("<ul><li>{head}<ul class='tm-g'>{below}</ul></li></ul>");
        let chief = &chart["chief"];
        if chief["name"] != lead["name"] {
            let card = self.row(chief).map(|r| self.card(chief, r)).or_else(|| self.unread_card(chief));
            if let Some(card) = card { tree = format!("<ul><li>{card}{tree}</li></ul>"); }
        }
        if let Some(says) = chart["chief_says"].as_str().filter(|says| says.contains(" among ")) { let _ = write!(out, r#"<p class="warn">{}{}.</p>"#, says[..1].to_uppercase(), esc(&says[1..])); }
        out.push_str(&tree);
        if !guests.is_empty() { let _ = write!(out, r#"<p class="sub">Also on this team, from other projects: {}.</p>"#, guests.join(", ")); }
        if !nobody.is_empty() { let _ = write!(out, r#"<p class="sub">Named on this team, and no such agent is here: {}.</p>"#, nobody.join(", ")); }
        let n = |k: &str| chart["counts"][k].as_u64().unwrap_or(0);
        if n("down") + n("archived") > 0 { let _ = write!(out, r#"<p class="sub">Not listed: <a href="/seats?show=archived&amp;project={}">{} gone, {} archived</a>.</p>"#, qenc(self.project), n("down"), n("archived")); }
    }
}

fn styles_row(press: bool, reads: &SeatsReads<'_>, out: &mut String) {
    let Some(global) = reads.global else { return };
    let styles = crate::team_style_picker::choices(global);
    if styles.is_empty() { return; }
    let chosen = fleetd_infra::teamstyle::chosen(global);
    let _ = write!(out, r#"<p class="sub">Team style</p>"#);
    if !press {
        let names = styles.iter().filter(|name| *name != fleetd_infra::teamstyle::PLAIN).map(|name| esc(name)).collect::<Vec<_>>().join(", ");
        let pick = if names.is_empty() { names } else { format!(" Styles to pick from: {names}.") };
        let _ = write!(out, r#"<p class="sub">The team wears: {}.{pick}</p>"#, esc(&chosen));
        return;
    }
    let fixed = serde_json::json!({"key": fleetd_infra::teamstyle::SETTING, "because": "his press on the Team tab"});
    let _ = write!(out, "{}", crate::press::form("/api/owner/settings", "team-style", &fixed));
    for style in &styles {
        let _ = write!(out, r#"<button name="value" value="{}" data-empty aria-pressed="{}">{}</button>"#, esc(style), *style == chosen, esc(style));
    }
    out.push_str(crate::press::END);
}

pub(super) fn draw(all: &[AgentRow<'_>], (hand, query): (Hand<'_>, &Map<String, Value>), zone: &fleetd_infra::time::Zone, reads: &SeatsReads<'_>, now_s: f64, out: &mut String) {
    let mut counts: BTreeMap<&str, (usize, bool)> = BTreeMap::new();
    for r in all.iter().filter(|r| !is_left_out(&r.state) && !r.project.is_empty()) {
        let (up, unread) = counts.entry(&r.project).or_default();
        *up += usize::from(is_up(r));
        *unread |= is_unread(&r.state);
    }
    let mut projects: Vec<_> = counts.into_iter().collect();
    // Fleet first, then where most agents are up.
    projects.sort_by_key(|&(name, (up, _))| (up == 0, !name.starts_with("fleet"), std::cmp::Reverse(up), name));
    let asked = qstr(query, "project");
    let project = if asked.is_empty() { projects.first().map_or("", |p| p.0) } else { &asked };
    let chart = if project.is_empty() { Err(String::new()) } else { (reads.chart)(project) };
    if let Some(wish) = chart.as_ref().ok().and_then(|chart| chart["wish"].as_str()).filter(|_| hand.signed_in) { let _ = write!(out, "<p>{}</p>", esc(wish)); }
    styles_row(hand.press, reads, out);
    let chip = |&(name, (up, unread)): &(&str, (usize, bool))| {
        let up = match (up, unread) { (0, true) => "not read".into(), (_, true) => format!("{up}, some not read"), _ => up.to_string() };
        format!(r#"<a class="pill{}" href="/seats?tab=team&amp;project={}">{} {up}</a>"#, if name == project { r#" ok" aria-current="true"# } else { "" }, qenc(name), esc(name))
    };
    let (shown, idle): (Vec<_>, Vec<_>) = projects.iter().partition(|p| p.1 != (0, false) || p.0 == project);
    let _ = write!(out, r#"<div class="chips">{}</div>"#, shown.into_iter().map(chip).collect::<String>());
    if !idle.is_empty() { let _ = write!(out, r#"<details class="tm-r"><summary>{} where nobody is up</summary><div class="chips">{}</div></details>"#, plural(idle.len(), "more project"), idle.into_iter().map(chip).collect::<String>()); }
    if project.is_empty() { out.push_str(r#"<p class="sub">No agent names a project yet.</p>"#); return; }

    let style = reads.global.and_then(fleetd_infra::teamstyle::worn);
    let waits = (reads.waits)();
    let needs = match &waits {
        Ok(waits) => format!("needs you: {}", waits.len()),
        Err(_) if hand.signed_in => "what needs you was not read".into(),
        Err(_) => String::new(),
    };
    let _ = write!(out, r#"<div class="tm"><p class="tm-you">{}<b>{}</b>{}</p>"#, post(&style, "person", ""), esc(reads.owner), if needs.is_empty() { needs } else { format!(r#" <a href="/on-you">{needs}</a>"#) });
    let open = (reads.open_rows)().unwrap_or_else(|| Err(crate::home_work::TASKS_NOT_BOUND.into()));
    if let (Err(why), true) = (&open, hand.signed_in) { let _ = write!(out, r#"<p class="warn">What is wanted from this team was not read: {}.</p>"#, esc(why)); }
    let tasks = match &open {
        _ if !hand.signed_in => Err(String::new()),
        Ok(rows) => Ok(rows.iter().map(crate::home_work::work_row).collect()),
        Err(why) => Err(why.clone()),
    };
    let to = qstr(query, "to");
    // Those the chart gives a place; a lane is read only for the one who may write in it.
    let named: BTreeSet<&str> = chart.as_ref().ok().filter(|_| hand.can_dm).into_iter()
        .flat_map(|chart| [&chart["chief"], &chart["lead"]].into_iter().chain(chart["agents"].as_array().into_iter().flatten())).filter_map(|office| office["name"].as_str()).collect();
    let mut tree = Tree {
        rows: all, project, waits: waits.unwrap_or_default(), open: open.unwrap_or_default(), owner: reads.owner, hand, now_s, zone, to: &to,
        lanes: named.into_iter().map(|name| (name, (reads.lane)(name))).collect(),
        waited: Value::Null, tasks,
        style: &style,
    };
    out.push_str(&tree.wanted(reads.ask_label));
    team_press::draw(all, project, hand.press, reads, zone, out);
    match &chart {
        Ok(chart) => {
            tree.waited = chart["waited"].clone();
            if tree.waited.is_null() { out.push_str(r#"<p class="warn">Who waits on whom was not read.</p>"#); }
            tree.draw(chart, out);
        }
        Err(why) => { let _ = write!(out, r#"<p class="notice warn">Who has which place in {} did not read{}.</p>"#, esc(project), if hand.signed_in { format!(": {}", esc(why)) } else { String::new() }); }
    }
    out.push_str("</div>");
    if hand.signed_in { out.push_str(&same_cli(&["fleet team PROJECT"])); }
}
