
use crate::backing::{read_json_document, BackingStore, PageData, ReadError};
use crate::look::{self, Ink, Layer, Track};
use crate::render::esc;
use fleetd_infra::time::{days_from_civil, parse_date, UtcTimestamp, Zone};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt::Write as _;

const BUCKETS: usize = 60;
pub(crate) fn read(store: &BackingStore) -> PageData {
    let global = store.global_dir();
    let path = global.parent().unwrap_or(&global).join("climbs/climbs.json");
    let read = read_json_document(&path, store.limits().max_json_document_bytes).and_then(|(doc, bytes)| match doc {
        Value::Array(all) => Ok((all, bytes)),
        _ => Err(ReadError::Shape("not a list".into())),
    });
    match read {
        Ok((mut all, bytes)) => {
            // Under these names a visitor keeps them (signed::SAFE): a unit and a goal's few words are names, no sentences.
            for climb in all.iter_mut().filter_map(Value::as_object_mut) {
                if let Some(unit) = climb.remove("unit") { climb.insert("label".into(), unit); }
                for goal in climb.get_mut("goals").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
                    if let Some(what) = goal.remove("what") { goal.insert("caption".into(), what); }
                }
                // Whether a next step is written is a state, which a visitor reads too; its words are not.
                let planned = climb.get("next").is_some_and(|next| next["plain"].is_string());
                climb.insert("planned".into(), planned.into());
            }
            crate::estate_readers::ready_doc("climbs", &path, bytes, Value::Array(all))
        }
        Err(ReadError::NotFound) => crate::estate_readers::ready_doc("climbs", &path, 0, json!([])),
        Err(why) => crate::estate_readers::unknown_doc("climbs", &path, &why),
    }
}

/// A time as the file writes it, in UTC.
#[derive(Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
struct At(f64);
impl TryFrom<String> for At {
    type Error = &'static str;
    fn try_from(s: String) -> Result<At, Self::Error> { UtcTimestamp::parse_rfc3339(&s).map(|t| At(t.as_unix_f64())).ok_or("not a time") }
}
#[derive(Deserialize)] struct Point { value: f64, at: At }
#[derive(Deserialize)]
struct Goal { value: f64, caption: Option<String>, best: Option<Point>, now: Option<Point> }
#[derive(Deserialize)] struct Last { plain: Option<String>, at: At }
#[derive(Deserialize)] struct Next { plain: Option<String>, who: Option<String>, by: Option<String> }
/// In the order the page lists them: behind the goal first, then reached, then those no program counts.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum State { Climbing, Goal, #[serde(rename = "no number")] NoNumber }
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Better { More, Less }
#[derive(Deserialize)]
struct Climb {
    name: String, label: String, better: Better, goals: Vec<Goal>, days: Option<u32>, days_met: Option<u32>, state: State,
    start: Option<Point>, best: Option<Point>, now: Option<Point>, stale_after: Option<At>, last: Option<Last>, next: Option<Next>,
    who: Option<String>, source: Option<String>, curve: Vec<(At, f64)>, #[serde(default)] planned: bool,
}

/// Three figures, or whole with its thousands marked, as the program that writes the file says a number.
fn num(v: f64) -> String {
    if v.abs() >= 999.5 {
        return format!("{}{}", if v < 0.0 { "-" } else { "" }, crate::rainbow_compact::grouped(v.abs().round() as u64));
    }
    let places = if v == 0.0 { 0 } else { (2 - v.abs().log10().floor() as i32).clamp(0, 6) as usize };
    let s = format!("{v:.places$}");
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_owned() } else { s }
}

