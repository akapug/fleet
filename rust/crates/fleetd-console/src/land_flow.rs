//! Counted from the landing log ([`crate::engine_lands::read`], which resumes at its cursor) and the release record
//! (the running version, and [`fleetd_infra::release_flips`] for when versions started). Each project is cut by
//! itself; a page of several projects adds the cuts.

use crate::engine_lands::{self, Project};
use fleetd_infra::filecache::FileStamp;
use fleetd_land::{lands::Land, off};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};

const DAY_MS: u64 = 86_400_000;
const HOUR_MS: u64 = 3_600_000;
const DAILY_DAYS: usize = 14;
const WAITS_ALL_CAP: usize = 50;
const BACK_RECENT_CAP: usize = 15;
/// How many of a line's changes a press lists.
const NEWEST: usize = 5;

fn percentile(sorted: &[u64], pct: usize) -> Option<u64> {
    if sorted.is_empty() { return None; }
    let idx = ((sorted.len() - 1) * pct) / 100;
    Some(sorted[idx])
}

fn utc_day(ms: u64) -> String {
    let days = (ms / DAY_MS) as i64;
    let (y, m, d) = fleetd_infra::time::civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn wait_s(l: &Land) -> Option<u64> {
    let (_, asked_ms) = l.asked.as_ref()?;
    (l.at_ms >= *asked_ms).then(|| (l.at_ms - *asked_ms) / 1000)
}

pub(crate) fn fmt_wait(s: u64) -> String {
    if s < 60 { return format!("{s}s"); }
    if s < 3600 {
        let (m, rem) = (s / 60, s % 60);
        return if rem == 0 { format!("{m}m") } else { format!("{m}m{rem}s") };
    }
    let (h, m) = (s / 3600, (s % 3600) / 60);
    if m == 0 { format!("{h}h") } else { format!("{h}h{m}m") }
}

/// The switches the page speaks of: the number's name in [`off::NUMBERS`], the line it belongs to, and what it does in plain words.
const SWITCHES: [(&str, &str, &str); 5] = [
    ("door.together", "checked", "Changes that wait are checked together, one type check for all of them"),
    ("door.checks_at_once", "checked", "Only so many type checks run at once, and the rest take their turn"),
    ("rooms.idle_ms", "checked", "A check room with nothing to do is closed, to free its machine"),
    ("behind.apart_ms", "tests", "Full test rounds on main are kept some time apart"),
    ("behind.whole_ms", "tests", "A passed test is left alone for a while when its own code did not change"),
];

/// Which of [`SWITCHES`] one project has on: its settings file, read once per stamp. None: it has no file.
fn switches(global: &Path, project: &str) -> Option<Vec<&'static str>> {
    type Held = BTreeMap<std::path::PathBuf, (FileStamp, Vec<&'static str>)>;
    static HELD: OnceLock<Mutex<Held>> = OnceLock::new();
    let path = global.join(fleetd_land::lands::FOLDER).join(format!("{project}.json"));
    let stamp = FileStamp::of_file(&path)?;
    let mut held = HELD.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, on)) = held.get(&path).filter(|(s, _)| *s == stamp) {
        return Some(on.clone());
    }
    let doc: Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&path).ok()?).ok()?; // fail-open-allow: an unread file shows no switch, never "off"
    let off = off::off_numbers(&doc);
    let on: Vec<&'static str> = SWITCHES.iter().map(|s| s.0).filter(|name| off.iter().all(|n| n.name != *name)).collect();
    held.insert(path, (stamp, on.clone()));
    Some(on)
}

/// One line's changes of one project, each with the time it counts from: how many, how long the oldest has stood, and
/// the newest few with their titles.
fn line(global: &Path, project: &str, now_ms: u64, mut rows: Vec<(u64, &str, &str)>) -> Value {
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    let age = |at: u64| now_ms.saturating_sub(at) / 1000;
    let newest = &rows[..rows.len().min(NEWEST)];
    let shas: Vec<&str> = newest.iter().map(|r| r.2).collect();
    let titles = match crate::veto::project_repo(global, project) {
        Some(repo) => crate::estate_readers::titles(&repo, &shas),
        None => vec![None; shas.len()],
    };
    json!({
        "n": rows.len(),
        "oldest_s": rows.last().map(|r| age(r.0)),
        "newest": newest.iter().zip(titles).map(|(r, title)| json!({"age_s": age(r.0), "lane": r.1, "title": title})).collect::<Vec<_>>(),
    })
}

