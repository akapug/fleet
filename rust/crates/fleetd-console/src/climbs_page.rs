
use crate::backing::{read_json_document, BackingStore, PageData, ReadError};
use crate::cache::page_weight;
use crate::settings::PageBudgets;
use crate::look::{self, Ink, Layer, Track};
use crate::render::esc;
use crate::settings::ConsoleSettings;
use crate::decisions::owner_zone;
use fleetd_infra::time::{days_from_civil, parse_date, UtcTimestamp, Zone};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt::Write as _;

const BUCKETS: usize = 60;
/// The one part of a climb that is not at first sight: its curve, with the dates under it and its second goals. The page
/// draws the climb's own line and asks for this by name (`/climbs?part=curve&id=NAME`), the way /signing asks for its
/// receipts and /guards for the rest of them; a climb opens its own, so the page never grows with the ones it holds.
pub(crate) const CURVE: &str = "curve";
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
    id: Option<String>, name: String, label: String, better: Better, goals: Vec<Goal>, days: Option<u32>, days_met: Option<u32>, state: State,
    start: Option<Point>, best: Option<Point>, now: Option<Point>, stale_after: Option<At>, last: Option<Last>, next: Option<Next>,
    who: Option<String>, source: Option<String>, curve: Vec<(At, f64)>, #[serde(default)] planned: bool,
}