fn span(secs: f64) -> String {
    let (n, unit) = if secs < 3600.0 { (secs / 60.0, "minute") } else if secs < 172_800.0 { (secs / 3600.0, "hour") } else { (secs / 86_400.0, "day") };
    let n = n.max(0.0) as u64;
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// "today" (with its time, in `when`), "yesterday", "tomorrow" or "Dec 23".
fn day_word(day: i64, today: i64) -> String {
    match day - today {
        0 => "today".into(),
        -1 => "yesterday".into(),
        1 => "tomorrow".into(),
        _ => look::moment((day * 86_400 + 43_200) as f64).split(", ").next().unwrap_or_default().to_owned(),
    }
}

fn local_day(t: f64) -> i64 { (t as i64 + Zone::local().offset_at(t as i64)).div_euclid(86_400) }

fn when(at: At, now: f64) -> String {
    let day = day_word(local_day(at.0), local_day(now));
    match look::moment(at.0).split_once(", ") { Some((_, clock)) if day == "today" => format!("{day} {clock}"), _ => day }
}

/// The curve over its own first and last number, each goal a dashed line; a number holds until the next one. The drawing is
/// what opens the rest: it grows, with its dates and `more` under it. No page script reads a value out of it, so it is one
/// drawing with none written beside it.
fn curve(c: &Climb, more: &str, now: f64) -> String {
    let (Some(&(from, mut value)), Some(&(to, _))) = (c.curve.first(), c.curve.last()) else { return String::new() };
    if to.0 <= from.0 { return String::new(); }
    let mut rest = c.curve.iter().peekable();
    let values = (1..=BUCKETS).map(|i| {
        let end = from.0 + (to.0 - from.0) * i as f64 / BUCKETS as f64;
        while let Some(point) = rest.next_if(|p| p.0.0 <= end) { value = point.1; }
        Some(value)
    }).collect();
    let line = |label: &str, color, ink, values| Layer { label: label.into(), said: String::new(), color, ink, values };
    let mut layers = vec![line(&c.label, "var(--accent)", Ink::Line, values)];
    layers.extend(c.goals.iter().map(|g| line("goal", "var(--mut)", Ink::Dash, vec![Some(g.value); BUCKETS])));
    let drawn = look::spark(&Track { name: &c.label, top: 0.0, from: from.0, to: to.0, layers: &layers, bands: &[] });
    format!(r#"<details><summary aria-label="open the curve">{drawn}</summary>{}<p class="sub">first {}, last {}</p>{more}</details>"#,
        look::span_axis(from.0, to.0), esc(&when(from, now)), esc(&when(to, now)))
}

/// Stale, or with no written step for a day while behind its goal: what he should see first.
fn old(c: &Climb, now: f64) -> Option<String> {
    let (n, due) = c.now.as_ref().zip(c.stale_after).filter(|(_, due)| now > due.0)?;
    Some(format!("{} old, one is due every {}", span(now - n.at.0), span(due.0 - n.at.0)))
}

fn idle_days(c: &Climb, now: f64) -> Option<u64> {
    let idle = now - c.last.as_ref()?.at.0;
    (c.state == State::Climbing && idle > 86_400.0).then(|| (idle / 86_400.0) as u64)
}

/// One climb's card. A visitor reads its names, numbers, states and ages, and none of its sentences.
fn block(c: &Climb, signed_in: bool, now: f64) -> String {
    let side = if matches!(c.better, Better::More) { "or more" } else { "or less" };
    let old = old(c, now);
    // A number under 0 beside "goal 0" reads as overshot: there the goal says which side of it is good.
    let under = c.now.as_ref().is_some_and(|n| n.value < 0.0);
    let goal = |v: f64| if v == 0.0 && !under { "goal 0".to_owned() } else { format!("goal {} {side}", num(v)) };
    let big = c.now.as_ref().map_or_else(|| "<b>no number</b>".to_owned(), |n| format!(r#"<span class="big">{}</span> <small>{}</small><br><small>{}</small>"#, num(n.value), esc(&c.label), esc(&when(n.at, now))));
    let mut out = format!(r#"<article class="tile{}"><div style="display:flex;justify-content:space-between;align-items:baseline;gap:10px"><b style="min-width:0">{}</b><span style="white-space:nowrap;text-align:right">{big}</span></div>"#, if old.is_some() { " warn" } else { "" }, esc(&c.name));
    let one = c.now.is_some() && c.curve.len() < 2;
    let mut beside: Vec<String> = c.start.iter().filter(|_| !one).map(|p| format!("from {}", num(p.value))).collect();
    if let Some(best) = c.best.as_ref().filter(|_| !one) {
        beside.push(if c.now.as_ref().is_some_and(|n| num(n.value) == num(best.value)) { "best yet".into() } else { format!("best {}", num(best.value)) });
    }
    if one { beside.push("first number".into()); }
    if let Some(g) = c.goals.first() { beside.push(goal(g.value)); }
    if let Some(days) = c.days { beside.push(format!("{days} days in a row ({} met)", c.days_met.unwrap_or(0))); }
    if c.state == State::Goal { beside.push("<b>goal reached</b>".into()); }
    let mut first = vec![beside.join(", ")];
    if let Some(old) = old { first.push(format!("<b>{old}</b>")); }
    if let (State::NoNumber, true, Some(why)) = (&c.state, signed_in, &c.source) { first.push(format!("why: {}", esc(why))); }
    let mut after = Vec::new();
    let next = c.next.as_ref().filter(|n| signed_in && n.plain.is_some());
    if signed_in {
        if let Some((plain, at)) = c.last.as_ref().and_then(|l| l.plain.as_ref().map(|p| (p, l.at))) { after.push(format!("last: {}, {}", esc(plain), esc(&when(at, now)))); }
    }
    if let Some(next) = next {
        let by = next.by.as_deref().map(|by| parse_date(by).map_or_else(|| by.to_owned(), |(y, m, d)| day_word(days_from_civil(y, m, d), local_day(now))));
        let rest: String = [next.who.as_deref(), by.as_deref()].into_iter().flatten().map(|w| format!(", {}", esc(w))).collect();
        after.push(format!("next: {}{rest}", esc(next.plain.as_deref().unwrap_or_default())));
    }
    let behind = c.state == State::Climbing;
    if behind && !c.planned { after.push("nobody has said the next step".into()); }
    let mut tail = Vec::new();
    match idle_days(c, now) {
        Some(days) => tail.push(format!("<b>no step for {days} day{}</b>", if days == 1 { "" } else { "s" })),
        None if behind && c.last.is_none() => tail.push("no step written yet".to_owned()),
        None => {}
    }
    // Who climbs, unless the next step already names the same one: whole, and never on the goal's line.
    if next.is_none_or(|n| n.who != c.who) { tail.push(format!(r#"<span style="white-space:nowrap">climbs: {}</span>"#, esc(c.who.as_deref().unwrap_or("nobody named")))); }
    for words in tail {
        match after.last_mut() { Some(line) => { let _ = write!(line, " · {words}"); } None => after.push(words) }
    }
    let lines = |all: Vec<String>| all.into_iter().map(|words| format!(r#"<span class="sub">{words}</span>"#)).collect::<String>();
    out.push_str(&lines(first));
    let mut more = String::new();
    for g in c.goals.iter().skip(1) {
        let read = |p: &Option<Point>| p.as_ref().map_or_else(|| "none".to_owned(), |p| num(p.value));
        let _ = write!(more, r#"<p class="sub">{}: now {}, best {}, {}</p>"#, esc(g.caption.as_deref().unwrap_or("second goal")), read(&g.now), read(&g.best), goal(g.value));
    }
    out.push_str(&curve(c, &more, now));
    out + &lines(after) + "</article>"
}

pub(crate) fn draw(data: &PageData, signed_in: bool) -> String {
    let now = fleetd_infra::time::now_epoch();
    let (mut climbs, mut body) = (Vec::new(), String::from("<h1>Climbs</h1>"));
    for (i, entry) in data.facts.get("document").and_then(Value::as_array).into_iter().flatten().enumerate() {
        match Climb::deserialize(entry) {
            Ok(climb) if !climb.goals.is_empty() => climbs.push(climb),
            _ => {
                let name = ["name", "id"].iter().find_map(|k| entry.get(k).and_then(Value::as_str)).unwrap_or("no name");
                let _ = write!(body, r#"<p class="notice warn">Climb {} in the file ({}) could not be read.</p>"#, i + 1, esc(name));
            }
        }
    }
    if data.state == "unknown" {
        body.push_str(r#"<p class="notice warn">The record of the climbs could not be read.</p>"#);
    } else if data.facts.get("document").and_then(Value::as_array).is_none_or(Vec::is_empty) {
        body.push_str(r#"<p class="notice">No climb has written a number yet. A climb is a number somebody wants better, with a goal for it; an agent starts one with the hillclimb program.</p>"#);
    }
    climbs.sort_by_key(|c| (c.state, old(c, now).is_none() && idle_days(c, now).is_none()));
    if !climbs.is_empty() {
        let abbr = Zone::local().abbr_at(now as i64);
        let zone = if ["PST", "PDT"].contains(&abbr.as_str()) { "Pacific" } else { &abbr };
        let cards: String = climbs.iter().map(|c| block(c, signed_in, now)).collect();
        let _ = write!(body, r#"<div class="climbs">{cards}</div><p class="sub">Times are {}.</p>"#, esc(zone));
    }
    body
}