/// A landing as a row of a line, counting from `at`.
fn row(l: &Land, at: u64) -> (u64, &str, &str) {
    (at, l.branch.as_str(), l.commit.as_str())
}

/// The changes of `landed` that were not taken out again, each counting from when it got there.
fn still_on_main(landed: &[std::sync::Arc<Land>]) -> Vec<(u64, &str, &str)> {
    landed.iter().filter(|l| l.out.is_none()).map(|l| row(l, l.at_ms)).collect()
}

/// One project's cut of the way.
fn cut(global: &Path, project: &Project, now_ms: u64) -> Value {
    let name = project.name.as_str();
    let landed = &project.said.landed;
    let line = |rows| line(global, name, now_ms, rows);
    let day = now_ms.saturating_sub(DAY_MS);
    let hour = now_ms.saturating_sub(HOUR_MS);
    let age = |at: u64| now_ms.saturating_sub(at) / 1000;

    // Full waiting queue (oldest first, capped for weight budget) for /landed's folded Queue table.
    let mut waits_sorted: Vec<(&str, &str, u64)> = project.said.waits.iter().map(|(b, t, at)| (b.as_str(), t.as_str(), *at)).collect();
    waits_sorted.sort_by_key(|r| r.2);
    waits_sorted.truncate(WAITS_ALL_CAP);
    let wait_shas: Vec<&str> = waits_sorted.iter().map(|r| r.1).collect();
    let wait_titles = match crate::veto::project_repo(global, name) {
        Some(repo) => crate::estate_readers::titles(&repo, &wait_shas),
        None => vec![None; wait_shas.len()],
    };
    let waits_all: Vec<Value> = waits_sorted.iter().zip(wait_titles).map(|((b, _, at), title)| json!({"age_s": age(*at), "lane": b, "title": title})).collect();

    // 1h/24h outcomes & wait-to-land latency (asked -> landed).
    let landed_1h = landed.iter().filter(|l| l.at_ms >= hour).count();
    let landed_24h = landed.iter().filter(|l| l.at_ms >= day).count();
    let out_24h = landed.iter().filter(|l| l.out.is_some() && l.out_at_ms >= day).count();
    let back_24h = project.said.back.iter().filter(|b| b.at_ms >= day).count();
    let mut waits_24h: Vec<u64> = landed.iter().filter(|l| l.at_ms >= day).filter_map(|l| wait_s(l)).collect();
    waits_24h.sort_unstable();

    // 14-day UTC daily landing rate, taken-out, sent-back, and wait p50/p90 (replaces land-next.html & engines.html).
    let today_day = (now_ms / DAY_MS) as i64;
    let first_day = today_day - (DAILY_DAYS as i64 - 1);
    let mut by_day: BTreeMap<String, (u64, u64, u64, Vec<u64>)> = (first_day..=today_day)
        .map(|d| {
            let (y, m, dd) = fleetd_infra::time::civil_from_days(d);
            (format!("{y:04}-{m:02}-{dd:02}"), (0, 0, 0, Vec::new()))
        })
        .collect();
    let min_ms = u64::try_from(first_day).unwrap_or(0).saturating_mul(DAY_MS);
    for l in landed.iter().filter(|l| l.at_ms >= min_ms) {
        if let Some(slot) = by_day.get_mut(&utc_day(l.at_ms)) {
            slot.0 += 1;
            if let Some(w) = wait_s(l) { slot.3.push(w); }
        }
        if l.out.is_some() && l.out_at_ms >= min_ms {
            if let Some(slot) = by_day.get_mut(&utc_day(l.out_at_ms)) { slot.1 += 1; }
        }
    }
    for b in project.said.back.iter().filter(|b| b.at_ms >= min_ms) {
        if let Some(slot) = by_day.get_mut(&utc_day(b.at_ms)) { slot.2 += 1; }
    }
    let daily: Vec<Value> = by_day.into_iter().map(|(d, (landed_n, out_n, back_n, mut ws))| {
        ws.sort_unstable();
        json!({"day": d, "landed": landed_n, "taken_out": out_n, "sent_back": back_n, "wait_p50_s": percentile(&ws, 50), "wait_p90_s": percentile(&ws, 90)})
    }).collect();

    // Recent sent-back verdicts (newest first).
    let back_recent: Vec<Value> = project.said.back.iter().rev().take(BACK_RECENT_CAP)
        .map(|b| json!({"age_s": age(b.at_ms), "lane": b.branch, "author": b.author})).collect();

    let mut cut = json!({
        "project": name,
        "switches": switches(global, name),
        "checked": line(project.said.waits.iter().map(|(branch, tip, at)| (*at, branch.as_str(), tip.as_str())).collect()),
        "out": line(landed.iter().filter(|l| l.out.is_some() && l.out_at_ms >= day).map(|l| row(l, l.out_at_ms)).collect()),
        "unread": line(landed.iter().filter(|l| l.out.is_none() && l.at_ms >= day && l.clean_read_at_ms.is_none()).map(|l| row(l, l.at_ms)).collect()),
        "waits_all": waits_all,
        "stats": {
            "landed_1h": landed_1h, "landed_24h": landed_24h, "out_24h": out_24h, "back_24h": back_24h,
            "wait_p50_24h_s": percentile(&waits_24h, 50), "wait_p90_24h_s": percentile(&waits_24h, 90),
        },
        "daily": daily,
        "back_recent": back_recent,
    });
    let Some(live) = crate::veto::read_live_release(global, name) else { return cut };
    let place = |sha: &str| landed.iter().rposition(|l| l.commit.as_str().starts_with(sha) || sha.starts_with(l.commit.as_str()));
    let Some(now_at) = place(&live.commit) else {
        cut["main_why"] = json!("the running version is not among the changes on record");
        cut["live_why"] = cut["main_why"].clone();
        return cut;
    };
    // The follower's record of the versions that started here; it stands beside the folder the running one lies in.
    let estate = crate::console_follow::live_release_dir(&global.join("artifacts/fleet")).and_then(|dir| Some(dir.parent()?.parent()?.to_owned()));
    let flips = match estate.map(|estate| fleetd_infra::release_flips::read(&estate.join(fleetd_infra::release_flips::STATE))) {
        Some(Ok(flips)) => flips,
        // No record of the versions: the Live line says so in words.
        _ => Vec::new(),
    };
    let same = |a: &str| a.starts_with(&live.commit) || live.commit.starts_with(a);
    cut["since"] = json!(flips.iter().rev().find(|f| same(&f.commit)).map(|f| f.at as i64).or(live.flipped_at_s));
    cut["main"] = line(still_on_main(&landed[now_at + 1..]));
    // What came with it: after the newest earlier version that the log holds, up to the running one.
    match flips.iter().rev().filter(|f| !same(&f.commit)).find_map(|f| place(&f.commit).filter(|at| *at < now_at)) {
        Some(before) => cut["live"] = line(still_on_main(&landed[before + 1..=now_at])),
        None => cut["live_why"] = json!("there is no record of the version before this one"),
    }
    cut
}