impl Climb {
    fn curve_key(&self) -> &str {
        self.id.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(&self.name)
    }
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
fn day_word(day: i64, today: i64, zone: &Zone) -> String {
    match day - today {
        0 => "today".into(),
        -1 => "yesterday".into(),
        1 => "tomorrow".into(),
        _ => look::moment_in(zone, (day * 86_400 + 43_200) as f64).split(", ").next().unwrap_or_default().to_owned(),
    }
}

fn local_day(t: f64, zone: &Zone) -> i64 { (t as i64 + zone.offset_at(t as i64)).div_euclid(86_400) }

fn when(at: At, now: f64, zone: &Zone) -> String {
    let day = day_word(local_day(at.0, zone), local_day(now, zone), zone);
    match look::moment_in(zone, at.0).split_once(", ") { Some((_, clock)) if day == "today" => format!("{day} {clock}"), _ => day }
}

/// The curve over its own first and last number, each goal a dashed line; a number holds until the next one. The drawing is
/// what opens the rest: it grows, with its dates and `more` under it. No page script reads a value out of it, so it is one
/// drawing with none written beside it.
fn curve(c: &Climb, id: &str, more: &str, now: f64, zone: &Zone) -> String {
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
    format!(r#"<section id="{id}">{drawn}{axis}<p class="sub">first {first}, last {last}</p>{more}</section>"#,
        id = part_id(id), drawn = look::spark(&Track { name: &c.label, top: 0.0, from: from.0, to: to.0, layers: &layers, bands: &[] }),
        axis = look::span_axis(from.0, to.0, zone), first = esc(&when(from, now, zone)), last = esc(&when(to, now, zone)))
}

/// Whether this climb has a curve to draw at all: two numbers, and a last one after its first. The page offers the fold
/// only where [`curve`] will answer, so no fold ever stands asking for what has nothing to give.
fn drawable(c: &Climb) -> bool { c.curve.last().is_some_and(|&(to, _)| c.curve.first().is_some_and(|&(from, _)| to.0 > from.0)) }

/// The holder's own id, which the part answers under (`assets/console_parts.js` replaces the holder with what it is given).
/// Percent-encoded so free-form climb names stay valid HTML5 ids (no whitespace, quotes, or tags) while plain ASCII ids
/// like `c0` stay unchanged (`part-curve-c0`).
pub(crate) fn part_id(id: &str) -> String { format!("part-{CURVE}-{}", crate::pages_b2::qenc(id)) }

/// The climb's curve as its own part, or nothing where the climb has no curve to draw: the section the holder is replaced
/// by, and no `data-part` of its own, because this part is asked for when its fold is opened, not as the page loads.
fn curve_part(c: &Climb, id: &str, now: f64, zone: &Zone) -> String {
    if !drawable(c) { return String::new(); }
    let mut more = String::new();
    for g in c.goals.iter().skip(1) {
        let read = |p: &Option<Point>| p.as_ref().map_or_else(|| "none".to_owned(), |p| num(p.value));
        let _ = write!(more, r#"<p class="sub">{}: now {}, best {}, {}</p>"#,
            esc(g.caption.as_deref().unwrap_or("second goal")), read(&g.now), read(&g.best), goal(c, g.value));
    }
    curve(c, id, &more, now, zone)
}

/// One climb's curve, drawn from the record alone (`?part=curve&id=NAME`): the section under the id the page left its
/// holder with, and nothing where that climb is not in the record, is unread, or has no curve to draw.
pub(crate) fn curve_for(data: &PageData, id: &str, budgets: &PageBudgets, settings: &ConsoleSettings) -> String {
    if id.is_empty() { return String::new(); }
    let zone = owner_zone(settings);
    let now = fleetd_infra::time::now_epoch();
    let held = data.facts.get("document").and_then(Value::as_array);
    let found = held
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|entry| Climb::deserialize(entry).ok())
        .find(|c| c.curve_key() == id);
    let drawn = found.map_or_else(String::new, |c| curve_part(&c, id, now, &zone));
    let bar = PageBudgets::budget_usize(&budgets.bytes, "climbs").unwrap_or(usize::MAX);
    if !drawn.is_empty() && page_weight(&drawn).bytes > bar {
        return format!(r#"<section id="{}"><p class="notice warn">This climb's curve is too long to draw here.</p></section>"#, part_id(id));
    }
    drawn
}

/// A goal and which side of it is good. Beside "goal 0" that needs no word, unless the number is under 0 and reads as overshot.
fn goal(c: &Climb, v: f64) -> String {
    if v == 0.0 && c.now.as_ref().is_none_or(|n| n.value >= 0.0) { return "goal 0".to_owned(); }
    format!("goal {} {}", num(v), if matches!(c.better, Better::More) { "or more" } else { "or less" })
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
fn block(c: &Climb, signed_in: bool, now: f64, zone: &Zone) -> String {
    let old = old(c, now);
    // A goal its writer captions "limit" is a bar that was held, not a wish: past it the card warns like a stale one.
    let over = c.state == State::Climbing && c.goals.first().is_some_and(|g| g.caption.as_deref() == Some("limit"));
    let big = c.now.as_ref().map_or_else(|| "<b>no number</b>".to_owned(), |n| format!(r#"<span class="big">{}</span> <small>{}</small><br><small>{}</small>"#, num(n.value), esc(&c.label), esc(&when(n.at, now, zone))));
    let id = c.id.as_deref().filter(|s| !s.trim().is_empty()).map_or_else(String::new, |id| format!(r#" id="climb-{}""#, esc(id)));
    let mut out = format!(r#"<article{id} class="tile{}"><div class="top"><b>{}</b><span>{big}</span></div>"#, if old.is_some() || over { " warn" } else { "" }, esc(&c.name));
    let one = c.now.is_some() && c.curve.len() < 2;
    let mut beside: Vec<String> = c.start.iter().filter(|_| !one).map(|p| format!("from {}", num(p.value))).collect();
    if let Some(best) = c.best.as_ref().filter(|_| !one) {
        beside.push(if c.now.as_ref().is_some_and(|n| num(n.value) == num(best.value)) { "best yet".into() } else { format!("best {}", num(best.value)) });
    }
    if one { beside.push("first number".into()); }
    if let Some(g) = c.goals.first() { beside.push(goal(c, g.value)); }
    if let Some(days) = c.days { beside.push(format!("{days} days in a row ({} met)", c.days_met.unwrap_or(0))); }
    if c.state == State::Goal { beside.push("<b>goal reached</b>".into()); }
    if over { beside.push("<b>over its limit</b>".into()); }
    let mut first = vec![beside.join(", ")];
    if let Some(old) = old { first.push(format!("<b>{old}</b>")); }
    if let (State::NoNumber, true, Some(why)) = (&c.state, signed_in, &c.source) { first.push(format!("why: {}", esc(why))); }
    let mut after = Vec::new();
    let next = c.next.as_ref().filter(|n| signed_in && n.plain.is_some());
    if signed_in {
        if let Some((plain, at)) = c.last.as_ref().and_then(|l| l.plain.as_ref().map(|p| (p, l.at))) { after.push(format!("last: {}, {}", esc(plain), esc(&when(at, now, zone)))); }
    }
    if let Some(next) = next {
        let by = next.by.as_deref().map(|by| parse_date(by).map_or_else(|| by.to_owned(), |(y, m, d)| day_word(days_from_civil(y, m, d), local_day(now, zone), zone)));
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
    if next.is_none_or(|n| n.who != c.who) { tail.push(format!(r#"<span class="one">climbs: {}</span>"#, esc(c.who.as_deref().unwrap_or("nobody named")))); }
    for words in tail {
        match after.last_mut() { Some(line) => { let _ = write!(line, " · {words}"); } None => after.push(words) }
    }
    let lines = |all: Vec<String>| all.into_iter().map(|words| format!(r#"<span class="sub">{words}</span>"#)).collect::<String>();
    out.push_str(&lines(first));
    // The curve is the one thing a climb carries that no card needs at first sight, and it is what grows with the climb and
    // its tries: the fold stands closed here and its part is asked for when he opens it (crate::CURVE).
    let holder = match drawable(c).then(|| c.curve_key()) {
        Some(key) if !key.is_empty() => format!(
            r#"<details><summary aria-label="open the curve">{}</summary><div id="{}" data-opens><p data-part-wait><a href="/climbs?part={}&amp;id={}">Show it</a></p></div></details>"#,
            esc(&c.label), part_id(key), CURVE, crate::pages_b2::qenc(key)),
        _ => String::new(),
    };
    out.push_str(&holder);
    out + &lines(after) + "</article>"
}

pub(crate) fn draw(data: &PageData, signed_in: bool, settings: &ConsoleSettings) -> String {
    let zone = owner_zone(settings);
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
        let abbr = zone.abbr_at(now as i64);
        let zone_name = if ["PST", "PDT"].contains(&abbr.as_str()) { "Pacific" } else { &abbr };
        let cards: String = climbs.iter().map(|c| block(c, signed_in, now, &zone)).collect();
        let _ = write!(body, r#"<div class="climbs">{cards}</div><p class="sub">Times are {}.</p>"#, esc(zone_name));
    }
    body
}

/// danger: reached-people: without this proof /climbs grows past its bar with every climb it holds, and the hub
/// stops answering it. A climb's curve is the one part that is not at first sight and the one that grows with the
/// climb and its tries, so it leaves the page and is asked for by the climb that opens it; the page must stay under
/// the bar no matter how many climbs and how long each curve.
#[cfg(test)]
#[test]
fn a_climbs_page_stays_under_its_bar_and_a_climb_opens_its_own_curve() {
    use crate::cache::over_budget;
    use crate::listen::ListenerKind;
    use std::io::{Cursor, Read, Write};
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    /// A reader of his own: signed in, so the page carries the words a visitor never sees (`last:` and `next:`).
    struct Him;
    impl crate::http::OwnerAuthority for Him { fn valid_owner_session(&self, token: &str) -> bool { token == "owner-sess" } }
    impl crate::http::DomainWrite for Him {
        fn write(&self, _: &str, _: Value) -> Result<crate::http::WriteOutcome, crate::http::WriteError> { panic!("GET must not write") }
    }
    struct Wire(Cursor<Vec<u8>>, Vec<u8>);
    impl Read for Wire { fn read(&mut self, to: &mut [u8]) -> std::io::Result<usize> { self.0.read(to) } }
    impl Write for Wire {
        fn write(&mut self, said: &[u8]) -> std::io::Result<usize> { self.1.extend_from_slice(said); Ok(said.len()) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let now = fleetd_infra::time::now_epoch() as i64;
    let at = |secs: i64| json!(fleetd_infra::time::epoch_ts(now + secs));
    let climb = |i: usize, tries: usize| json!({"id": format!("c{i}"), "name": format!("Climb {i}"), "unit": "of 100", "better": "less",
        "goals": [{"value": 5}, {"value": 2, "what": "second goal"}], "state": "climbing", "next": {"plain": "run it again"},
        "last": {"plain": "ran it", "at": at(-60)},
        "now": {"value": 9.0 - i as f64 / 100.0, "at": at(-60)}, "stale_after": at(3600),
        "curve": (0..tries).map(|t| json!([at(-(tries as i64 - t as i64) * 60), 40.0 + (t as f64 * 7.0).sin()])).collect::<Vec<_>>()});
    let root = std::env::temp_dir().join(format!("g5-climbs-bar-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("climbs")).unwrap();
    let console = crate::http::Console::try_new(root.clone(), ConsoleSettings::default(), None, Arc::new(Him), Arc::new(Him)).unwrap();
    let page = |target: &str| {
        let req = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: fleet_owner=owner-sess\r\n\r\n", port = console.settings().port);
        let mut wire = Wire(Cursor::new(req.into_bytes()), Vec::new());
        console.handle_stream(&mut wire, IpAddr::V4(Ipv4Addr::LOCALHOST), ListenerKind::Loopback).unwrap();
        String::from_utf8_lossy(&wire.1).into_owned()
    };
    let write = |climbs: &[Value]| std::fs::write(root.join("climbs/climbs.json"), serde_json::to_string(climbs).unwrap()).unwrap();
    // Thirty climbs of 400 tries each: the record of today is 23 climbs whose curves run near 80 points.
    let draws = || (0..30).map(|i| climb(i, 400)).collect::<Vec<_>>();
    write(&draws());
    let html = page("/climbs");
    let weight = page_weight(&html);
    let over = over_budget(&console.settings().budgets, "climbs", &weight);
    let bar = crate::settings::PageBudgets::default().bytes.get("*").copied().unwrap_or_default();
    assert!(over.is_empty(), "/climbs is over its bar of {bar}: {over:?} of {weight:?}");
    assert!(weight.bytes < 46_080, "/climbs weighs {} bytes over 30 climbs of 400 tries each, under the 45 KB he asked for: {weight:?}", weight.bytes);
    // Nothing readable is lost: every climb still shows its name, its number, its aim and its next step at first sight.
    for i in 0..30 {
        let card = html.split("<article").find(|b| b.contains(&format!("id=\"climb-c{i}\""))).unwrap_or_else(|| panic!("no card c{i}: {html}"));
        let card = card.split("</article>").next().unwrap();
        assert!(card.contains(&format!("Climb {i}")) && card.contains("goal 5 or less") && card.contains("next: run it again"), "{card}");
        // The curve is not here: it is asked for by name, and answered under the id this fold left.
        assert!(!card.contains("plot spark"), "card c{i} still carries its curve: {card}");
        let asked = page(&format!("/climbs?part=curve&id=c{i}"));
        assert!(asked.contains(&format!("id=\"{}\"", part_id(&format!("c{i}")))), "no curve for c{i}: {asked}");
        assert!(asked.contains("second goal") && asked.contains("goal 2 or less") && asked.contains("first "), "the curve lost its words: {asked}");
    }
    let extract_href = |html: &str, needle: &str| -> String {
        let card = html.split("<article").find(|b| b.contains(needle)).unwrap_or_else(|| panic!("no card for {needle}: {html}"));
        let href = card.split("href=\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or_else(|| panic!("no curve href for {needle}: {card}"));
        href.replace("&amp;", "&")
    };
    let cases = [
        ("No id climb", json!({"name": "No id climb", "unit": "of 100", "better": "less",
            "goals": [{"value": 5}], "state": "climbing",
            "now": {"value": 9.0, "at": at(-60)}, "stale_after": at(3600),
            "curve": [json!([at(-7200), 40.0]), json!([at(-60), 42.0])]})),
        ("Empty id climb", json!({"id": "", "name": "Empty id climb", "unit": "of 100", "better": "less",
            "goals": [{"value": 5}], "state": "climbing",
            "now": {"value": 9.0, "at": at(-60)}, "stale_after": at(3600),
            "curve": [json!([at(-7200), 40.0]), json!([at(-60), 42.0])]})),
        ("Speed \"p95\" <x onmouseover=\"y\">", json!({"name": "Speed \"p95\" <x onmouseover=\"y\">", "unit": "ms", "better": "less",
            "goals": [{"value": 50}], "state": "climbing",
            "now": {"value": 90.0, "at": at(-60)}, "stale_after": at(3600),
            "curve": [json!([at(-7200), 100.0]), json!([at(-60), 90.0])]})),
        ("CPU & RAM +10% #1", json!({"name": "CPU & RAM +10% #1", "unit": "%", "better": "less",
            "goals": [{"value": 50}], "state": "climbing",
            "now": {"value": 70.0, "at": at(-60)}, "stale_after": at(3600),
            "curve": [json!([at(-7200), 80.0]), json!([at(-60), 70.0])]})),
    ];
    let payload: Vec<Value> = cases.iter().map(|(_, v)| v.clone()).collect();
    write(&payload);
    let html = page("/climbs");
    assert!(!html.contains("id=\"climb-\""), "empty id emitted bare climb- id: {html}");
    assert!(!html.contains("<x ") && !html.contains("onmouseover=\""), "unescaped attribute breakout in /climbs: {html}");
    for (name, _) in &cases {
        let want_id = part_id(name);
        assert!(!want_id.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '&')), "unsafe DOM id for {name:?}: {want_id}");
        assert!(html.contains(&format!("id=\"{want_id}\"")), "missing holder id for {name:?} ({want_id}): {html}");
        let href = extract_href(&html, &esc(name));
        let asked = page(&href);
        assert!(!asked.contains("<x ") && !asked.contains("onmouseover=\""), "unescaped attribute breakout in curve part for {name:?}: {asked}");
        assert!(asked.contains(&format!("<section id=\"{want_id}\">")), "curve part did not match holder id for {name:?} via {href}: {asked}");
    }
    let _ = std::fs::remove_dir_all(&root);
}
