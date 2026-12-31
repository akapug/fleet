//! Dedicated HTML renderers for Batch 1.
//!
//! Every renderer consumes the same `PageData` used by `?format=json`, escapes dynamic strings via
//! `render::escape_into`, reports unreadable sources as `UNKNOWN`, and draws owner write controls
//! only as links onto the owner door's origin (`door`), never as dead JS-less buttons.

use crate::{backing::PageData, decisions::free_text, owner_reads::UNREAD_SWITCHES, pages_b2::{form_link, qenc, row_window}, registry::Page, render::{esc, pill}, signed::{self, Column, SIGN_IN}};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

fn sv<'a>(v: &'a Value, k: &str) -> &'a str { v.get(k).and_then(Value::as_str).unwrap_or("") }
fn sv2<'a>(v: &'a Value, a: &str, b: &str) -> &'a str { let x = sv(v, a); if x.is_empty() { sv(v, b) } else { x } }
/// One step of the review order in plain words.
fn rung_said(rung: &str) -> String {
    match rung { "council" => "ask several fresh readers together".into(), "wait-for-reset" => "wait until the accounts refill".into(), name => format!("ask {name}") }
}
fn score_text(v: &Value) -> String {
    match v.get("score") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Number(n)) => format!("{n} of 100"),
        _ => "—".into(),
    }
}
fn qv<'a>(q: &'a Map<String, Value>, k: &str) -> &'a str { q.get(k).and_then(Value::as_str).unwrap_or("") }
fn bv(v: &Value, k: &str) -> bool { v.get(k).and_then(Value::as_bool) == Some(true) }
fn uv(v: &Value, k: &str) -> u64 { v.get(k).and_then(Value::as_u64).unwrap_or(0) }
fn ou(v: &Value, k: &str, def: &str) -> String { v.get(k).and_then(Value::as_u64).map_or_else(|| def.into(), |n| n.to_string()) }
fn av<'a>(v: &'a Value, k: &str) -> &'a [Value] { v.get(k).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
/// The open count day by day, with its highest and lowest number and its first and last date. The words stand outside
/// the drawing, which is stretched to the page's width.
fn burn_chart(series: &[Value]) -> String {
    let (Some(first), Some(last)) = (series.first(), series.last()) else { return String::new() };
    let open: Vec<u64> = series.iter().map(|p| uv(p, "open")).collect();
    let (low, high) = (open.iter().copied().min().unwrap_or(0), open.iter().copied().max().unwrap_or(0));
    let at = |i: usize, v: u64| format!("{:.1},{:.1}", i as f64 * 600.0 / (open.len().max(2) - 1) as f64, 154.0 - (v - low) as f64 / (high - low).max(1) as f64 * 148.0);
    let mut lines: Vec<Vec<String>> = vec![open.first().map(|v| at(0, *v)).into_iter().collect()];
    let mut counted = String::new();
    let joined = |names: &[String]| if names.len() == 2 { format!("{} and {}", names[0], names[1]) } else { names.join(", ") };
    for (i, pair) in series.windows(2).enumerate() {
        let names = |p: &Value| { let mut n: Vec<String> = av(p, "projects").iter().filter_map(Value::as_str).map(str::to_owned).collect(); n.sort(); n };
        let (before, now) = (names(&pair[0]), names(&pair[1]));
        let changed = !before.is_empty() && before != now;
        if changed { lines.push(Vec::new()); }
        if let Some(line) = lines.last_mut() { line.push(at(i + 1, open[i + 1])); }
        if changed {
            let now_words = if now.is_empty() { "nothing".to_owned() } else { joined(&now) };
            counted = format!(r#"<p class="notice">From {} the count covers {} instead of {}, so the line before that day does not compare.</p>"#, esc(sv(&pair[1], "day")), esc(&now_words), esc(&joined(&before)));
        }
    }
    let drawn: String = lines.iter().map(|l| format!(r#"<polyline class="count" vector-effect="non-scaling-stroke" points="{}"/>"#, l.join(" "))).collect();
    format!(r#"<p class="sub">Highest {high}</p><svg class="burndown" viewBox="0 0 600 160" width="600" height="160" preserveAspectRatio="none" role="img" aria-label="open problems by day"><path class="axis" style="fill:none" vector-effect="non-scaling-stroke" d="M0,0V160H600"/>{drawn}</svg><p class="sub">Lowest {low}</p><p class="sub" style="display:flex;justify-content:space-between;max-width:none"><span>{}</span><span>{}</span></p>{counted}"#, esc(sv(first, "day")), esc(sv(last, "day")))
}

/// A land by the change it brought, where the checkout told it, then its commit and project.
fn land_cell(r: &Value) -> String {
    let (link, project) = (code(&sv(r, "sha").chars().take(12).collect::<String>()), esc(sv2(r, "project", "repo")));
    match sv(r, "subject") {
        "" => {
            let branch = sv(r, "lane").strip_prefix("lane/").unwrap_or(sv(r, "lane"));
            let branch = branch.split('~').next().unwrap_or(branch);
            if branch.is_empty() { format!("{link}<p class=\"sub\">{project}</p>") }
            else { format!("{}<p class=\"sub\">{link} {project}</p>", esc(&branch.replace('-', " "))) }
        }
        said => format!("{}<p class=\"sub\">{link} {project}</p>", esc(&crate::look_home::clipped(said, 72))),
    }
}

/// A lane's change count ("lane/x~58", the second-and-later change of one branch) is noise in the list: the name is
/// drawn without it, and the whole id stays in the title.
fn lane_cell(lane: &str) -> String {
    let (name, tail) = lane.strip_suffix(" (undone)").map_or((lane, ""), |n| (n, " (undone)"));
    let Some((branch, n)) = name.rsplit_once('~') else { return esc(lane) };
    if branch.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) { return esc(lane) }
    format!(r#"<span title="{}">{}{}</span>"#, esc(lane), esc(branch), esc(tail))
}

fn av_any<'a>(v: &'a Value, ks: &[&str]) -> &'a [Value] { ks.iter().find_map(|k| { let a = av(v, k); (!a.is_empty()).then_some(a) }).unwrap_or(&[]) }
fn fa<'a>(d: &'a PageData, k: &str) -> &'a [Value] { d.facts.get(k).and_then(Value::as_array).map_or(&[], Vec::as_slice) }
pub(crate) fn code(s: &str) -> String { format!("<code>{}</code>", esc(s)) }
/// A recorded instant as the shell says every time (assets/console.js settle): in the reader's zone, with its day when that
/// is not today. Text that is no instant is shown as it is.
/// The drives a box holds, as the box itself listed them, with the time when that was an earlier pass; for a box never
/// read, what vitals.devices says of it. Sizes are decimal, as on the drive's label.
fn drives_line(b: &Value, generated: &str) -> String {
    let rows = av(b, "drives");
    if rows.is_empty() {
        let said = sv(b, "drives_said");
        if !said.is_empty() { return format!(r#"<p>Drives, as reported by hand and not read from the box yet: {}</p>"#, free_text(said)); }
        return if av(b, "disks").is_empty() { "<p>Drives: not read from the box.</p>".into() }
            else { "<p>Drive models and sizes: not read from the box.</p>".into() };
    }
    let words: Vec<String> = rows.iter().map(|r| {
        let kind = match sv(r, "kind") { "nvme" => "NVMe", "ssd" => "SSD", "spinning" => "spinning", "usb" => "USB", k => k };
        let gb = uv(r, "bytes") as f64 / 1e9;
        let size = if gb >= 1000.0 { format!("{:.1} TB", gb / 1000.0) } else { format!("{gb:.0} GB") };
        format!("<b>{} {size}</b>", esc(kind))
    }).collect();
    let at = sv(b, "drives_read");
    let earlier = if at.is_empty() || at == generated { String::new() } else { format!(" (read {})", when(at)) };
    format!("<p>Drives: {}{earlier}</p>", words.join(", "))
}

fn when(s: &str) -> String {
    if crate::decisions::stamp_epoch(s).is_none() { return esc(s); }
    format!("<time datetime=\"{0}\">{0}</time>", esc(s))
}

pub(crate) fn code_path(s: &str) -> String {
    let e = esc(s);
    let mut out = String::with_capacity(e.len() + 8);
    for (i, part) in e.split('/').enumerate() {
        if i > 0 { out.push('/'); out.push_str("<wbr>"); }
        out.push_str(part);
    }
    format!("<code>{out}</code>")
}
fn chip(on: bool, href: &str, lab: &str) -> String { format!(r#"<a class="pill{}" href="{}">{}</a>"#, if on { " ok" } else { "" }, esc(href), esc(lab)) }
pub(crate) fn tile(href: &str, lab: &str, big: &str, sub: &str, warn: bool) -> String { keyed_tile(href, lab, lab, big, sub, warn) }
pub(crate) fn keyed_tile(href: &str, key: &str, lab: &str, big: &str, sub: &str, warn: bool) -> String {
    format!(r#"<a class="tile{}" href="{}" data-home-key="{}"><span class="lab">{}</span><span class="big">{}</span><span class="sub">{}</span></a>"#, if warn { " warn" } else { "" }, esc(href), esc(key), esc(lab), esc(big), esc(sub))
}
fn mktr_a<T>(id: &str, heads: &[&str], xs: impl Iterator<Item = T>, f: impl Fn(T) -> (String, Vec<String>)) -> String {
    let ida = if id.is_empty() { String::new() } else { format!(r#" id="{}""#, esc(id)) };
    let body: String = xs.map(|x| { let (ra, cs) = f(x); format!("<tr{ra}>{}</tr>", cs.iter().map(|c| format!("<td>{c}</td>")).collect::<String>()) }).collect();
    // The .scroll box keeps a wide table.cols from pushing the page wide (gate-8): the table scrolls in its own
    // box instead of forcing the column past the viewport. A markup wrapper, not display:block on the table.
    format!(r#"<div class="scroll"><table class="cols"{ida}><thead><tr>{}</tr></thead><tbody>{body}</tbody></table></div>"#, heads.iter().map(|h| format!("<th>{}</th>", esc(h))).collect::<String>())
}
fn mktr<T>(id: &str, heads: &[&str], xs: impl Iterator<Item = T>, f: impl Fn(T) -> Vec<String>) -> String { mktr_a(id, heads, xs, |x| (String::new(), f(x))) }

fn num_text(v: &Value, k: &str) -> Option<String> {
    let f = v.get(k).and_then(Value::as_f64).filter(|f| f.is_finite())?;
    Some(if f == 0.0 { "0".to_string() } else { format!("{f}") })
}

/// the source implementation `cardText`: one card's readings as "98% busy · 66 C · 172 W · 0 rpm", or "no reading".
fn card_text(c: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(b) = num_text(c, "busy_pct") { parts.push(format!("{b}% busy")); }
    if let Some(t) = num_text(c, "temp_c") { parts.push(format!("{t} C")); }
    if let Some(w) = num_text(c, "power_w") { parts.push(format!("{w} W")); }
    if let Some(r) = c.get("fan_rpm").and_then(Value::as_f64).filter(|r| r.is_finite() && *r > 0.0) { parts.push(format!("{r} rpm")); }
    if parts.is_empty() { "no reading".to_string() } else { parts.join(" · ") }
}

/// the source implementation `procText`: the processes holding this card's render node.
fn proc_text(c: &Value, withheld: bool) -> String {
    match c.get("procs") {
        None if withheld => format!("what runs on it: {}", signed::SIGN_IN),
        Some(Value::Array(ps)) if ps.is_empty() => "no process seen (probe user only)".to_string(),
        Some(Value::Array(ps)) => format!("used by {}", ps.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")),
        _ => "what runs on it did not read".to_string(),
    }
}

/// The day a week "2026-W23" began, "Jun 1"; None for a label of another shape.
fn week_day(label: &str) -> Option<String> {
    let (year, week) = label.split_once("-W")?;
    let (year, week): (i64, i64) = (year.parse().ok()?, week.parse().ok().filter(|w| (1..=53).contains(w))?);
    let fourth = fleetd_infra::time::days_from_civil(year, 1, 4);
    // Day 0 of the epoch was a Thursday.
    let (_, month, day) = fleetd_infra::time::civil_from_days(fourth - (fourth + 3).rem_euclid(7) + (week - 1) * 7);
    Some(format!("{} {day}", crate::decisions::month_abbr(month)))
}

/// Dates under the weekly bars, at even steps from the first bar to the last.
fn week_axis(weeks: &[&str]) -> String {
    let last = weeks.len().saturating_sub(1);
    let mut at: Vec<usize> = (0..4).map(|i| (i * last + 1) / 3).collect();
    at.dedup();
    let days: String = at.iter().filter_map(|&i| weeks.get(i).and_then(|w| week_day(w))).map(|d| format!("<span>{d}</span>")).collect();
    format!(r#"<p class="sub" style="display:flex;justify-content:space-between;width:320px;margin-top:0">{days}</p>"#)
}

/// "2026-W48" in words.
fn week_words(label: Option<&&str>) -> String {
    let label = label.copied().unwrap_or_default();
    esc(&label.split_once("-W").map_or_else(|| label.to_owned(), |(year, week)| format!("week {week} of {year}")))
}

fn booked_cards(b: &Value) -> String { b.get("cards").and_then(Value::as_array).map(|cs| cs.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")).unwrap_or_default() }

/// the source implementation `holdText`: the card booking's cards and holder.
fn hold_text(b: &Value, withheld: bool) -> String {
    let cards = booked_cards(b);
    let cards = if cards == "none" { String::new() } else { format!("{cards} ") };
    let held = match b.get("holder").and_then(Value::as_str) {
        None if withheld => "held; sign in to see by whom".to_owned(),
        holder => format!("held by {}", match holder.unwrap_or("?") { id if id.starts_with("prn_") => "an account with no name here", name => name }),
    };
    let left = b.get("left").and_then(Value::as_str).unwrap_or("");
    format!("{cards}{held}{}", if left.is_empty() { String::new() } else { format!(" · {left} left") })
}

/// The box's card bookings: the vitals' `card_booking` and the further ones in its `also`.
fn card_holds(b: &Value) -> Vec<&Value> {
    b.get("card_booking").filter(|v| !v.is_null()).into_iter().flat_map(|first| std::iter::once(first).chain(av(first, "also"))).collect()
}

fn gpu_card_rows(b: &Value, withheld: bool) -> String {
    let mut rows = String::new();
    for c in av(b, "gpu_cards") {
        let name = sv(c, "name");
        let mem = match (num_text(c, "mem_used_mb"), num_text(c, "mem_total_mb")) {
            (Some(u), Some(t)) => format!("{u}/{t} MB"),
            (Some(u), None) => format!("{u} MB"),
            _ => String::new(),
        };
        let detail = [name.to_string(), card_text(c), mem, proc_text(c, withheld)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
        rows.push_str(&format!(r#"<p class="sub">card: {}</p>"#, esc(&detail)));
    }
    for bk in card_holds(b) {
        let purpose = sv(bk, "purpose");
        let detail = format!("{}{}", hold_text(bk, withheld), if purpose.is_empty() { String::new() } else { format!(" · {purpose}") });
        // `cards=none` books the machine and no card.
        let what = if booked_cards(bk) == "none" { "machine booking, no card" } else { "card hold" };
        rows.push_str(&format!(r#"<p class="sub">{what}: {}</p>"#, esc(&detail)));
    }
    rows
}

/// A switch as a person would name it; the setting beside it is what is stored.
pub(crate) fn switch_said(name: &str) -> String {
    match name {
        "headline" => "One-line endings on turns nobody asked for",
        "stop_ending" => "Hold agents to that ending",
        "notifications" => "Messages to your phone",
        "mood" => "Agents say their mood",
        "teammates" => "Thanks between agents",
        "statusline" => "Footer in agent windows",
        "feedback" => "Agent complaints set priorities",
        "culture_store" => "Past work added to your questions",
        "actuators" => "All automatic fixes",
        "actuators.learn" => "Automatic fix: learning",
        "actuators.repeat_ask" => "Automatic fix: the same thing asked twice",
        "actuators.friction" => "Automatic fix: friction",
        "actuators.compaction" => "Automatic fix: shortening a long session",
        _ => name,
    }.to_owned()
}

/// Why a page did not read: every source's own reason, in the order they were tried.
pub(crate) fn unread_why(data: &PageData) -> String {
    let whys: Vec<&str> = data.sources.iter().filter_map(|s| s.why.as_deref()).collect();
    if whys.is_empty() { "source unreadable".into() } else { whys.join("; ") }
}

pub(crate) fn draw(page: &Page, data: &PageData, query: &Map<String, Value>, write: bool, door: Option<&str>) -> String {
    // The land record is written at the first landing, so no file is a new fleet's state. A lost record looks the same, and
    // the words leave room for that. A read that failed any other way stays a warning with its reason.
    if page.key == "landed" && data.state == "unknown" && unread_why(data) == crate::backing::ReadError::NotFound.to_string() {
        return format!(r#"<h1>{}</h1><p class="notice warn">No landing is on record. That is right if nothing has landed yet; if changes have, their record is missing.</p>"#, esc(page.title));
    }
    if page.key == "drives" && data.state == "unknown" && unread_why(data) == crate::estate_readers::NO_DISKS_READ {
        return format!(r#"<h1>{}</h1><p class="notice warn">{}</p>"#, esc(page.title), esc(crate::estate_readers::NO_DISKS_READ));
    }
    if page.key == "configs" && data.state == "unknown" && unread_why(data) == crate::backing::ReadError::NotFound.to_string() {
        return format!(r#"<h1>{}</h1><p class="notice">No skills folder yet. One appears when a skill is installed on this computer.</p>"#, esc(page.title));
    }
    if data.state == "unknown" {
        let why = unread_why(data);
        let words = if why == crate::backing::ReadError::NotFound.to_string() {
            "Nothing is on record for this page yet. That is right on a new fleet.".to_string()
        } else if why.starts_with("read failed:") || why.starts_with("shape unreadable:") || why.starts_with("source exceeds") || why == "source unreadable" {
            "This page could not be read just now. Reload it in a minute.".to_string()
        } else {
            why
        };
        return format!(r#"<h1>{}</h1><p class="notice warn">{}</p>"#, esc(page.title), esc(&words));
    }
    let d = data.facts.get("document").unwrap_or(&Value::Null);
    let withheld = signed::withheld(data);
    match page.key {
        "actuators" => {
            let mut o = String::from("<h1>Switches <small>what is on, and what is off</small></h1>");
            if let Some(m) = d.get("toggles").and_then(Value::as_object) { o.push_str(&mktr_a("", &["Switch", "State", ""], m.iter().filter(|(k, _)| !UNREAD_SWITCHES.contains(&k.as_str())), |(k, r)| { let (en, st) = (bv(r, "enabled"), if sv(r, "status") == "UNKNOWN" { "UNKNOWN" } else if bv(r, "enabled") { "Enabled" } else { "Off" }); let lbl = switch_said(k); let held = k.starts_with("actuators.") && !en && bv(r, "value"); let (en, st) = (en || held, if held { "Off while All automatic fixes is off" } else { st }); (format!(r#" data-actuator="{}" title="{}""#, esc(k), esc(sv(r, "key"))), vec![esc(&lbl), esc(st), if write && st != "UNKNOWN" { format!(r#"{}<button data-busy="Saving…">{}</button>{}"#, crate::press::form("/api/owner/toggle", &format!("toggle:{k}"), &serde_json::json!({"name": k, "action": if en { "off" } else { "on" }, "because": "actuators console switch"})), if en { "Turn off" } else { "Turn on" }, crate::press::END) } else { String::new() }]) })); }
            o
        }
        "burndown" => {
            let (hours, open) = (uv(d, "hours"), uv(d, "open_now"));
            let health = crate::work_page::burndown_health_html(&data.facts, qv(query, "project"));
            if sv(d, "state") == "empty" { format!(r#"<h1>Burndown <small>last {hours} hours</small></h1>{health}<p class="sub">No day has been counted yet.</p>"#) } else {
                let span = if hours >= 48 { format!("{} days", hours / 24) } else { format!("{hours} hours") };
                let ser = av_any(d, &["series", "points"]);
                let svg = burn_chart(ser);
                // The day's count is that day's; only a document with no day in it is of now.
                let day = ser.last().map_or("", |p| sv(p, "day"));
                let at = if day.is_empty() { "now".to_owned() } else { format!("on {day}") };
                let whose_list: Vec<&str> = ser.last().map_or(&[][..], |p| av(p, "projects")).iter().filter_map(Value::as_str).collect();
                // The headline says of what it counts: the projects this burndown reads, as Home counts all projects.
                let scope = if whose_list.is_empty() { "All projects".to_owned() } else { format!("{} only", whose_list.join(" and ")) };
                let whose = if whose_list.is_empty() { String::new() } else { format!(" of {}", whose_list.join(" or ")) };
                let means = format!("A problem is one open task{whose}, counted once a day. Work and Home count now, and also the tasks that name no project.");
                let (at_esc, means_esc, caption) = (esc(&at), esc(&means), esc(sv(d, "caption")));
                let (open_t, opened_t, closed_t) = (tile("#", "Open", &open.to_string(), &at, false), tile("#", "Opened", &uv(d, "opened").to_string(), &format!("in {span}"), false), tile("#", "Closed", &uv(d, "closed").to_string(), &format!("in {span}"), false));
                format!(r#"<h1>Burndown <small>{scope}: {open} problems open {at_esc}, over the last {span}</small></h1>{health}<p class="sub">{means_esc}</p><div class="tiles">{open_t}{opened_t}{closed_t}</div>{svg}<p class="sub">{caption} <a href="{path}">Were they done when promised?</a></p>"#, path = crate::due_truth::PATH)
            }
        }
        "configs" => {
            let (bad, f) = (av(d, "bad"), qv(query, "skills"));
            // One folder reached from two homes (a link) is one skill, listed once with both homes.
            let mut skills: Vec<Value> = Vec::new();
            for r in av(d, "skills") {
                match skills.iter_mut().find(|s| !sv(r, "real").is_empty() && ["name", "real"].iter().all(|k| sv(s, k) == sv(r, k)) && bv(s, "disabled") == bv(r, "disabled")) {
                    Some(seen) => seen["home"] = Value::from(format!("{}, {}", sv(seen, "home"), sv(r, "home"))),
                    None => skills.push(r.clone()),
                }
            }
            let skill_flags = |r: &Value| -> Vec<&'static str> {
                let mut fl = Vec::new();
                if bv(r, "shadowed") { fl.push("shadowed"); }
                if bv(r, "diverged") { fl.push("diverged"); }
                if r.get("has_manifest").and_then(Value::as_bool) == Some(false) { fl.push("no manifest"); }
                fl
            };
            let is_flg = |r: &&Value| !skill_flags(r).is_empty();
            let (off, flg) = (skills.iter().filter(|r| bv(r, "disabled")).count(), skills.iter().filter(is_flg).count());
            let listed: Vec<&Value> = skills.iter().filter(|r| match f { "off" => bv(r, "disabled"), "flagged" => is_flg(r), _ => true }).collect();
            let (page, nav) = row_window(&listed, query, "skills_page", "/configs", 20);
            let writable = door.is_some() && listed.iter().any(|r| !sv(r, "path").is_empty());
            let ro = if writable || listed.is_empty() { String::new() } else { " · read only".to_owned() };
            // A visitor who cannot change anything sees no Change column at all, not an empty one.
            let can_write = door.is_some();
            let heads: &[&str] = if can_write { &["Skill", "State", "Home", "Change"] } else { &["Skill", "State", "Home"] };
            let stbl = nav + &mktr("", heads, page.iter().copied(), |r| {
                let (dis, p) = (bv(r, "disabled"), sv(r, "path"));
                let mut state_cell = pill(if dis { "warn" } else { "ok" }, if dis { "off" } else { "on" });
                for fl in skill_flags(r) {
                    state_cell.push(' ');
                    state_cell.push_str(&pill("warn", fl));
                }
                let mut cells = vec![esc(sv(r, "name")), state_cell, code(sv(r, "home"))];
                if can_write { cells.push(if !p.is_empty() { form_link(door, "skill", p, if dis { "Turn on" } else { "Turn off" }) } else { String::new() }); }
                cells
            });
            let bhtml = if bad.is_empty() { String::new() } else { format!("<h2>Broken links</h2><ul>{}</ul>", bad.iter().map(|b| format!("<li>{}: {}</li>", code(sv(b, "path")), esc(signed::said(withheld, b, &["why"]).unwrap_or("no reason was given")))).collect::<String>()) };
            let homes = d.get("files").map_or(&[][..], |fl| av(fl, "homes"));
            let (homes, homes_nav) = row_window(homes, query, "homes_page", "/configs", 4);
            let open = if qv(query, "homes_page").is_empty() { "" } else { " open" };
            let fhtml: String = Some(homes).map(|homes| homes.iter().map(|h| format!("<details><summary>{} <small>{}</small></summary>{}</details>", code(sv(h, "home")), esc(sv(h, "harness")), mktr("", &["File", "Kind", "Open"], av(h, "files").iter(), |x| { let p = sv(x, "path"); vec![code(sv(x, "rel")), esc(sv(x, "kind")), if door.is_some() && !p.is_empty() { form_link(door, "config", p, "Edit") } else { "Read".into() }] }))).collect()).unwrap_or_default();
            let fhtml = if fhtml.is_empty() { r#"<p class="sub">None yet. One shows here once an agent program has its folder on this computer.</p>"#.to_owned() } else { fhtml };
            let flag_sub = match (flg, bad.len()) {
                (0, 0) => "issues".to_owned(),
                (s, 0) => format!("{s} {}", if s == 1 { "flagged skill" } else { "flagged skills" }),
                (0, b) => format!("{b} {}", if b == 1 { "broken link" } else { "broken links" }),
                (s, b) => format!("{s} {}, {b} broken {}", if s == 1 { "skill" } else { "skills" }, if b == 1 { "link" } else { "links" }),
            };
            format!(r#"<h1>Skills <small>skills and config files{ro}</small></h1><div class="tiles">{}{}{}</div>{stbl}{bhtml}<details{open}><summary>Config files of every home</summary>{homes_nav}{fhtml}</details>{}"#, tile("/configs", "Skills", &(skills.len() - off).to_string(), "enabled", false), tile("/configs?skills=off", "Turned off", &off.to_string(), "disabled", off > 0), tile("/configs?skills=flagged", "Flagged", &(flg + bad.len()).to_string(), &flag_sub, flg + bad.len() > 0), data.facts.get("precompute").map_or_else(String::new, |p| crate::pages_ops_supply::precompute_section(p, query)))
        }
        "drives" => {
            let (boxes, uf) = (av(d, "boxes"), av(d, "unread_fab").iter().filter_map(Value::as_str).collect::<Vec<_>>());
            let stale = if bv(d, "stale") { format!(r#"<p class="notice warn">STALE: older than {}s.</p>"#, uv(d, "stale_after_s")) } else { String::new() };
            let unread = if uf.is_empty() { String::new() } else { format!(r#"<p class="notice warn">Named by fab nodes with no vitals row: {}.</p>"#, esc(&uf.join(", "))) };
            let (mut total_mounts, mut high_mounts, mut alert_boxes) = (0usize, 0usize, uf.len());
            let mut worst_wear: Option<(u64, String)> = None;
            for b in boxes {
                let host = sv(b, "host");
                let mut box_alert = false;
                for dk in av(b, "disks") {
                    if bv(dk, "excluded") { continue; }
                    total_mounts += 1;
                    let pct = uv(dk, "used_pct");
                    if pct >= 80 { high_mounts += 1; }
                    if pct >= 90 || !sv(dk, "fence").is_empty() || bv(dk, "ro") { box_alert = true; }
                }
                if let Some(hw) = b.get("hw").filter(|v| v.is_object()) {
                    for w in av(hw, "wear") {
                        if let Some(days) = w.get("days").and_then(Value::as_u64) {
                            if worst_wear.as_ref().is_none_or(|(best, _)| days < *best) {
                                worst_wear = Some((days, format!("{host} {}", sv(w, "dev"))));
                            }
                            if days < 90 { box_alert = true; }
                        }
                    }
                    if !av(hw, "errors").is_empty() || !sv(hw, "nvme_slowed").is_empty() { box_alert = true; }
                }
                if box_alert { alert_boxes += 1; }
            }
            let (wear_big, wear_sub, wear_warn) = match worst_wear {
                Some((days, who)) => (format!("{days}d"), format!("left on {who}"), days < 90),
                None => ("not read".to_owned(), "SMART wear".to_owned(), false),
            };
            let summary_tiles = format!(
                r#"<div class="tiles">{}{}{}{}</div>"#,
                tile("#drives-list", "Boxes", &boxes.len().to_string(), "on the drive list", false),
                tile("#drives-list", "High mounts", &high_mounts.to_string(), &format!("≥ 80% of {total_mounts}"), high_mounts > 0),
                tile("#drives-list", "Worst wear", &wear_big, &wear_sub, wear_warn),
                tile("#drives-list", "Alerts", &alert_boxes.to_string(), if alert_boxes == 1 { "box to check" } else { "boxes to check" }, alert_boxes > 0),
            );
            let (shown, nav) = row_window(boxes, query, "page", "/drives", 20);
            let cards: String = shown.iter().map(|b| {
                let (skipped, measured): (Vec<&Value>, Vec<&Value>) = av(b, "disks").iter().partition(|dk| bv(dk, "excluded"));
                fn note(withheld: bool, dk: &Value) -> Option<String> {
                    let base = signed::said(withheld, dk, &["note"]).map(str::to_owned);
                    let role = (!withheld).then(|| sv(dk, "drive_role")).filter(|s| !s.is_empty()).map(str::to_owned);
                    match (role, base) {
                        (Some(r), Some(b)) if b != r => Some(format!("{r} — {b}")),
                        (Some(r), _) => Some(r),
                        (None, b) => b,
                    }
                }
                let row = |dk: &Value| {
                    let pct = uv(dk, "used_pct");
                    let note_html = format!(r#"<p class="sub">{}</p>"#, free_text(note(withheld, dk).as_deref().unwrap_or("none")));
                    let mut used = if bv(dk, "excluded") { pill("warn", "NOT MEASURED") } else { pill(if pct >= 90 { "bad" } else if pct >= 80 { "warn" } else { "ok" }, &format!("{pct}%")) };
                    if !sv(dk, "fence").is_empty() { used.push(' '); used.push_str(&pill("warn", "FENCED")); }
                    if bv(dk, "ro") { used.push(' '); used.push_str(&pill("warn", "READ-ONLY")); }
                    vec![code_path(sv(dk, "mount")), code(sv(dk, "fs_type")), used, note_html]
                };
                let table = |of: &[&Value]| {
                    let notes: Vec<Option<String>> = of.iter().map(|dk| note(withheld, dk)).collect();
                    let col = Column::of("Note", notes.iter().map(|n| n.as_deref()));
                    col.line() + &mktr("", &col.row(vec!["Mount", "FS", "Used", "Note"], 3), of.iter().copied(), |dk| col.row(row(dk), 3))
                };
                let mut disks = if measured.is_empty() { "<p class=\"sub\">No disk was measured.</p>".to_owned() } else { table(&measured) };
                if !skipped.is_empty() { disks.push_str(&format!("<details><summary>{} not measured: set aside in the drive list</summary>{}</details>", skipped.len(), table(&skipped))); }
                let held = drives_line(b, sv(d, "generated"));
                let hw_html = hw_health_html(b);
                let map_note = if withheld || sv(b, "map_note").is_empty() { String::new() } else { format!(r#"<p class="sub">{}</p>"#, free_text(sv(b, "map_note"))) };
                let contents = drive_contents_html(b, withheld);
                let card_rows = gpu_card_rows(b, withheld);
                // Compact summary line for the closed <details> row: busiest mount %, worst wear days, and SMART error badge.
                let mut badges: Vec<String> = Vec::new();
                if let Some(max_pct) = measured.iter().map(|dk| uv(dk, "used_pct")).max() {
                    let kind = if max_pct >= 90 { "bad" } else if max_pct >= 80 { "warn" } else { "ok" };
                    badges.push(pill(kind, &format!("max {max_pct}%")));
                } else {
                    badges.push(pill("", "no mounts"));
                }
                if let Some(hw) = b.get("hw").filter(|v| v.is_object()) {
                    if let Some(min_days) = av(hw, "wear").iter().filter_map(|w| w.get("days").and_then(Value::as_u64)).min() {
                        badges.push(pill(if min_days < 90 { "bad" } else { "ok" }, &format!("{min_days}d wear")));
                    }
                    let err_n = av(hw, "errors").len();
                    if err_n > 0 {
                        badges.push(pill("bad", &format!("{err_n} SMART {}", if err_n == 1 { "error" } else { "errors" })));
                    }
                    if !sv(hw, "nvme_slowed").is_empty() {
                        badges.push(pill("warn", "NVMe throttled"));
                    }
                }
                if measured.iter().any(|dk| !sv(dk, "fence").is_empty()) { badges.push(pill("warn", "FENCED")); }
                if measured.iter().any(|dk| bv(dk, "ro")) { badges.push(pill("warn", "RO")); }
                format!(
                    r#"<details class="node drive-box"><summary class="drive-head"><code>{}</code> <span class="drive-badges">{}</span></summary>{map_note}{held}{hw_html}{disks}{contents}{card_rows}</details>"#,
                    esc(sv(b, "host")),
                    badges.join(" ")
                )
            }).collect();
            let declared = match sv(d, "devices_error") { "" => String::new(), why => format!(r#"<p class="notice warn">The list of declared drives did not read: {}.</p>"#, free_text(why)) };
            let cloud = cloud_drives_html(d);
            let links = network_links_html(d, withheld);
            format!(r#"<h1>Disks <small>{} on the drive list, read {}; <a href="/nodes">Boxes</a> counts only those that take jobs</small></h1>{summary_tiles}{stale}{unread}{declared}<div class="drive-list" id="drives-list">{cards}</div>{nav}{cloud}{links}<p class="sub"><a href="/chat">Suggest a drive-map change in chat</a></p>"#, boxes.len(), when(sv(d, "generated")))
        }
        "experts" => {
            let ((qq, qf), cols) = ((qv(query, "q"), qv(query, "files")), &["Expert", "State", "Family", "Built at", "Last used", "Commits since", "Act on it"][..if write { 7 } else { 6 }]);
            let (ql, fl) = (qq.to_ascii_lowercase(), qf.to_ascii_lowercase());
            let (lib, older): (Vec<&Value>, Vec<&Value>) = fa(data, "records").iter().filter(|r| { let h = format!("{} {} {} {}", sv(r, "topic"), sv(r, "seat"), sv(r, "domain"), av(r, "files").iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")).to_ascii_lowercase(); (ql.is_empty() || h.contains(&ql)) && (fl.is_empty() || h.contains(&fl)) }).partition(|r| r.get("library").and_then(Value::as_bool).unwrap_or_else(|| !sv(r, "topic").is_empty()));
            // Each is a crate::press form: the button names the action, the form holds the topic, and only Ask sends the question.
            let form = |id: &str, topic: &str| crate::press::form("/api/owner/experts", id, &serde_json::json!({"topic": topic}));
            let ebtn = |act: &str, lab: &str, busy: &str, verb: &str, conf: &str| format!(r#"<button name="action" value="{act}"{} data-busy="{busy}" data-ask="{conf}" data-agent-action="expert.{act}" data-agent-verb="{}" data-agent-confirm="{conf}">{lab}</button>"#, if act == "ask" { "" } else { r#" data-drop="question" formnovalidate"# }, esc(verb), conf = esc(conf));
            let rfn = |r: &Value| {
                let (t, st) = (sv(r, "topic"), sv(r, "state"));
                let is_cur = r.get("current").and_then(Value::as_bool) != Some(false);
                let ctrls = if !write { String::new() } else if !is_cur { r#"<span class="sub">a newer row answers this topic</span>"#.into() } else if t.is_empty() { r#"<span class="sub">no topic on its record to ask by</span>"#.into() } else {
                    let mut c = format!(r#"{}<input name="question" aria-label="Question for the {} expert" placeholder="Ask a question" required> {}"#, form(&format!("expert:{}", sv2(r, "sid", "topic")), t), esc(t), ebtn("ask", "Ask", "Asking…", &format!("fleet expert ask {t} QUESTION"), &format!("Ask the {t} expert this question in a fork.")));
                    if st == "warm" { c.push(' '); c.push_str(&ebtn("expire", "Expire now", "Expiring…", &format!("fleet expert expire --topic {t} --apply"), &format!("Archive the {t} expert now."))); }
                    c.push_str(crate::press::END);
                    c
                };
                (format!(r#" data-expert="{}""#, esc(sv2(r, "sid", "topic"))), vec![{
                    // Its topic, else its agent, else what it knows; each thing said once.
                    let mut names: Vec<&str> = Vec::new();
                    for name in [t, sv(r, "seat"), sv(r, "domain")] { if !name.is_empty() && !names.contains(&name) { names.push(name); } }
                    match names.split_first() { None => "no name on its record".into(), Some((first, more)) => format!("{}<p class=\"sub\">{}</p>", esc(first), esc(&more.join(" "))) }
                }, esc(st), esc(sv(r, "family")), when(sv(r, "built_at")), when(sv(r, "last_used")), esc(&ou(r, "drift", "not read")), ctrls].into_iter().take(cols.len()).collect::<Vec<_>>())
            };
            let sw = if write && (!lib.is_empty() || !older.is_empty()) { format!("{}{}{}", form("expert-idle", ""), ebtn("expire-idle", "Archive every idle expert now", "Archiving…", "fleet expert expire --apply", "Archive every warm expert already past its idle time now."), crate::press::END) } else { String::new() };
            let (shown_lib, lib_nav) = row_window(&lib, query, "lib_page", "/experts", 13);
            let (shown_older, older_nav) = row_window(&older, query, "page", "/experts", 10);
            let oh = if older.is_empty() { String::new() } else {
                let open = !qv(query, "page").is_empty() || !ql.is_empty() || !fl.is_empty();
                format!("<details{}><summary>Older session experts <small>{}</small></summary>{older_nav}{}</details>", if open { " open" } else { "" }, older.len(), mktr_a("", cols, shown_older.iter().copied(), rfn))
            };
            let none = if lib.is_empty() && older.is_empty() && !(qq.is_empty() && qf.is_empty()) { r#"<p>No expert matches that.</p>"# } else { "" };
            format!(r#"<h1>Experts <small>{} in library, {} older</small></h1><p class="sub">An expert is a saved agent session on one subject, kept so that it can be asked again.</p><form class="find"><input name="q" value="{}" placeholder="Find an expert" aria-label="Find an expert"> <input name="files" value="{}" placeholder="by a file it knows" aria-label="By a file it knows"> <button type="submit" class="button">Find</button></form>{none}{sw}<h2>Library</h2>{lib_nav}{}{oh}{}"#, lib.len(), older.len(), esc(qq), esc(qf), if lib.is_empty() { r#"<p class="sub">No expert is in the library.</p>"#.to_owned() } else { mktr_a("", cols, shown_lib.iter().copied(), rfn) }, if fa(data, "records").iter().any(|r| r.get("drift").is_none()) { r#"<p class="sub">Commits since is how many changes the code has had since an expert was built. Not read: no commit or repository is on record for it, or the repository did not answer.</p>"# } else { "" })
        }
        "features" => {
            if let Some(pieces) = data.facts.get("pieces").and_then(Value::as_array) {
                let (flt, mut total, mut cnts, mut by_k) = (
                    qv(query, "status"),
                    0usize,
                    BTreeMap::<&str, usize>::new(),
                    BTreeMap::<&str, Vec<(&str, &str, String)>>::new(),
                );
                for p in pieces {
                    let name = sv(p, "name");
                    let kind = match sv(p, "kind") { "" => "Other", "foundation" => "Foundation", "plug-in" => "Plug-in", other => other };
                    let st = sv(p, "status");
                    let doc = sv(p, "doc");
                    let verbs: Vec<&str> = av(p, "routes").iter().filter_map(Value::as_str).collect();
                    let detail = if verbs.is_empty() {
                        doc.to_owned()
                    } else if doc.is_empty() {
                        verbs.join(", ")
                    } else {
                        format!("{doc} ({})", verbs.join(", "))
                    };
                    let clipped = if detail.chars().count() <= 280 {
                        detail
                    } else {
                        format!("{} ...", detail.chars().take(280).collect::<String>().trim_end())
                    };
                    total += 1;
                    *cnts.entry(st).or_default() += 1;
                    if flt.is_empty() || st.eq_ignore_ascii_case(flt) {
                        by_k.entry(kind).or_default().push((name, st, clipped));
                    }
                }
                let tiles: String = cnts
                    .iter()
                    .map(|(st, n)| tile(&format!("?status={}", qenc(st)), st, &n.to_string(), "features", *st != "shipped"))
                    .collect();
                let secs: String = by_k
                    .iter()
                    .map(|(k, rs)| {
                        format!(
                            "<details{}><summary>{} <small>{}</small></summary>{}</details>",
                            if flt.is_empty() { "" } else { " open" },
                            esc(k),
                            rs.len(),
                            mktr("", &["Piece", "Status", "Description"], rs.iter(), |r| {
                                vec![code(r.0), pill(if r.1 == "shipped" { "ok" } else { "warn" }, r.1), esc(&r.2)]
                            })
                        )
                    })
                    .collect();
                let tiles_div = if cnts.len() > 1 { format!(r#"<div class="tiles">{tiles}</div>"#) } else { String::new() };
                return format!(r#"<h1>Features <small>{total} shipped pieces</small></h1>{tiles_div}{secs}"#);
            }
            // FEATURES.md's rows (estate_readers `feature_rows`). A reader who is not signed in has the last column taken
            // off (signed.rs) and keeps the names, states and counts.
            let Some(rows) = data.facts.get("features").and_then(Value::as_array) else {
                return "<h1>Features</h1><p>The list of features: not read, and no reason was given.</p>".to_owned();
            };
            let (flt, mut cnts, mut by_s) = (qv(query, "status"), BTreeMap::<&str, usize>::new(), BTreeMap::<&str, Vec<(&str, &str, &str)>>::new());
            for r in rows {
                let st = sv(r, "state");
                *cnts.entry(st).or_default() += 1;
                if flt.is_empty() || st.eq_ignore_ascii_case(flt) { by_s.entry(sv(r, "group")).or_default().push((sv(r, "name"), st, sv(r, "note"))); }
            }
            let total = rows.len();
            // The first screen says what a visitor can do with each today, not the table's internal status word.
            let status_said = |st: &str| -> String { match st {
                "consolidate" => "folded into the one best way".to_owned(),
                "post-0.1" => "set aside until after 0.1".to_owned(),
                other => other.to_owned(),
            } };
            let heads: &[&str] = if withheld { &["Feature", "Status"] } else { &["Feature", "Status", "Still missing"] };
            let unsaid = if withheld { format!(r#"<p class="sub">Still missing: {SIGN_IN}.</p>"#) } else { String::new() };
            let tiles: String = cnts.iter().map(|(st, n)| tile(&format!("?status={}", qenc(st)), &status_said(st), &n.to_string(), if *n == 1 { "feature" } else { "features" }, !matches!(*st, "BUILT" | "live" | "full"))).collect();
            let secs: String = by_s.iter().map(|(s, rs)| format!("<details{}><summary>{} <small>{}</small></summary>{}</details>", if flt.is_empty() { "" } else { " open" }, esc(s), rs.len(), mktr("", heads, rs.iter(), |r| { let mut cells = vec![esc(r.0), pill(if matches!(r.1, "BUILT" | "live" | "full") { "ok" } else { "warn" }, &status_said(r.1)), esc(r.2)]; cells.truncate(heads.len()); cells }))).collect();
            let unit = if total == 1 { "feature" } else { "features" };
            let tiles_div = if cnts.len() > 1 { format!(r#"<div class="tiles">{tiles}</div>"#) } else { String::new() };
            format!(r#"<h1>Features <small>{total} {unit}</small></h1>{tiles_div}{unsaid}{secs}"#)
        }
        "fire" => {
            let cures = av(d, "cures");
            let (shown, nav) = row_window(cures, query, "cures", "/fire", 12);
            let proven = cures.iter().filter(|c| sv(c, "state") == "patch proven").count();
            let lane = |c| signed::said(withheld, c, &["lane"]);
            let lanes = Column::of("Branch", shown.iter().map(lane));
            let table = mktr("cures", &lanes.row(vec!["Began", "Branch", "Answer"], 1), shown.iter(), |c| {
                let (state, why) = (sv(c, "state"), signed::said(withheld, c, &["job", "why"]).unwrap_or(""));
                let kind = match state { "patch proven" => "ok", "no patch" => "", _ => "warn" };
                lanes.row(vec![when(sv(c, "at")), esc(lane(c).unwrap_or("not named")), format!("{}<p class=\"sub\">{}</p>", pill(kind, state), crate::decisions::free_text(why))], 1)
            });
            let lead = if cures.is_empty() { "no failing change has asked for a fix".to_owned() } else { format!("{proven} of the last {} failing changes have a tested fix", cures.len()) };
            format!(r#"<h1>Fire <small>fixes the local model tries for failing changes</small></h1><p class="lead">{lead}</p>{nav}{}{table}<p class="sub"><a href="{}" title="fire.cure_red">Turn these fixes off on the Settings page</a></p>"#, lanes.line(), esc(&crate::press::setting_href("fire.cure_red", "fire.cure_red", "")))
        }
        "landed" => {
            let (rows, sel, mut projs) = (fa(data, "rows"), qv(query, "project"), BTreeMap::<&str, usize>::new());
            for r in rows { let p = sv2(r, "project", "repo"); if !p.is_empty() { *projs.entry(p).or_default() += 1; } }
            let mut chips = chip(sel.is_empty(), "/landed", &format!("every project {}", rows.len()));
            for (p, n) in &projs { chips.push_str(&chip(sel == *p, &format!("?project={}", qenc(p)), &format!("{p} {n}"))); }
            let filtered: Vec<&Value> = rows.iter().rev().filter(|r| sel.is_empty() || sv(r, "project") == sel || sv(r, "repo") == sel).collect();
            let (shown, nav) = row_window(&filtered, query, "page", "/landed", 15);
            // A column nobody filled says nothing.
            let (by, trunk) = (shown.iter().any(|r| !sv2(r, "author", "by").is_empty()), shown.iter().any(|r| r.get("trunk_red").and_then(Value::as_u64).is_some()));
            let heads: Vec<&str> = [("When", true), ("Land", true), ("Branch", true), ("By", by), ("Trunk", trunk)].into_iter().filter_map(|(h, on)| on.then_some(h)).collect();
            let keep = [true, true, true, by, trunk];
            let delivery = match data.facts.get("land_readings").and_then(Value::as_array).filter(|a| !a.is_empty()) {
                Some(rs) => {
                    let (sentence, more) = crate::ops_readings::main_in_words(rs, withheld, fleetd_infra::time::now_epoch(), &fleetd_infra::time::Zone::local());
                    format!(
                        "{sentence}<details class=\"quiet\"><summary>How landing goes</summary>{more}{}</details>",
                        crate::ops_readings::draw_readings_table(rs, withheld),
                    )
                }
                None => String::new(),
            };
            let none = rows.iter().filter(|r| sv(r, "subject").is_empty()).count();
            let untitled = if none == 0 { String::new() } else { format!(r#"<p class="sub">{none} of these {} changes stand here without a title: theirs did not read.</p>"#, rows.len()) };
            let flow = crate::land_flow::draw_facts(&data.facts, rows, sel, withheld);
            format!(r#"<h1>Land record</h1>{flow}{delivery}{}<div class="chips">{chips}</div>{untitled}{nav}{}"#, data.facts.get("stopped").and_then(Value::as_str).map_or_else(String::new, |s| format!(r#"<p class="notice warn">{}</p>"#, esc(s))), mktr("lands", &heads, shown.iter().copied(), |r| vec![when(sv(r, "ts")), land_cell(r), lane_cell(sv(r, "lane")), esc(sv2(r, "author", "by")), r.get("trunk_red").and_then(Value::as_u64).map_or_else(String::new, |n| format!("{n} red"))].into_iter().zip(keep).filter_map(|(cell, on)| on.then_some(cell)).collect()))
        }
        "lanes" => {
            let (projs, sel, held) = (av(d, "projects"), qv(query, "project"), qv(query, "held") == "1");
            if sel.is_empty() {
                let lanes_of = |p: &Value| p.get("lanes").and_then(Value::as_array).map(|l| (l.iter().filter(|x| bv(x, "held")).count(), l.len()));
                let mut found: Vec<&Value> = projs.iter().filter(|p| lanes_of(p).is_some_and(|(_, n)| n > 0)).collect();
                found.sort_by_key(|p| std::cmp::Reverse(lanes_of(p)));
                let mut unread: Vec<&Value> = projs.iter().filter(|p| lanes_of(p).is_none()).collect();
                unread.sort_by(|a, b| sv(a, "project").cmp(sv(b, "project")));
                let row = |p: &&Value| {
                    let (nm, wt, wt_why) = (sv(p, "project"), p.get("worktrees").and_then(Value::as_u64), p.get("worktrees_why").and_then(Value::as_str));
                    let wt_why = signed::said(withheld, p, &["worktrees_why"]).or(wt_why);
                    let wt_cell = wt.map_or_else(|| wt_why.map_or_else(|| "UNKNOWN".into(), |w| format!("UNKNOWN ({})", esc(w))), |n| format!("{n} worktree{}", if n == 1 { "" } else { "s" }));
                    let (held_n, lanes_len) = lanes_of(p).unwrap_or((0, 0));
                    let lanes_cell = crate::pages_ops_supply::lanes_words(Some(held_n as u64), Some(lanes_len as u64));
                    vec![format!(r#"<a href="?project={}"><b>{}</b></a>"#, esc(&qenc(nm)), esc(nm)), wt_cell, lanes_cell]
                };
                let heads = ["Project", "Worktrees", "Branches"];
                let (shown, nav) = row_window(&found, query, "page", "/lanes", 20);
                let mut scope = format!("Branches found in {} of {} registered repos", found.len(), projs.len());
                let table = if found.is_empty() { String::new() } else {
                    scope.push_str("; open a project to read its branches");
                    mktr("index", &heads, shown.iter(), row)
                };
                let unread_row = |p: &&Value| {
                    let (nm, lanes_why) = (sv(p, "project"), p.get("lanes_why").and_then(Value::as_str));
                    let lanes_why = signed::said(withheld, p, &["lanes_why"]).or(lanes_why);
                    vec![
                        format!(r#"<a href="?project={}"><b>{}</b></a>"#, esc(&qenc(nm)), esc(nm)),
                        lanes_why.map_or_else(|| "not read".into(), |w| format!("not read ({})", esc(w))),
                    ]
                };
                let age = crate::pages_ops_supply::age_phrase(d, data);
                let mut out = format!("<h1>Branches <small>{scope}, {age}</small></h1>{nav}{table}");
                if found.is_empty() {
                    let where_ = if unread.is_empty() { "" } else { " in the repos that were read" };
                    out.push_str(&format!(r#"<p class="sub">A branch here is one agent's own copy of a project, where it works on a change before that change lands. None is in work now{where_}.</p>"#));
                }
                if !unread.is_empty() {
                    let (shown, nav) = row_window(&unread, query, "unread_page", "/lanes", 20);
                    out.push_str(&format!("<details{}><summary>{} project{} whose branches were not read</summary>{nav}{}</details>", if query.contains_key("unread_page") { " open" } else { "" }, unread.len(), if unread.len() == 1 { "" } else { "s" }, mktr("unread", &["Project", "Branches"], shown.iter(), unread_row)));
                }
                out
            } else {
                let rows_for = projs.iter().find(|p| sv(p, "project") == sel);
                if rows_for.is_none() && !projs.is_empty() {
                    return format!(r#"<h1>Branches</h1><p class="notice">There is no project named {}.</p><p><a href="/lanes">Every project</a></p>"#, esc(sel));
                }
                let read = rows_for.and_then(|p| p.get("lanes")).and_then(Value::as_array);
                let why = rows_for.and_then(|p| p.get("lanes_why")).and_then(Value::as_str);
                let owned: Vec<Value> = read.cloned().unwrap_or_default();
                let lanes: Vec<&Value> = owned.iter().filter(|l| !held || bv(l, "held")).collect();
                let (shown, nav) = row_window(&lanes, query, "page", "/lanes", 20);
                let body = match read {
                    Some(_) => mktr("lanes", &["Branch", "Holder", "State", "Footprint"], shown.iter().copied(), |l| vec![esc(sv(l, "lane")), esc(sv(l, "holder")), esc(sv(l, "state")), esc(sv(l, "footprint"))]),
                    None => match why {
                        Some(w) => format!(r#"<p class="notice">Its branches were not read: {}.</p>"#, esc(w)),
                        None => "<p class=\"notice\">Its branches were not read: the page reads them one project at a time, and nothing has read this project's branches yet.</p>".to_string(),
                    },
                };
                format!(r#"<h1>Branches <small>{}, {}</small></h1>{nav}{}"#, esc(sel), crate::pages_ops_supply::age_phrase(d, data), body)
            }
        }
        "models" => {
            let (roles, assigns, props, camps, tree) = (av(d, "roles"), d.get("assignments").and_then(Value::as_object), av(d, "proposals"), d.get("evals").map_or(&[][..], |e| av(e, "campaigns")), av(d, "review_tree"));
            let rlist: Vec<&str> = roles.iter().filter_map(Value::as_str).collect();
            // Each is a crate::press form: what it names stands in the form, the button names the action.
            let form = |id: &str, fixed: Value| crate::press::form("/api/owner/models", id, &fixed);
            let (btn, end) = (|act: &str, word: &str, more: &str| format!(r#"<button name="action" value="{act}" data-busy="Saving…"{more}>{word}</button>"#), crate::press::END);
            let opts = |cur: &str, blank: &str| format!(r#"<option value="">{}</option>{}"#, esc(blank), rlist.iter().map(|r| format!(r#"<option value="{}"{}>{}</option>"#, esc(r), if *r == cur { " selected" } else { "" }, esc(r))).collect::<String>());
            // Only a reader who may write has anything under Change.
            let heads: &[&str] = if write { &["Model", "Role", "Change"] } else { &["Model", "Role"] };
            // Compact open summary of assigned models by role so the top screen answers what is serving without sprawling at 390px.
            let assigned_count = assigns.map_or(0, Map::len);
            let assigned_summary = if assigns.is_some_and(Map::is_empty) {
                r#"<p class="sub">No model has a role yet.</p>"#.to_string()
            } else if let Some(m) = assigns {
                let mut by_role: BTreeMap<&str, usize> = BTreeMap::new();
                let mut serving: Vec<String> = Vec::new();
                for (modl, rv) in m {
                    let rs = rv.as_str().unwrap_or("");
                    if !rs.is_empty() { *by_role.entry(rs).or_default() += 1; }
                    if rs == "serving" { serving.push(code(modl)); }
                }
                let counts = by_role.iter().map(|(r, n)| format!("{}: {n}", esc(r))).collect::<Vec<_>>().join(" &middot; ");
                let srv = if serving.is_empty() { String::new() } else { format!("Serving: {}.", serving.join(", ")) };
                let parts: Vec<String> = [(!counts.is_empty()).then(|| format!("{counts}.")), (!srv.is_empty()).then_some(srv)].into_iter().flatten().collect();
                if parts.is_empty() { String::new() } else { format!(r#"<p class="sub">{}</p>"#, parts.join(" ")) }
            } else {
                String::new()
            };
            let ltbl = if assigns.is_some_and(Map::is_empty) {
                String::new()
            } else {
                assigns.map(|m| mktr_a("lifecycle", heads, m.iter(), |(modl, rv)| {
                let rs = rv.as_str().unwrap_or("");
                let mut cells = vec![esc(modl), esc(rs)];
                if write {
                    let undo = if rs == "dropped" { btn("trial", "Undo", r#" data-drop="role""#) } else { btn("drop", "Disqualify", r#" data-drop="role" title="disqualify it: its role becomes dropped""#) };
                    cells.push(format!(r#"{}<select name="role" aria-label="Role of {}">{}</select><input name="because" placeholder="Why (kept with it)" size="14">{} {undo}{end} {}"#, form(&format!("model:{modl}"), serde_json::json!({"name": modl})), esc(modl), opts(rs, "—"), btn("set", "Save role", ""), form_link(door, "model", modl, "Move or rank it")));
                }
                (format!(r#" data-model="{}""#, esc(modl)), cells)
                })).unwrap_or_default()
            };
            let newm = if write { format!(r#"{}<input name="name" placeholder="a model's name" aria-label="A new model's name"><select name="role" aria-label="Its role">{}</select><input name="because" placeholder="Why (kept with it)">{}{end}"#, form("model-new", serde_json::json!({})), opts("", "Pick a role"), btn("set", "Create it", "")) } else { String::new() };
            let lifecycle_fold = if ltbl.is_empty() && newm.is_empty() {
                String::new()
            } else {
                let label = if assigned_count == 0 { "Add a model".to_owned() } else { format!("Assigned models &amp; roles <small>{assigned_count} {}</small>", if assigned_count == 1 { "model" } else { "models" }) };
                format!(r#"<details id="lifecycle-fold"><summary>{label}</summary>{ltbl}{newm}</details>"#)
            };
            let twords: Vec<&str> = tree.iter().filter_map(Value::as_str).collect();
            let tcsv = twords.join(", ");
            let tree_words = if twords.is_empty() { "no order is set".into() } else { format!("First {}.", esc(&twords.iter().map(|r| rung_said(r)).collect::<Vec<_>>().join(", then "))) };
            let tree_meta = if twords.is_empty() { "no order set".to_owned() } else { format!("{} {}", twords.len(), if twords.len() == 1 { "step" } else { "steps" }) };
            let th = format!(
                r#"<details id="review-tree"><summary>Review fallback <small>{tree_meta}</small></summary><p>{tree_words}</p>{}</details>"#,
                // A new rung goes before the last one, the fallback's end, which the verb keeps last.
                if write {
                    let at = if twords.is_empty() { serde_json::json!({}) } else { serde_json::json!({"at": twords.len()}) };
                    format!(r#"{}<label>Order <input name="tree" data-as="list" value="{}" size="46"></label><label>Why <input name="because" placeholder="Why (kept with it)" size="22"></label>{}{end}{}<label>One rung <input name="word" placeholder="e.g. fresh"></label><label>Why <input name="because" placeholder="Why (kept with it)" size="22"></label>{}{}{end}"#,
                        form("tree-order", serde_json::json!({})), esc(&tcsv), btn("tree-set", "Save the order", ""), form("tree-rung", at), btn("tree-add", "Add it", ""), btn("tree-rm", "Take it out", r#" title="disqualify a rung from the fallback""#))
                } else { String::new() }
            );
            let why = |p| signed::said(withheld, p, &["why"]);
            let whys = Column::of("Why", props.iter().map(why));
            // Answered through the door; without one there is nothing to press.
            let mut heads = whys.row(vec!["ID", "Model", "Transition", "Why", ""], 3);
            if door.is_none() { heads.pop(); }
            let ph = if props.is_empty() { String::new() } else { format!(r#"<details id="proposals-fold"><summary>Proposals <small>{} waiting</small></summary>{}{}</details>"#, props.len(), whys.line(), mktr("proposals", &heads, props.iter().enumerate(), |(i, p)| {
                let mut cells = whys.row(vec![code(sv(p, "id")), esc(sv(p, "model")), format!("{} -> {}", esc(sv(p, "from")), esc(sv(p, "to"))), esc(why(p).unwrap_or("none given")), form_link(door, "proposal", &crate::owner_forms::proposal_word(i, p), "Answer")], 3);
                if door.is_none() { cells.pop(); }
                cells
            })) };
            let ch = if camps.is_empty() { String::new() } else { format!(r#"<details id="board-fold"><summary>Eval campaigns <small>{}</small></summary>{}</details>"#, camps.len(), mktr("board", &["Campaign", "Model", "Score", "Status"], camps.iter(), |c| vec![esc(sv(c, "name")), esc(sv(c, "model")), esc(&score_text(c)), esc(sv(c, "status"))])) };
            let lh = local_models_html(d);
            format!(r#"<h1>Models <small>lifecycle, proposals and evals</small></h1><div class="tiles">{}{}{}</div>{assigned_summary}{lifecycle_fold}{th}{ph}{ch}{lh}"#, tile("#lifecycle-fold", "Assigned", &assigned_count.to_string(), if assigned_count == 1 { "model" } else { "models" }, false), tile("#proposals-fold", "Proposals", &props.len().to_string(), "waiting", !props.is_empty()), tile("#board-fold", "Campaigns", &camps.len().to_string(), "evals", false))
        }
        "morning-trend" => {
            let rows = fa(data, "rows");
            if rows.is_empty() { return r#"<h1>Morning trend</h1><p class="sub">No mornings have been written down yet.</p>"#.into(); }
            // A week with nothing written down says so: the trend is not of today.
            let (now, written) = (fleetd_infra::time::now_epoch() as i64, data.facts.get("written_s").and_then(Value::as_i64).unwrap_or(0));
            let zone = fleetd_infra::time::Zone::local();
            let stale = if written > 0 && now - written > 7 * 86_400 { format!(", last written {}", zone.day_clock(written, zone.date_at(now))) } else { String::new() };
            let ((mut sat, mut mix, mut fru), mut wks, mut causes) = ((0usize, 0usize, 0usize), BTreeMap::<&str, (usize, usize, usize)>::new(), BTreeMap::<&str, usize>::new());
            for r in rows {
                let w = wks.entry(sv2(r, "week", "label")).or_default();
                match sv(r, "class") { "satisfied" => { sat += 1; w.0 += 1; } "mixed" => { mix += 1; w.1 += 1; } "frustrated" => { fru += 1; w.2 += 1; } _ => {} }
                if !sv(r, "cause").is_empty() { *causes.entry(sv(r, "cause")).or_default() += 1; }
            }
            let bars: String = wks.values().enumerate().map(|(i, (s, m, f))| { let (x, t) = (10 + i * 28, (*s + *m + *f).max(1) as f64); let (sh, mh, fh) = ((*s as f64 / t * 60.0) as usize, (*m as f64 / t * 60.0) as usize, (*f as f64 / t * 60.0) as usize); format!(r##"<rect x="{x}" y="{}" width="20" height="{sh}" style="fill:var(--accent)"/><rect x="{x}" y="{}" width="20" height="{mh}" style="fill:var(--warn)"/><rect x="{x}" y="{}" width="20" height="{fh}" style="fill:var(--bad)"/>"##, 70usize.saturating_sub(sh), 70usize.saturating_sub(sh + mh), 70usize.saturating_sub(sh + mh + fh)) }).collect();
            let chtml = if causes.is_empty() { String::new() } else { format!(r#"<h2>Top frustration causes <small>a cause is written down for {} of {} mornings</small></h2><div class="chips">{}</div>"#, causes.values().sum::<usize>(), rows.len(), causes.iter().map(|(c, n)| format!(r#"<span class="pill">{} <b>{n}</b></span>"#, esc(c))).collect::<String>()) };
            // 92 of 98 live rows carry no date: a morning is named by its day where that was kept, else by its week.
            let day = |r: &Value| {
                let week = week_words(Some(&sv2(r, "week", "label")));
                match sv(r, "date") { "" => format!("{week}, day not kept"), date => format!("{}, {week}", esc(date)) }
            };
            let (cause, note) = (|r| signed::said(false, r, &["cause"]), |r| signed::said(withheld, r, &["note"]));
            let newest: Vec<&Value> = rows.iter().rev().collect();
            let (shown, nav) = row_window(&newest, query, "page", "/morning-trend", 15);
            let (causes, notes) = (Column::of("Cause", shown.iter().map(|r| cause(*r))), Column::of("Note", shown.iter().map(|r| note(*r))));
            let keep = |cells| causes.row(notes.row(cells, 3), 2);
            let table = notes.line() + &mktr("", &keep(vec!["Morning", "How it went", "Cause", "Note"]), shown.iter().copied(), |r| causes.row(notes.row(vec![day(r), pill(if sv(r, "class") == "satisfied" { "ok" } else { "warn" }, sv(r, "class")), esc(cause(r).unwrap_or("none written down")), esc(note(r).unwrap_or("none written down"))], 3), 2));
            format!(r#"<h1>Morning trend <small>{} mornings in {} weeks{stale}</small></h1><div class="tiles">{}{}{}{}</div><h2>Weekly satisfaction</h2><p class="sub">One bar for each week with a morning, {} to {}: green satisfied, amber mixed, red frustrated, from the bottom up.</p><svg viewBox="0 0 {} 80" width="320" height="80" preserveAspectRatio="none">{bars}</svg>{axis}{chtml}<h2>Recent mornings</h2>{nav}{table}"#, rows.len(), wks.len(), tile("#", "Mornings", &rows.len().to_string(), "logged", false), tile("#", "Satisfied", &sat.to_string(), "mornings", false), tile("#", "Mixed", &mix.to_string(), "mornings", false), tile("#", "Frustrated", &fru.to_string(), "mornings", fru > 0), week_words(wks.keys().next()), week_words(wks.keys().next_back()), (10 + wks.len() * 28).max(320), axis = week_axis(&wks.keys().copied().collect::<Vec<_>>()))
        }
        _ => unreachable!(),
    }
}

/// SMART wear, NVMe throttling, ATA/media errors, and ECC summary per box on /drives (moved from drives.html).
fn hw_health_html(b: &Value) -> String {
    let Some(hw) = b.get("hw").filter(|v| v.is_object()) else {
        return r#"<p class="sub">SMART wear: not read.</p>"#.to_owned();
    };
    let mut parts: Vec<String> = Vec::new();
    for w in av(hw, "wear") {
        let dev = sv(w, "dev");
        let used = w.get("used").and_then(Value::as_u64).map_or_else(|| "?".into(), |u| format!("{u}%"));
        let days = w.get("days").and_then(Value::as_u64);
        let rate = w.get("gb_day").and_then(Value::as_u64).map_or_else(String::new, |g| format!(", {g} GB/d"));
        let (kind, days_txt) = match days {
            Some(d) if d < 90 => ("bad", format!("{d}d left")),
            Some(d) => ("ok", format!("{d}d left")),
            None => ("", if sv(w, "text").is_empty() { "days unread".into() } else { sv(w, "text").to_owned() }),
        };
        parts.push(pill(kind, &format!("{dev} {used} · {days_txt}{rate}")));
    }
    let mut out = if parts.is_empty() { r#"<p class="sub">SMART wear: not read.</p>"#.to_owned() } else { format!(r#"<p class="sub">SMART wear: {}</p>"#, parts.join(" ")) };
    let mut notes = Vec::new();
    if !sv(hw, "nvme_slowed").is_empty() { notes.push(esc(sv(hw, "nvme_slowed"))); }
    if !sv(hw, "ecc").is_empty() { notes.push(esc(sv(hw, "ecc"))); }
    if !sv(hw, "journal").is_empty() { notes.push(format!("ext4 journal {}", esc(sv(hw, "journal")))); }
    let errs: Vec<&str> = av(hw, "errors").iter().filter_map(Value::as_str).collect();
    // A SMART error line is long ("Current_Pending_Sector=1, ...") and ran off a 390px phone, so this pill alone
    // takes `wrap`: `.pill` is nowrap everywhere else and stays so.
    if !errs.is_empty() { notes.push(pill("bad wrap", &format!("SMART errors: {}", errs.join(", ")))); }
    if !notes.is_empty() { out.push_str(&format!(r#"<p class="sub">{}</p>"#, notes.join(" &middot; "))); }
    out
}

fn drive_contents_html(b: &Value, withheld: bool) -> String {
    let rows = av(b, "contents");
    if rows.is_empty() { return String::new(); }
    if withheld { return format!(r#"<p class="sub">Drive contents &amp; cleaners ({}): {SIGN_IN}.</p>"#, rows.len()); }
    let tbl = mktr("", &["Mount", "Class", "Size", "Owner", "Copy", "Cleaner"], rows.iter().take(25), |r| {
        let gb = match r.get("gb") {
            Some(Value::Number(n)) => format!("{n} GB"),
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => "—".into(),
        };
        let st = sv(r, "status");
        let cleaner = if st.is_empty() { esc(sv(r, "cleaner")) } else { format!("{} {}", pill(if st == "KEPT" || st == "OK" { "ok" } else { "warn" }, st), esc(sv(r, "cleaner"))) };
        vec![code_path(sv(r, "mount")), esc(sv(r, "class")), esc(&gb), esc(sv(r, "owner")), esc(sv(r, "copy")), cleaner]
    });
    format!(r#"<details><summary>Drive contents &amp; cleaners ({})</summary>{tbl}</details>"#, rows.len())
}

fn cloud_drives_html(d: &Value) -> String {
    let rows = av(d, "cloud_drives");
    if rows.is_empty() { return String::new(); }
    let tb = |k: &str, r: &Value| r.get(k).and_then(Value::as_f64).map_or_else(|| "not read".into(), |b| format!("{:.2} TB", b / 1e12));
    let tbl = mktr("", &["Remote", "Used", "Free", "Total", "Read"], rows.iter(), |r| vec![code(sv(r, "remote")), esc(&tb("used", r)), esc(&tb("free", r)), esc(&tb("total", r)), when(sv(r, "read"))]);
    format!(r#"<details class="quiet"><summary>Cloud drives ({})</summary>{tbl}</details>"#, rows.len())
}

fn network_links_html(d: &Value, withheld: bool) -> String {
    let rows = av(d, "links");
    if rows.is_empty() { return String::new(); }
    let tbl = mktr("", &["From", "To", "Speed", "Role", "Measured"], rows.iter(), |r| {
        let role = if withheld { SIGN_IN } else { sv(r, "link_role") };
        let meas = if withheld { "—" } else { sv(r, "measured") };
        vec![code(sv(r, "a")), code(sv(r, "b")), esc(sv(r, "speed")), esc(role), esc(meas)]
    });
    format!(r#"<details class="quiet"><summary>Network links ({})</summary>{tbl}</details>"#, rows.len())
}

fn local_models_html(d: &Value) -> String {
    let serving = match d.get("local_serving").and_then(|v| v.get("hosts")).and_then(Value::as_array) {
        Some(hosts) if !hosts.is_empty() => {
            let gpu_n: usize = hosts.iter().map(|h| av(h, "gpu_cards").len()).sum();
            let wl_n: usize = hosts.iter().map(|h| av(h, "workloads").len()).sum();
            let rows: String = hosts.iter().map(|h| {
                let gpus = av(h, "gpu_cards");
                let wls = av(h, "workloads");
                let cards = gpus.iter().map(|c| {
                    let used = c.get("mem_used_mb").and_then(Value::as_f64).map_or_else(|| "?".into(), |m| format!("{:.1}", m / 1024.0));
                    let tot = c.get("mem_total_mb").and_then(Value::as_f64).map_or_else(|| "?".into(), |m| format!("{:.1}", m / 1024.0));
                    format!(r#"<p class="sub"><b>{}</b> ({used}/{tot} GB, {})</p>"#, esc(sv(c, "name")), esc(&card_text(c)))
                }).collect::<String>();
                let wls_html = if wls.is_empty() {
                    String::new()
                } else {
                    let list = wls.iter().map(|w| format!("<code>{}</code> {}", esc(sv(w, "name")), esc(sv(w, "status")))).collect::<Vec<_>>().join(", ");
                    format!(r#"<p class="sub">Serving: {list}</p>"#)
                };
                format!(
                    r#"<details><summary><code>{}</code> <small>{} GPU{}, {} serving</small></summary>{cards}{wls_html}</details>"#,
                    esc(sv(h, "host")),
                    gpus.len(),
                    if gpus.len() == 1 { "" } else { "s" },
                    wls.len(),
                )
            }).collect();
            format!(
                r#"<details><summary>Local serving &amp; GPUs <small>{} {}, {gpu_n} GPU{}, {wl_n} serving</small></summary>{rows}</details>"#,
                hosts.len(),
                if hosts.len() == 1 { "box" } else { "boxes" },
                if gpu_n == 1 { "" } else { "s" },
            )
        }
        _ => r#"<details class="quiet"><summary>Local serving &amp; GPUs <small>not read</small></summary><p class="sub">Local serving: not read.</p></details>"#.to_owned(),
    };
    let speed = match d.get("local_speed").and_then(Value::as_array) {
        Some(rows) if !rows.is_empty() => {
            let now = fleetd_infra::time::now_epoch();
            let tbl = mktr("", &["Model", "Prefill (tok/s)", "Decode (tok/s)", "Measured"], rows.iter(), |r| {
                let pf = r.get("prefill").and_then(Value::as_f64).map_or_else(|| "not read".into(), |v| format!("{v:.1}"));
                let dc = r.get("decode").and_then(Value::as_f64).map_or_else(|| "not read".into(), |v| format!("{v:.1}"));
                let at = r.get("at").and_then(Value::as_f64).map_or_else(|| "not read".into(), |t| {
                    let age = (now - t).max(0.0);
                    let words = fleetd_infra::time::age_hm(age);
                    if age > 86_400.0 { format!("{words} ago (stale)") } else { format!("{words} ago") }
                });
                vec![code(sv(r, "model")), esc(&pf), esc(&dc), esc(&at)]
            });
            format!(
                r#"<details><summary>Local speed <small>{} {}</small></summary>{tbl}</details>"#,
                rows.len(),
                if rows.len() == 1 { "model" } else { "models" }
            )
        }
        _ => r#"<details class="quiet"><summary>Local speed <small>not read</small></summary><p class="sub">Local speed: not read.</p></details>"#.to_owned(),
    };
    format!("{serving}{speed}")
}