/// The way of every project that has a landing log, as the page holds it. A log that does not read answers with its
/// words and no number.
pub(crate) fn read(global: &Path, now_s: i64) -> Value {
    let now_ms = u64::try_from(now_s).unwrap_or(0) * 1000;
    match engine_lands::read(global) {
        Ok(projects) => json!({"projects": projects.iter().map(|p| cut(global, p, now_ms)).collect::<Vec<_>>()}),
        Err((_, why)) => json!({"why": why}),
    }
}

/// One line over the chosen projects: their counts added, the longest wait, and the newest of all of them.
#[derive(Default)]
struct Sum<'a> {
    of: usize,
    n: u64,
    oldest_s: Option<u64>,
    newest: Vec<&'a Value>,
}

fn sum<'a>(cuts: &[&'a Value], key: &str) -> Sum<'a> {
    let mut sum = Sum::default();
    for line in cuts.iter().filter_map(|c| c.get(key).filter(|l| !l.is_null())) {
        sum.of += 1;
        sum.n += line["n"].as_u64().unwrap_or(0);
        sum.oldest_s = sum.oldest_s.max(line["oldest_s"].as_u64());
        sum.newest.extend(line["newest"].as_array().into_iter().flatten());
    }
    sum.newest.sort_by_key(|r| r["age_s"].as_u64());
    sum.newest.truncate(NEWEST);
    sum
}

fn ago(seconds: u64) -> String {
    crate::render::ago_words(seconds)
}

/// The newest changes of one line. A visitor who is not signed in sees their ages, no titles and no lane names.
fn listed(sum: &Sum<'_>, withheld: bool) -> String {
    let mut out = String::new();
    for r in &sum.newest {
        let title = r["title"].as_str().or_else(|| r["lane"].as_str()).filter(|_| !withheld).unwrap_or("a change");
        let _ = write!(out, r#"<li>{} <span class="pill">{}</span></li>"#, crate::render::esc(title), ago(r["age_s"].as_u64().unwrap_or(0)));
    }
    let more = sum.n.saturating_sub(sum.newest.len() as u64);
    if more > 0 {
        let _ = write!(out, "<li>and {more} more</li>");
    }
    if out.is_empty() { r#"<p class="sub">No change.</p>"#.to_owned() } else { format!(r#"<ul class="lines">{out}</ul>"#) }
}

/// What is switched on in the way at one line, over the projects that have a settings file.
fn switched(cuts: &[&Value], place: &str) -> String {
    let files: Vec<&Vec<Value>> = cuts.iter().filter_map(|c| c["switches"].as_array()).collect();
    let mut out = String::new();
    for (name, _, words) in SWITCHES.iter().filter(|s| s.1 == place && !files.is_empty()) {
        let on = files.iter().filter(|f| f.iter().any(|v| v == name)).count();
        let state = match on {
            0 => "off".to_owned(),
            _ if on == files.len() => "on".to_owned(),
            _ => format!("on in {on} of {} projects", files.len()),
        };
        let _ = write!(out, r#"<li title="{name}">{words}: <b>{state}</b></li>"#);
    }
    if out.is_empty() { out } else { format!(r#"<ul class="lines">{out}</ul>"#) }
}

/// Green or red now over the chosen projects, from the reading of `fleet q main` that the page holds, and which are red.
fn tests_behind(facts: &Map<String, Value>, names: &BTreeSet<&str>) -> (&'static str, String) {
    let every = facts.get("land_readings").and_then(Value::as_array).into_iter().flatten().find_map(|r| r["main"]["every"].as_array());
    let mine: Vec<&Value> = every.into_iter().flatten().filter(|m| names.is_empty() || m["project"].as_str().is_some_and(|p| names.contains(p))).collect();
    let red: String = mine
        .iter()
        .filter(|m| m["state"] == "red")
        .map(|m| format!("<li>{}: red</li>", crate::render::esc(m["project"].as_str().unwrap_or("a project"))))
        .collect();
    let any_stale = mine.iter().any(|m| m["stale"] == true);
    let said = if !red.is_empty() {
        if any_stale { "red (before last start)" } else { "red now" }
    } else if !mine.is_empty() && !any_stale && mine.iter().all(|m| m["state"] == "green") {
        "green now"
    } else {
        "not known"
    };
    (said, if red.is_empty() { red } else { format!(r#"<ul class="lines">{red}</ul>"#) })
}

fn item(key: &str, name: &str, count: &str, beside: &str, open: &str) -> String {
    format!(r#"<details class="way-item" data-way="{key}"><summary><span>{name}</span> <b>{count}</b> <small class="lbl">{beside}</small></summary>{open}</details>"#)
}

/// The top of Landed: three places left to right and three facts of the last day, one line each, for the chosen
/// project (`sel`, empty for every one). A press opens a line's newest changes and what is switched on there.
pub(crate) fn draw_facts(facts: &Map<String, Value>, rows: &[Value], sel: &str, withheld: bool) -> String {
    let Some(flow) = facts.get("flow") else {
        return r#"<p class="notice warn">Where a change is on its way: not read, and no reason was given.</p>"#.to_owned();
    };
    // The page names a project by its folder, the landing log by its own name; a listed row holds both.
    let mut names: BTreeSet<&str> = rows
        .iter()
        .filter(|r| !sel.is_empty() && (r["project"] == sel || r["repo"] == sel))
        .filter_map(|r| r["land_project"].as_str())
        .collect();
    if !sel.is_empty() {
        names.insert(sel);
    }
    let cuts: Vec<&Value> = flow["projects"].as_array().into_iter().flatten().filter(|c| names.is_empty() || c["project"].as_str().is_some_and(|p| names.contains(p))).collect();
    let unread = flow["why"].as_str();
    let now = fleetd_infra::time::now_epoch();
    let mut out = Vec::new();
    for (key, name) in [("checked", "Being checked"), ("main", "On main, not live yet"), ("live", "Live"), ("out", "Taken out again"), ("unread", "Not yet checked by a different AI model")] {
        let sum = sum(&cuts, key);
        let why = unread.map(str::to_owned).or_else(|| cuts.is_empty().then(|| "there is no landing log of this project".to_owned())).or_else(|| {
            let said = cuts.iter().find_map(|c| c[format!("{key}_why")].as_str());
            (sum.of == 0).then(|| said.unwrap_or("no running version is recorded here").to_owned())
        });
        let beside = match key {
            _ if why.is_some() => "not counted".to_owned(),
            "checked" | "main" => sum.oldest_s.filter(|_| sum.n > 0).map_or_else(String::new, |s| format!("oldest {}", ago(s))),
            "live" => cuts.iter().find_map(|c| c["since"].as_i64()).map_or_else(String::new, |at| format!("went live {}", crate::look_feed::stamp(at as f64, now, &fleetd_infra::time::Zone::local()))),
            _ => "last 24 h".to_owned(),
        };
        let mut open = match &why {
            Some(why) => format!(r#"<p class="sub">Not counted: {}.</p>"#, crate::render::esc(why)),
            None => listed(&sum, withheld),
        };
        // Some of the chosen projects add nothing to a place: it says how many.
        let silent = cuts.len().saturating_sub(sum.of);
        if why.is_none() && silent > 0 {
            let _ = write!(open, r#"<p class="sub">{silent} of {} projects record no version here and are not in this number.</p>"#, cuts.len());
        }
        open.push_str(&switched(&cuts, key));
        let count = if why.is_some() { "&mdash;".to_owned() } else { sum.n.to_string() };
        out.push(item(key, name, &count, &beside, &open));
    }
    let (said, red) = tests_behind(facts, &names);
    out.push(item("tests", "Tests behind main", said, "", &format!("{red}{}", switched(&cuts, "tests"))));
    let arrow = r#"<span class="way-arrow" aria-hidden="true">&rarr;</span>"#;
    let extra = draw_live_history(&cuts, withheld);
    format!(r#"<div class="way">{}<div class="way-facts">{}</div></div>{extra}"#, out[..3].join(arrow), out[3..].concat())
}

/// Live landing rate, wait p50/p90, full waiting queue, 14-day bar chart + table, and recent sent-back verdicts
/// (replaces retired land-next.html & engines.html from the live engine log).
fn draw_live_history(cuts: &[&Value], withheld: bool) -> String {
    if cuts.is_empty() { return String::new(); }
    let (mut l1h, mut l24h, mut out24, mut back24) = (0u64, 0u64, 0u64, 0u64);
    let (mut p50s, mut p90s) = (Vec::new(), Vec::new());
    let mut waits: Vec<(u64, &str, &str, Option<&str>)> = Vec::new();
    let mut backs: Vec<(u64, &str, &str, &str)> = Vec::new();
    let mut daily: BTreeMap<String, (u64, u64, u64, Option<u64>, Option<u64>)> = BTreeMap::new();

    for c in cuts {
        let proj = c["project"].as_str().unwrap_or("");
        let st = &c["stats"];
        l1h += st["landed_1h"].as_u64().unwrap_or(0);
        l24h += st["landed_24h"].as_u64().unwrap_or(0);
        out24 += st["out_24h"].as_u64().unwrap_or(0);
        back24 += st["back_24h"].as_u64().unwrap_or(0);
        if let Some(v) = st["wait_p50_24h_s"].as_u64() { p50s.push(v); }
        if let Some(v) = st["wait_p90_24h_s"].as_u64() { p90s.push(v); }
        for w in c["waits_all"].as_array().into_iter().flatten() {
            waits.push((w["age_s"].as_u64().unwrap_or(0), proj, w["lane"].as_str().unwrap_or(""), w["title"].as_str()));
        }
        for b in c["back_recent"].as_array().into_iter().flatten() {
            backs.push((b["age_s"].as_u64().unwrap_or(0), proj, b["lane"].as_str().unwrap_or(""), b["author"].as_str().unwrap_or("")));
        }
        for d in c["daily"].as_array().into_iter().flatten() {
            let Some(day) = d["day"].as_str() else { continue };
            let slot = daily.entry(day.to_owned()).or_default();
            slot.0 += d["landed"].as_u64().unwrap_or(0);
            slot.1 += d["taken_out"].as_u64().unwrap_or(0);
            slot.2 += d["sent_back"].as_u64().unwrap_or(0);
            if let Some(v) = d["wait_p50_s"].as_u64() { slot.3 = Some(slot.3.map_or(v, |prev| prev.max(v))); }
            if let Some(v) = d["wait_p90_s"].as_u64() { slot.4 = Some(slot.4.map_or(v, |prev| prev.max(v))); }
        }
    }
    p50s.sort_unstable();
    p90s.sort_unstable();
    let wait_txt = match (percentile(&p50s, 50), percentile(&p90s, 50)) {
        (Some(p50), Some(p90)) => format!("24 h wait p50 {} / p90 {}", fmt_wait(p50), fmt_wait(p90)),
        (Some(p50), None) => format!("24 h wait p50 {}", fmt_wait(p50)),
        _ => "24 h wait not read".to_owned(),
    };
    let mut html = format!(
        r#"<p class="sub">Last hour: <b>{l1h}</b> landed &middot; Last 24 h: <b>{l24h}</b> landed, <b>{out24}</b> taken out, <b>{back24}</b> sent back &middot; {wait_txt}.</p>"#
    );

    if !waits.is_empty() {
        waits.sort_by(|a, b| b.0.cmp(&a.0));
        let mut rows = String::new();
        for (age_s, proj, lane, title) in waits.iter().take(WAITS_ALL_CAP) {
            let shown = if withheld { "a change" } else { title.filter(|t| !t.is_empty()).unwrap_or(lane) };
            let branch = if withheld { "sign in to see" } else { lane };
            let _ = write!(
                rows,
                "<tr><td>{}</td><td>{}</td><td><code>{}</code></td><td>{}</td></tr>",
                ago(*age_s), crate::render::esc(proj), crate::render::esc(branch), crate::render::esc(shown)
            );
        }
        let _ = write!(
            html,
            r#"<details class="quiet"><summary>Waiting queue ({})</summary><div class="scroll"><table class="cols"><thead><tr><th>Waiting</th><th>Project</th><th>Branch</th><th>Change</th></tr></thead><tbody>{rows}</tbody></table></div></details>"#,
            waits.len()
        );
    }

    if daily.values().any(|v| v.0 > 0 || v.1 > 0 || v.2 > 0) {
        let max_l = daily.values().map(|v| v.0).max().unwrap_or(1).max(1);
        let mut bars = String::new();
        let mut rows = String::new();
        for (i, (day, (l, o, b, p50, p90))) in daily.iter().enumerate() {
            let x = 6 + i * 28;
            let h = ((*l as f64 / max_l as f64) * 56.0).round() as usize;
            let y = 62usize.saturating_sub(h);
            let _ = write!(bars, r#"<rect x="{x}" y="{y}" width="20" height="{h}" style="fill:var(--accent)"><title>{day}: {l} landed</title></rect>"#);
            if *o > 0 {
                let oh = ((*o as f64 / max_l as f64) * 56.0).ceil().min(h as f64) as usize;
                let _ = write!(bars, r#"<rect x="{x}" y="{}" width="20" height="{oh}" style="fill:var(--bad)"/>"#, 62usize.saturating_sub(oh));
            }
            let p50_s = p50.map_or_else(|| "&mdash;".to_owned(), fmt_wait);
            let p90_s = p90.map_or_else(|| "&mdash;".to_owned(), fmt_wait);
            let _ = write!(rows, "<tr><td><code>{day}</code></td><td><b>{l}</b></td><td>{o}</td><td>{b}</td><td>{p50_s}</td><td>{p90_s}</td></tr>");
        }
        let w = (12 + daily.len() * 28).max(280);
        let _ = write!(
            html,
            r#"<details class="quiet"><summary>14-day landing rate &amp; wait</summary><svg viewBox="0 0 {w} 68" width="100%" height="68" preserveAspectRatio="none" role="img" aria-label="14-day landings per day">{bars}</svg><div class="scroll"><table class="cols"><thead><tr><th>Day (UTC)</th><th>Landed</th><th>Taken out</th><th>Sent back</th><th>Wait p50</th><th>Wait p90</th></tr></thead><tbody>{rows}</tbody></table></div></details>"#
        );
    }

    if !backs.is_empty() {
        backs.sort_by_key(|b| b.0);
        let mut rows = String::new();
        for (age_s, proj, lane, author) in backs.iter().take(BACK_RECENT_CAP) {
            let branch = if withheld { "sign in to see" } else { lane };
            let by = if withheld { "&mdash;".to_owned() } else { crate::render::esc(author) };
            let _ = write!(rows, "<tr><td>{}</td><td>{}</td><td><code>{}</code></td><td>{by}</td></tr>", ago(*age_s), crate::render::esc(proj), crate::render::esc(branch));
        }
        let _ = write!(
            html,
            r#"<details class="quiet"><summary>Recent sent-back changes ({})</summary><div class="scroll"><table class="cols"><thead><tr><th>When</th><th>Project</th><th>Branch</th><th>By</th></tr></thead><tbody>{rows}</tbody></table></div></details>"#,
            backs.len().min(BACK_RECENT_CAP)
        );
    }
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A home of made-up rows: the log of one project, and the release record of the version that runs.
    struct Home(std::path::PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn now_s() -> i64 {
        i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("a clock").as_secs()).expect("seconds")
    }

    fn oid(c: char) -> String {
        c.to_string().repeat(40)
    }

    impl Home {
        fn new(tag: &str) -> Home {
            let dir = std::env::temp_dir().join(format!("land-flow-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("land")).unwrap();
            Home(dir)
        }

        fn put(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            // Replaced by a rename: the log's follower reads a new file from its start.
            std::fs::write(path.with_extension("new"), text).unwrap();
            std::fs::rename(path.with_extension("new"), path).unwrap();
        }

        /// `sha` runs, as the release record says it, after `before`.
        fn runs(&self, sha: char, before: char) {
            let release = format!("artifacts/fleet/releases/{}", oid(sha));
            self.put(&format!("{release}/artifact-manifest.json"), &json!({"commit": oid(sha)}).to_string());
            let link = self.0.join("artifacts/fleet/front");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(self.0.join(release), link).unwrap();
            let watch = |c: char, at: u64| json!({"sha": oid(c), "armed_at": at});
            self.put("artifacts/fleet/follow-state.json", &json!({"watch_ends": [watch(before, 100)], "watch": watch(sha, 200)}).to_string());
        }
    }

    fn rows(rows: &[Value]) -> String {
        rows.iter().enumerate().map(|(seq, event)| format!("{}\n", json!({"seq": seq + 1, "at_ms": (now_s() - 600) * 1000, "event": event}))).collect()
    }

    fn asked(project: &str, lane: &str, tip: char) -> Value {
        json!({"asked": {"id": format!("{lane}@1"), "project": project, "author": "s", "author_family": "codex",
            "tip": oid(tip), "base": oid('f'), "asked_at_ms": (now_s() - 600) * 1000}})
    }

    fn landed(lane: &str, merge: char) -> Value {
        json!({"landed": {"change": format!("{lane}@1"), "author": "s", "place": {"commit": oid(merge), "tree": oid('f'), "parent": oid('f')},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": (now_s() - 600) * 1000, "waited": []}})
    }

    /// The count of each place for the chosen project, and the lanes its newest rows name.
    fn way(home: &Path, sel: &str) -> (Vec<Option<u64>>, Vec<Vec<String>>) {
        let flow = read(home, now_s());
        let cuts: Vec<&Value> = flow["projects"].as_array().into_iter().flatten().filter(|c| sel.is_empty() || c["project"] == sel).collect();
        ["checked", "main", "live"]
            .iter()
            .map(|key| {
                let s = sum(&cuts, key);
                ((s.of > 0).then_some(s.n), s.newest.iter().map(|r| r["lane"].as_str().unwrap_or("").to_owned()).collect())
            })
            .unzip()
    }

    /// danger: reached-people: a change counted in two places, or in none, and the reader of the page says it is
    /// somewhere it is not. One change is walked from the hand-in to a version behind the running one.
    #[test]
    fn one_change_stands_in_one_place_through_its_whole_life() {
        let home = Home::new("life");
        // `a` ran before anything here; `b` is the change's own landing.
        let before = [asked("fleet", "lane/old", '1'), landed("lane/old", 'a'), asked("fleet", "lane/x", '2')];
        let at = |more: &[Value], runs: char, ran: char| {
            home.put("land/fleet.jsonl", &rows(&[&before[..], more].concat()));
            home.runs(runs, ran);
            let (_, lanes) = way(&home.0, "");
            lanes.iter().map(|l| l.iter().any(|name| name == "lane/x@1")).collect::<Vec<_>>()
        };
        assert_eq!(at(&[], 'a', '9'), [true, false, false], "handed in");
        assert_eq!(at(&[landed("lane/x", 'b')], 'a', '9'), [false, true, false], "on main, no version holds it yet");
        assert_eq!(at(&[landed("lane/x", 'b')], 'b', 'a'), [false, false, true], "the running version brought it");
        let later = [landed("lane/x", 'b'), asked("fleet", "lane/y", '3'), landed("lane/y", 'c')];
        assert_eq!(at(&later, 'c', 'b'), [false, false, false], "live since a version before: on the way no more");
        let gone = json!({"taken_out": {"change": "lane/x@1", "commit": oid('d'), "because": {"word": {"by": "ann", "why": "slow"}}}});
        assert_eq!(at(&[landed("lane/x", 'b'), gone], 'a', '9'), [false, false, false], "taken out");
        assert_eq!(read(&home.0, now_s())["projects"][0]["out"]["n"], 1, "and it is counted as taken out");
        // A log that does not read says so, never 0.
        home.put("land/broken.jsonl", "{not json}\n");
        let broken = read(&home.0, now_s());
        assert!(broken["why"].is_string() && broken["projects"].is_null(), "{broken}");
    }

    /// danger: reached-people: the console shows one merged list for every project, so a version cut from it counts
    /// another project's changes as his own. Each project is cut by itself and the cuts are added.
    #[test]
    fn the_version_and_live_cuts_are_cut_per_project_before_the_projects_are_mixed() {
        let home = Home::new("two");
        // zeta lands the same commit ids as fleet: a cut from a merged list would meet the running one twice.
        let mine = [landed("lane/a", 'a'), landed("lane/b", 'b'), landed("lane/c", 'c')];
        home.put("land/fleet.jsonl", &rows(&mine));
        home.put("land/zeta.jsonl", &rows(&[landed("lane/z1", 'a'), landed("lane/z2", 'b')]));
        home.runs('b', 'a');
        let (counts, lanes) = way(&home.0, "");
        assert_eq!(counts, [Some(0), Some(1), Some(1)], "{lanes:?}");
        assert_eq!(lanes[1..], [vec!["lane/c@1"], vec!["lane/b@1"]]);
        assert_eq!(way(&home.0, "zeta").0, [Some(0), None, None], "a project with no version record has no number, not 0");
    }

    #[test]
    fn tests_behind_never_says_green_now_for_stale_reading() {
        let mut facts = Map::new();
        facts.insert(
            "land_readings".into(),
            json!([{"main": {"every": [{"project": "fleet", "state": "stale_green", "stale": true, "read_age_min": 4}]}}]),
        );
        let (said, _) = tests_behind(&facts, &BTreeSet::new());
        assert_ne!(said, "green now", "stale green must never say green now");
        assert_eq!(said, "not known");

        facts.insert(
            "land_readings".into(),
            json!([{"main": {"every": [{"project": "fleet", "state": "red", "stale": true, "read_age_min": 4}]}}]),
        );
        let (said, red_html) = tests_behind(&facts, &BTreeSet::new());
        assert_eq!(said, "red (before last start)");
        assert!(red_html.contains("fleet: red"), "{red_html}");
    }
}
