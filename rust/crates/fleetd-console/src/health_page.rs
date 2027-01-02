//! WHAT DID NOT READ SAYS SO, WITH ITS WHY. An unread source is never a 0, a "none" or a missing block, and it holds the
//! headline back from "well". A count that covers less than its window because the front restarted says since when.

use crate::backing::PageData;
use crate::{look, look_feed};
use crate::pages_b2::{arr_field, fopt, row_window, sopt, sv, uopt};
use crate::pages_people_trace::{clip, is_down_intent, is_proven_down, is_trouble};
use crate::render::{ago_words, esc, pill};
use crate::signed::{self, Column, SIGN_IN, SIGN_IN_WHY};
use fleetd_infra::time::age_m_dh;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const PATH: &str = "/health";
/// The page's sections: the word in the address and the word on the tab. The menu's table (crate::navplan) draws them.
pub(crate) const TABS: [(&str, &str); 5] = [
    ("now", "Now"),
    ("agents", "Readiness"),
    ("orca", "Orca"),
    ("speed", "Speed"),
    ("release", "Release"),
];
/// Under this uptime the counts say they began at the restart.
const RECENT_START_S: u64 = 1800;
/// Lines of one kind on Now, agent names in one row, and claims on one page, before the rest is a count and a link.
const LINES_MAX: usize = 6;
const NAMES_MAX: usize = 6;
const CLAIMS_PAGE: usize = 25;

/// The page: the tab its address names.
pub fn draw(data: &PageData, query: &Map<String, Value>) -> String {
    let on = look::tab_on(&TABS, query);
    let ops = Ops::of(data);
    let body = match on {
        "agents" => agents(&ops, query),
        "orca" => orca(data, &ops),
        "speed" => speed(data),
        "release" => release(data),
        _ => now(data, &ops),
    };
    format!(
        "{}{}",
        crate::navplan::held_strip("health", on, false),
        look::sheet(on, &body)
    )
}

fn count(n: usize, one: &str, many: &str) -> String { format!("{n} {}", if n == 1 { one } else { many }) }
fn ms(v: Option<f64>) -> String { v.map_or_else(|| "not measured".into(), |ms| if ms.fract() == 0.0 { format!("{ms:.0} ms") } else { format!("{ms:.1} ms") }) }
fn strings<'a>(m: &'a Map<String, Value>, k: &str) -> Vec<&'a str> {
    m.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
}
/// Collapse repeated signed-out live-service lines into one bullet with its count so the list stays aligned with the banner
/// count without repeating the exact same line twice.
fn collapse_hidden(lines: &[String]) -> Vec<String> {
    let hidden = format!("the live service: {SIGN_IN}");
    let n = lines.iter().filter(|l| **l == hidden).count();
    if n <= 1 { return lines.to_vec(); }
    let mut out = Vec::with_capacity(lines.len() - n + 1);
    let mut placed = false;
    for l in lines {
        if *l == hidden {
            if !placed {
                out.push(format!("the live service ({n} checks): {SIGN_IN}"));
                placed = true;
            }
        } else {
            out.push(l.clone());
        }
    }
    out
}

/// The first lines as list items; the rest in a folded detail so nothing is dropped off the page.
fn items(lines: &[String]) -> String {
    let mut out: String = lines.iter().take(LINES_MAX).map(|l| format!("<li>{l}</li>")).collect();
    if lines.len() > LINES_MAX {
        let rest: String = lines[LINES_MAX..].iter().map(|l| format!("<li>{l}</li>")).collect();
        let _ = write!(out, "<li><details><summary>and {} more</summary><ul class=\"lines\">{rest}</ul></details></li>", lines.len() - LINES_MAX);
    }
    out
}
fn unread(what: &str, why: &str) -> String { format!("<p class=\"notice warn\">{} not read: {}</p>", esc(what), esc(why)) }

/// What the agents' own records say, or why they were not read.
struct Ops<'a> { facts: Option<&'a Map<String, Value>>, why: &'a str, hidden: bool }

/// One agent that should be up and is not proven so.
struct Down { seat: String, state: String, reason: String }

struct Readiness { verdict: String, signals: Vec<(String, String, String)>, down: Vec<Down> }

#[derive(Default)]
struct Notary { altered: Vec<String>, unproved: Vec<String>, sound: BTreeSet<String>, why: Option<String> }

struct Claim { what: String, holder: String, left_s: Option<u64> }

/// The agents' records Health judges, laid on the front's reading: what /health and Home's count of it both read.
pub(crate) fn attach_ops(store: &crate::backing::BackingStore, page: &mut PageData, seats: &PageData) {
    if seats.state != "ok" {
        let why = seats.sources.iter().find_map(|s| s.why.as_deref()).unwrap_or("the agents' records did not read and gave no reason");
        page.facts.insert("ops_why".into(), Value::from(why));
        return;
    }
    let mut ops = Map::new();
    for k in ["readiness", "orca", "notary", "claims", "claims_why", "panes", "pane_error"] {
        if let Some(v) = seats.facts.get(k) {
            ops.insert(k.into(), v.clone());
        }
    }
    if let Some(records) = seats.facts.get("records") {
        ops.insert("records".into(), crate::http::project_health_ops_records(records));
    }
    // The seat read carries no claims of its own, so this page said "No live claims." over 79 live leases: it asks the
    // custody book, as every reader of claims does.
    if !["claims", "claims_why"].iter().any(|k| ops.contains_key(*k)) {
        match crate::estate_readers::live_claims(store, crate::cache::now_unix_s()) {
            Ok(claims) => ops.insert("claims".into(), Value::Array(claims)),
            // Never written is none so far, said as that; a book that is there and does not read stays unread.
            Err(why) if why == crate::estate_readers::NO_CLAIMS_BOOK => {
                ops.insert("claims_none_yet".into(), Value::Bool(true));
                ops.insert("claims".into(), Value::Array(Vec::new()))
            }
            Err(why) => ops.insert("claims_why".into(), Value::from(why)),
        };
    }
    // Orca's tile stands only where this box uses Orca, asked as Orca's own passes ask it.
    let absent = ops.get("orca").is_some_and(|o| o["absent"] == true);
    ops.insert("orca_used".into(), Value::Bool(!absent && fleetd_bones::panehost::orca_used(&store.global_dir())));
    page.facts.insert("ops".into(), Value::Object(ops));
}

impl<'a> Ops<'a> {
    fn of(data: &'a PageData) -> Self {
        Ops {
            facts: data.facts.get("ops").and_then(Value::as_object),
            hidden: signed::withheld(data),
            why: data.facts.get("ops_why").and_then(Value::as_str).unwrap_or(if signed::withheld(data) { SIGN_IN_WHY } else { "the agents' records are not bound to this console" }),
        }
    }
    fn get(&self, k: &str) -> &'a Value { self.facts.and_then(|m| m.get(k)).unwrap_or(&Value::Null) }
    fn no_claims_book(&self) -> bool { self.get("claims_none_yet").as_bool() == Some(true) }
    fn records(&self) -> &'a [Value] { self.get("records").as_array().map_or(&[], Vec::as_slice) }

    fn readiness(&self) -> Option<Readiness> {
        self.facts?;
        let state = |r: &Value| match sv(r, "state") { "" => sv(r, "status").to_owned(), s => s.to_owned() };
        let down = |r: &Value| Down { seat: sv(r, "seat").to_owned(), state: state(r), reason: signed::said(self.hidden, r, &["reason"]).unwrap_or("").to_owned() };
        let read = self.get("readiness");
        if read.is_object() {
            let by_seat: BTreeMap<&str, &Value> = self.records().iter().map(|r| (sv(r, "seat"), r)).collect();
            return Some(Readiness {
                verdict: signed::said(self.hidden, read, &["verdict"]).unwrap_or("CAN'T TELL").to_owned(),
                signals: arr_field(read, "signals").iter().map(|s| {
                    (sv(s, "signal").to_owned(), sv(s, "state").to_owned(), signed::said(self.hidden, s, &["said"]).unwrap_or("").to_owned())
                }).collect(),
                down: arr_field(read, "trouble").iter().filter_map(Value::as_str).map(|seat| by_seat.get(seat).map_or_else(
                    || Down { seat: seat.to_owned(), state: String::new(), reason: String::new() }, |r| down(r))).collect(),
            });
        }
        // No readiness check is bound: the records and the pane host alone, and the two signals only the check reads say so.
        let (mut owed, mut working, mut listening, mut put_down, mut trouble) = (0usize, 0usize, 0usize, 0usize, Vec::new());
        for r in self.records() {
            let st = state(r);
            if st.eq_ignore_ascii_case("working") { working += 1; } else if st.eq_ignore_ascii_case("listening") { listening += 1; }
            if st == fleetd_seats::state::NOT_STARTED { continue; }
            if is_down_intent(&st) { put_down += 1; continue; }
            if crate::pages_people_trace::is_left_out(&st) { continue; }
            owed += 1;
            if is_trouble(&st) { trouble.push(down(r)); }
        }
        let pane = match (uopt_of(self.get("panes")), self.get("pane_error").as_str().filter(|s| !s.is_empty())) {
            (Some(n), _) => ("GREEN", format!("the pane host answered: {n} panes listed")),
            (None, why) => ("UNKNOWN", why.unwrap_or(if self.hidden { SIGN_IN } else { "pane host is not bound to this console" }).to_owned()),
        };
        let seats = if trouble.iter().any(|d| is_proven_down(&d.state)) { "RED" } else if trouble.is_empty() { "GREEN" } else { "UNKNOWN" };
        let unbound = "the readiness check is not bound to this console";
        let signals: Vec<(String, String, String)> = [
            ("pane host", pane.0, pane.1),
            ("seats", seats, format!("{} of {owed} owed seats are not proven up", trouble.len())),
            ("listeners", "GREEN", format!("{working} burning, {listening} idle, {put_down} put down on purpose")),
            ("families", "UNKNOWN", unbound.to_owned()),
            ("shared checkout", "UNKNOWN", unbound.to_owned()),
        ].into_iter().map(|(a, b, c)| (a.to_owned(), b.to_owned(), c)).collect();
        let any = |w: &str| signals.iter().any(|s| s.1 == w);
        let verdict = if any("RED") { "NOT READY" } else if any("UNKNOWN") { "CAN'T TELL" } else { "READY" };
        Some(Readiness { verdict: verdict.to_owned(), signals, down: trouble })
    }

    fn notary(&self) -> Notary {
        let mut out = Notary::default();
        if self.facts.is_none() {
            out.why = Some(self.why.to_owned());
            return out;
        }
        let names: BTreeSet<&str> = self.records().iter().map(|r| sv(r, "seat")).collect();
        let held = self.get("notary");
        out.why = sopt(held, "why").map(str::to_owned);
        // A notary that did not read gives its reason and nothing else.
        if self.hidden && held.as_object().is_some_and(Map::is_empty) { out.why = Some(SIGN_IN_WHY.into()); }
        let own = self.records().iter().filter_map(|r| {
            r.get("notary").filter(|n| n.is_object() || n.as_str().is_some_and(|s| !s.is_empty())).map(|n| (sv(r, "seat"), n))
        });
        let shared = arr_field(held, "lines").iter().map(|l| (sv(l, "seat"), l)).filter(|(s, _)| s.is_empty() || names.contains(s));
        for (seat, n) in shared.chain(own) {
            let line = n.as_str().or_else(|| sopt(n, "line")).map_or_else(
                || if self.hidden { format!("{seat}'s signed record: {SIGN_IN}") } else { format!("{seat} notary: {} entries recorded; check: {}", uopt(n, "entries").map_or_else(|| "unknown".into(), |e| e.to_string()), sopt(n, "check").unwrap_or("not stated")) },
                str::to_owned,
            );
            match n.get("rc").and_then(Value::as_i64) {
                Some(0) => { out.sound.insert(if seat.is_empty() { line } else { seat.to_owned() }); }
                Some(1) if !out.altered.contains(&line) => out.altered.push(line),
                Some(1) => {}
                _ if line.is_empty() || out.unproved.contains(&line) => {}
                _ => out.unproved.push(line),
            }
        }
        out
    }

    /// The live claims, and why the book did not read. Both can hold: a record's own claims stand without the book.
    fn claims(&self) -> (Vec<Claim>, Option<&'a str>) {
        let mut out = Vec::new();
        let own = self.records().iter().flat_map(|r| arr_field(r, "claims").iter().map(|c| (sv(r, "seat"), c)));
        for (seat, c) in arr_field_of(self.get("claims")).iter().map(|c| ("", c)).chain(own) {
            let Some(what) = c.as_str().filter(|s| !s.is_empty()).or_else(|| signed::said(self.hidden, c, &["resource", "what"])) else { continue };
            let holder = sopt(c, "holder").or_else(|| sopt(c, "seat")).unwrap_or(seat);
            out.push(Claim { what: what.to_owned(), holder: holder.to_owned(), left_s: c.get("left_s").and_then(uopt_of) });
        }
        out.sort_by(|a, b| a.what.cmp(&b.what).then_with(|| a.holder.cmp(&b.holder)));
        let why = if self.facts.is_none() { Some(self.why) }
            else if let Some(w) = self.get("claims_why").as_str() { Some(w) }
            else if self.get("claims").is_null() { Some(if self.hidden { SIGN_IN_WHY } else { "no claims book is bound to this page" }) }
            else { None };
        (out, why)
    }

    /// (tone, word) of Orca's release, and the releases to update at the desktop when the hub's own window is behind.
    fn orca(&self) -> Option<(&'static str, &'static str)> {
        let o = self.get("orca");
        (o.is_object() && o["absent"] != true).then(|| orca_tone(sv(o, "color")))
    }
    fn orca_ask(&self) -> Option<String> {
        let o = self.get("orca");
        let gui = arr_field(o, "parts").iter().find(|p| sv(p, "role") == "gui" && sv(p, "color") == "red")?;
        Some(format!("Update Orca at the desktop, {} to {}", sopt(gui, "version").unwrap_or("an unread release"), sopt(o, "bar").unwrap_or("the newest")))
    }
}

fn uopt_of(v: &Value) -> Option<u64> { v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64)) }
fn arr_field_of(v: &Value) -> &[Value] { v.as_array().map_or(&[], Vec::as_slice) }
fn part_name(p: &Value) -> String {
    match sv(p, "role") { "gui" => "the window on the computer fleet runs on".to_owned(), "daemon" => "a program that holds agents' windows open".to_owned(), "client" => format!("the window on {}", sopt(p, "host").unwrap_or("another computer")), r => r.to_owned() }
}
fn orca_tone(color: &str) -> (&'static str, &'static str) {
    match color { "green" => ("ok", "CURRENT"), "red" => ("bad", "BEHIND"), _ => ("warn", "CHECK") }
}

// -- Now ------------------------------------------------------------------------------------

struct Tile<'a> { id: &'a str, href: &'a str, lab: &'a str, big: String, sub: String, tone: &'a str }

fn tile(t: &Tile<'_>) -> String {
    let id = if t.id.is_empty() { String::new() } else { format!(" id=\"{}\"", t.id) };
    format!("<a class=\"tile {}\"{id} href=\"{}\"><span class=\"lab\">{}</span><span class=\"big\">{}</span><span class=\"sub\">{}</span></a>", t.tone, esc(t.href), esc(t.lab), esc(&t.big), esc(&t.sub))
}

fn front_why(data: &PageData) -> Option<&str> {
    (data.state == "unknown").then(|| data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("front gauges unavailable"))
}

fn front_status(data: &PageData) -> &str {
    data.facts.get("status").and_then(Value::as_str).unwrap_or(if data.state == "unknown" { "UNKNOWN" } else { &data.state })
}

/// A gauge that has had no sample since the front started: nothing to know yet. One that had a sample and lost it
/// says "has no sample", and stays listed.
/// Hook calls with no sample are a reader that missed them, so those stay listed too.
fn never_sampled(reason: &str, data: &PageData) -> bool {
    let hooked = data.facts.get("gauges").and_then(|g| g.get("hook_calls")).and_then(Value::as_u64).unwrap_or(0) > 0;
    reason.contains(": nothing yet") && !(hooked && reason.contains("hook latency"))
}

/// How many things Health lists as wrong and as not known: the count Home says, made where Health makes its own.
pub(crate) fn counts(data: &PageData) -> (usize, usize) {
    let (wrong, dark) = findings(data, &Ops::of(data));
    (wrong.len(), dark.len())
}

/// The lines under "Wrong" and "Not known".
fn findings(data: &PageData, ops: &Ops<'_>) -> (Vec<String>, Vec<String>) {
    let (front_why, status) = (front_why(data), front_status(data));
    let old = data.facts.get("old_orca_daemons").unwrap_or(&Value::Null);
    let (ready, notary, (_, claims_why)) = (ops.readiness(), ops.notary(), ops.claims());
    let ask = ops.orca_ask();

    let mut wrong = Vec::new();
    // First, as no other tab has them; the readiness signals below are all on theirs.
    let mut dark: Vec<String> = notary.unproved.iter().map(|l| format!("<a href=\"/signing?tab=agents\">{}</a>", esc(&clip(&unproved_words(l), 240)))).collect();
    for line in &notary.altered { wrong.push(format!("{} {}", pill("bad", "ALTERED"), esc(&clip(line, 220)))); }
    if status != "UNKNOWN" {
        for r in strings(&data.facts, "reasons") {
            wrong.push(if r.is_empty() { format!("the live service: {SIGN_IN}") } else if Some(r) == sopt(old, "line") { old_daemons_line(old) } else { reason_line(r) });
        }
    } else if let Some(why) = front_why {
        dark.push(format!("speed and calls: {}", esc(why)));
    } else {
        dark.extend(strings(&data.facts, "reasons").iter().filter(|r| !never_sampled(r, data)).map(|r| if r.is_empty() { format!("the live service: {SIGN_IN}") } else { esc(r.trim_start_matches("UNKNOWN: ")) }));
    }
    if sopt(old, "status") == Some("unread") {
        dark.push(old_daemons_line(old));
    }
    match &ready {
        Some(r) => {
            let said = |s: &(String, String, String)| {
                let line = format!("{}: {}", esc(signal_name(&s.0)), esc(&clip(&signal_words(s), 260)));
                if s.0 == "seats" { format!("<a id=\"readiness\" href=\"{PATH}?tab=agents\">{line}</a>") } else { line }
            };
            wrong.extend(r.signals.iter().filter(|s| s.1 == "RED").map(said));
            if r.verdict == "NOT READY" && !r.signals.iter().any(|s| s.1 == "RED") { wrong.push("the readiness check says fleet is not ready".into()); }
            dark.extend(r.signals.iter().filter(|s| s.1 != "RED" && s.1 != "GREEN").map(said));
            if r.verdict != "READY" && r.verdict != "NOT READY" && r.signals.is_empty() { dark.push("the readiness check could not tell".into()); }
        }
        None => dark.push(format!("agents, Orca, notary and claims: {}", esc(ops.why))),
    }
    if let Some(why) = notary.why.as_deref().filter(|_| ready.is_some()) { dark.push(format!("the notary logs did not read: {}", esc(why))); }
    if let Some(why) = claims_why.filter(|_| ready.is_some()) { dark.push(format!("the claims book did not read: {}", esc(why))); }
    if ask.is_none() {
        for c in arr_field(ops.get("orca"), "parts").iter().filter(|p| sv(p, "role") == "client" && sv(p, "color") == "red") {
            wrong.push(format!("Orca on {} runs {}, which cannot type into the window on the computer fleet runs on: bring both to one release", esc(sopt(c, "host").unwrap_or("a client")), esc(sopt(c, "version").unwrap_or("an unread release"))));
        }
    }

    (wrong, dark)
}

fn now(data: &PageData, ops: &Ops<'_>) -> String {
    let front_why = front_why(data);
    let status = front_status(data);
    let (ready, notary, (claims, claims_why)) = (ops.readiness(), ops.notary(), ops.claims());
    let ask = ops.orca_ask();
    let (wrong, dark) = findings(data, ops);

    let gaps = if dark.is_empty() { String::new() } else { format!(" {} not known.", count(dark.len(), "thing is", "things are")) };
    let (mood, word, says) = if !wrong.is_empty() { (look_feed::Mood::Bad, "Needs attention.", format!("Fleet has {} wrong.{gaps}", count(wrong.len(), "thing", "things"))) }
        else if !dark.is_empty() { (look_feed::Mood::Unsure, "Can't tell.", format!("Nothing that read is wrong, but{gaps}")) }
        else if ask.is_some() { (look_feed::Mood::Unsure, "One thing for you.", "Fleet itself is well.".to_owned()) }
        else { (look_feed::Mood::Good, "Well.", "Fleet is well.".to_owned()) };
    let mut out = look_feed::verdict(mood, &format!("<b>{word}</b> {}", esc(&says)));
    let _ = write!(out, "<p class=\"ask\"><b>For you:</b> {}</p>", match &ask {
        Some(a) => format!("{}{}. Agents never restart it. <a href=\"{PATH}?tab=orca\">What runs what</a>", esc(a), behind_since(ops)),
        None if ready.is_none() => "not known until the agents' records read.".to_owned(),
        None => "nothing on this page.".to_owned(),
    });
    // A line each, also where the words are off: the count above is the count of these.
    for (head, lines) in [("Wrong", &wrong), ("Not known", &dark)] {
        if !lines.is_empty() { let _ = write!(out, "<h2>{head}</h2><ul class=\"lines\">{}</ul>", items(&collapse_hidden(lines))); }
        if head == "Wrong" {
            let tab_fails: Vec<String> = [
                ("host_readings", "speed", "Speed"),
                ("release_readings", "release", "Release"),
            ].into_iter().filter_map(|(key, tab, label)| {
                let n = data.facts.get(key).and_then(Value::as_array)?.iter().filter(|r| r.get("ok").and_then(Value::as_bool) == Some(false)).count();
                (n > 0).then(|| format!("<a href=\"{PATH}?tab={tab}\">{n} on {label}</a>"))
            }).collect();
            if !tab_fails.is_empty() {
                let _ = write!(out, "<p class=\"notice warn\">Other tabs also show failed checks (not in the count above): {}.</p>", tab_fails.join(", "));
            }
        }
    }

    let g = data.facts.get("gauges").unwrap_or(&Value::Null);
    let bars = data.facts.get("bars").unwrap_or(&Value::Null);
    // What a line above says is not said again by a reading.
    let above = |mark: &str| wrong.iter().take(LINES_MAX).chain(dark.iter().take(LINES_MAX)).any(|l| l.contains(mark));
    let mut tiles = String::new();
    let speed_tab = format!("{PATH}?tab=speed");
    let agents_tab = format!("{PATH}?tab=agents");
    let orca_tab = format!("{PATH}?tab=orca");
    if !above("id=\"readiness\"") { tiles.push_str(&tile(&match &ready {
        Some(_) if ops.records().is_empty() => Tile { id: "readiness", href: &agents_tab, lab: "Agents not confirmed running", big: "none yet".into(), sub: "no agent has been added".into(), tone: "" },
        Some(r) => {
            let top = groups(&r.down).into_iter().next().filter(|t| t.reason != SIGN_IN).map_or(String::new(), |t| format!("; {} for one reason", t.who.len()));
            let of = r.signals.iter().find(|s| s.0 == "seats").and_then(|s| s.2.split(" of ").nth(1)?.split(' ').next()?.parse::<u64>().ok());
            Tile { id: "readiness", href: &agents_tab, lab: "Agents not confirmed running", big: r.down.len().to_string(), sub: format!("{}{}", of.map_or_else(|| "of those that should be up".into(), |n| format!("of {n} that should be up")), if r.down.len() > 1 { top } else { String::new() }), tone: if r.down.is_empty() { "" } else { "warn" } }
        }
        None => Tile { id: "readiness", href: &agents_tab, lab: "Agents not confirmed running", big: "not read".into(), sub: clip(ops.why, 90), tone: "warn" },
    })); }
    let holders: BTreeSet<&str> = claims.iter().map(|c| c.holder.as_str()).collect();
    tiles.push_str(&tile(&Tile {
        id: "claims", href: &format!("{PATH}?tab=agents#claims"), lab: "Work reserved by agents",
        big: match claims_why { Some(_) if claims.is_empty() => "not read".into(), None if claims.is_empty() && ops.no_claims_book() => "none yet".into(), _ => claims.len().to_string() },
        sub: claims_why.map_or_else(|| format!("by {}", count(holders.len(), "agent", "agents")), |w| clip(w, 90)),
        tone: if claims_why.is_some() { "warn" } else { "" },
    }));
    // With none behind, the first part that runs another release than the newest is what is to be looked at.
    let newest = sopt(ops.get("orca"), "bar");
    let older = newest.and_then(|b| arr_field(ops.get("orca"), "parts").iter().find_map(|p| sopt(p, "version").filter(|v| *v != b).map(|v| format!("{} runs {v}; the newest is {b}", part_name(p)))));
    let one_older = older.is_some();
    let bar = older.unwrap_or_else(|| newest.map_or_else(|| "the newest release is not known".to_owned(), |b| format!("the newest is {b}")));
    let bar = arr_field(ops.get("orca"), "parts").iter().find(|p| sv(p, "color") == "red").map_or_else(|| bar.clone(), |p| format!("{}: {}", part_name(p), sopt(p, "version").unwrap_or("release not read")));
    if ops.get("orca_used").as_bool() != Some(false) { tiles.push_str(&tile(&match ops.orca() {
        Some((tone, word)) => Tile { id: "orca", href: &orca_tab, lab: "Orca", big: if word == "CHECK" { if one_older { "one is older" } else { "not known" }.into() } else { word.to_lowercase() }, sub: bar, tone: if tone == "ok" { "" } else { "warn" } },
        None => Tile { id: "orca", href: &orca_tab, lab: "Orca", big: if ops.facts.is_some() { "no reading".into() } else { "not read".into() }, sub: clip(if ops.facts.is_some() { NO_ORCA } else { ops.why }, 90), tone: if ops.facts.is_some() { "" } else { "warn" } },
    })); }
    tiles.push_str(&tile(&Tile {
        id: "notary", href: "/signing", lab: "Agents' signed records",
        big: if !notary.altered.is_empty() { format!("{} ALTERED", notary.altered.len()) } else if notary.why.is_some() { "not read".into() } else if notary.sound.is_empty() && notary.unproved.is_empty() { "none kept".into() } else if notary.unproved.is_empty() { format!("{} unchanged", notary.sound.len()) } else { format!("{} of {} checked", notary.sound.len(), notary.sound.len() + notary.unproved.len()) },
        sub: match (&notary.why, notary.unproved.len()) { (Some(w), _) => clip(w, 90), (None, 0) => names(&notary.sound), (None, n) if notary.sound.is_empty() => format!("{n} could not be checked"), (None, n) => format!("{} unchanged; {n} could not be checked", names(&notary.sound)) },
        tone: if !notary.altered.is_empty() || notary.why.is_some() || !notary.unproved.is_empty() { "warn" } else { "" },
    }));
    let notes = strings(&data.facts, "notes");
    let gauge = |lab: &str, p95: &str, n: &str, bar: &str, note: &str, min_samples: usize| {
        let (p, limit, samples) = (fopt(g, p95), fopt(bars, bar), uopt(g, n));
        let sub = if p.is_some() { format!("19 of 20 are faster; limit {}; {}", ms(limit), samples.map_or_else(|| "samples not counted".into(), |n| count(n as usize, "sample", "samples"))) }
            else { notes.iter().find(|s| s.starts_with(note)).map_or_else(|| front_why.unwrap_or(if ops.hidden && !data.facts.contains_key("notes") { SIGN_IN_WHY } else { "nothing yet" }).to_owned(), |s| (*s).to_owned()) };
        let over = match (p, limit) {
            (Some(p), Some(l)) => p > l && samples.is_none_or(|n| n >= min_samples as u64),
            _ => true,
        };
        tile(&Tile { id: "", href: &speed_tab, lab, big: ms(p), sub, tone: if over { "warn" } else { "" } })
    };
    tiles.push_str(&gauge("Agent check speed", "hook_p95_ms", "hook_samples", "hook_p95_ms", "hook latency", crate::health::HOOK_P95_MIN_SAMPLES));
    tiles.push_str(&gauge("Chat page speed", "chat_page_p95_ms", "chat_page_samples", "chat_p95_ms", "chat page latency", 0));
    let lost = uopt(g, "unanswered_calls");
    let up = uopt(g, "uptime_s");
    if !above(NO_ANSWER) { tiles.push_str(&tile(&Tile {
        id: "", href: &speed_tab, lab: "Calls unanswered", big: lost.map_or_else(|| "not read".into(), |n| n.to_string()),
        sub: if up.is_none() && lost.is_none() { "the service's counts were not read".into() }
            else { format!("{}; limit {}", covers(g), uopt(bars, "unanswered_max").map_or_else(|| "not read".into(), |n| n.to_string())) },
        tone: if lost.is_none() || lost > uopt(bars, "unanswered_max") { "warn" } else { "" },
    })); }
    tiles.push_str(&tile(&Tile {
        id: "", href: &speed_tab, lab: "Fleet's service up", big: up.map_or_else(|| "not read".into(), |s| age_m_dh(s as f64)),
        sub: if uopt(g, "total_calls").is_none() && uopt(g, "refused_calls").is_none() { "its calls were not counted".into() }
            else { format!("{} calls, {} refused", num(g, "total_calls"), num(g, "refused_calls")) },
        tone: if up.is_none() { "warn" } else { "" },
    }));
    if let Some(ka) = data.facts.get("chat_key_audit").filter(|v| v.is_object() && sopt(v, "status") != Some("none_yet") && sopt(v, "status") != Some("ok")) {
        let ka_status = sopt(ka, "status").unwrap_or("unread");
        let big = match ka_status {
            "ok" | "degraded" | "stale" => uopt(ka, "missing_recent").map_or_else(|| "not read".into(), |n| n.to_string()),
            "pending" => "not yet run".into(),
            _ => "not read".into(),
        };
        let sub = match ka_status {
            "ok" | "degraded" | "stale" => {
                let checked = uopt(ka, "checked_recent").unwrap_or(0);
                let older = uopt(ka, "missing_older").unwrap_or(0);
                let unread = uopt(ka, "unreadable").unwrap_or(0);
                let age = fopt(ka, "age_s").map(|s| format!("; checked {} ago", age_m_dh(s))).unwrap_or_default();
                let win = fopt(ka, "window_s")
                    .filter(|w| w.is_finite() && *w > 0.0 && (*w - 86_400.0).abs() > 60.0)
                    .map(age_m_dh)
                    .unwrap_or_else(|| "24h".into());
                let hist = if older > 0 { format!("; {older} historical") } else { String::new() };
                let bad = if unread > 0 { format!("; {unread} unreadable") } else { String::new() };
                format!("of {checked} new in {win}{hist}{bad}{age}")
            }
            _ => clip(sopt(ka, "line").unwrap_or("daily keyed-post audit not read"), 90),
        };
        tiles.push_str(&tile(&Tile {
            id: "chat-key-audit",
            href: PATH,
            lab: "Chat posts missing",
            big,
            sub,
            tone: if ka_status == "ok" { "" } else { "warn" },
        }));
    }
    let _ = write!(out, "<h2>Readings <small>what fleet's own service says of itself: {}</small></h2><div class=\"tiles\">{tiles}</div>", readings_pill(data, status));
    out
}

fn readings_pill(data: &PageData, status: &str) -> String {
    let reasons = strings(&data.facts, "reasons");
    if status == "UNKNOWN" && front_why(data).is_none() && !reasons.is_empty() && reasons.iter().all(|r| never_sampled(r, data)) {
        return pill("", "none yet");
    }
    pill(match status { "ok" => "ok", "UNKNOWN" => "warn", _ => "bad" }, status)
}

const NO_ORCA: &str = "nothing read an Orca release: the panes here run in another host, or its sensor is not bound";

fn num(g: &Value, k: &str) -> String { uopt(g, k).map_or_else(|| "not read".into(), |n| n.to_string()) }

/// What a windowed count covers: the window, or less when the front restarted inside it.
fn covers(g: &Value) -> String {
    let (up, window) = (uopt(g, "uptime_s"), fopt(g, "window_s").unwrap_or(0.0));
    match up {
        Some(s) if s < RECENT_START_S => format!("only since the restart {} ago", ago_words(s)),
        Some(s) if window <= 0.0 || (s as f64) < window => format!("since the start {} ago", ago_words(s)),
        Some(_) => format!("in the last {}", ago_words(window as u64)),
        None => "over an unread time".into(),
    }
}

fn names(all: &BTreeSet<String>) -> String {
    let mut out = all.iter().take(NAMES_MAX).cloned().collect::<Vec<_>>().join(", ");
    if all.len() > NAMES_MAX { let _ = write!(out, " and {} more", all.len() - NAMES_MAX); }
    out
}

fn behind_since(ops: &Ops<'_>) -> String {
    let age = fopt(ops.get("orca"), "since").zip(fleetd_infra::time::UtcTimestamp::now()).map(|(at, now)| now.as_unix_f64() - at);
    age.filter(|s| *s >= 0.0).map_or_else(String::new, |s| format!(", waiting {}", age_m_dh(s)))
}

/// Agents on an old Orca daemon, in one short line: the names and the longest wait.
fn old_daemons_line(old: &Value) -> String {
    let who: BTreeSet<String> = arr_field(old, "seats").iter().map(|r| sv(r, "seat").to_owned()).collect();
    let stuck = uopt(old, "drifted_count").unwrap_or(0) as usize;
    let mut bits = Vec::new();
    if !who.is_empty() {
        let longest = arr_field(old, "seats").iter().filter_map(|r| fopt(r, "age_s")).filter(|s| s.is_finite() && *s >= 0.0).fold(None, |m: Option<f64>, s| Some(m.map_or(s, |m| m.max(s))));
        bits.push(format!("{} with windows held by an old Orca{}: {}", count(who.len(), "agent", "agents"), longest.map_or_else(String::new, |s| format!(", up to {}", age_m_dh(s))), names(&who)));
    }
    if stuck > 0 { bits.push(format!("{} cannot hand over its windows", count(stuck, "old Orca", "old Orcas"))); }
    if bits.is_empty() { bits.push(match sopt(old, "line") { Some(line) => line.to_owned(), None if old.get("line").is_none() => format!("which Orca holds each agent's window is not read: {SIGN_IN_WHY}"), None => "an old Orca daemon".to_owned() }); }
    format!("{} <a href=\"{PATH}?tab=orca\">Orca</a>", esc(&bits.join("; ")))
}

// -- Agents ---------------------------------------------------------------------------------

/// Agents down for one state and reason.
struct Group { state: String, reason: String, who: Vec<String> }

/// The reason without the record dump in its tail ("(seen: retired=False; ...)"), so agents down alike count together.
fn groups(down: &[Down]) -> Vec<Group> {
    let mut by: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for d in down {
        let why = d.reason.split(" (seen: ").next().unwrap_or("").trim();
        by.entry((d.state.to_lowercase(), if why.is_empty() { "its record gives no reason".into() } else { why.to_owned() })).or_default().push(d.seat.clone());
    }
    let mut out: Vec<Group> = by.into_iter().map(|((state, reason), who)| Group { state, reason, who }).collect();
    out.sort_by(|a, b| is_proven_down(&b.state).cmp(&is_proven_down(&a.state)).then_with(|| b.who.len().cmp(&a.who.len())));
    out
}

/// What a signal is called on the page.
fn signal_name(key: &str) -> &str {
    match key { "pane host" => "Agent windows", "seats" => "Agents", "listeners" => "Burning or idle", "families" => "Model families", "shared checkout" => "Shared code folder", other => other }
}

/// A signal in words a stranger can read. The check's own words (crate::seats_readiness) stay in ?format=json; words this
/// does not know are shown as they are.
fn signal_words(s: &(String, String, String)) -> String {
    let said = signal_said(s);
    match s.0.as_str() {
        "seats" => said.strip_suffix(" owed seats are not proven up").and_then(|n| n.split_once(" of "))
            .map_or_else(|| said.to_owned(), |(n, of)| format!("{n} of the {of} that should be running are not confirmed running")),
        "families" => family_words(said).unwrap_or_else(|| said.to_owned()),
        "pane host" => said.strip_prefix("the pane host answered: ").and_then(|r| r.strip_suffix(" panes listed")).map_or_else(|| said.to_owned(), |n| format!("the program that holds them answered: {n} open")),
        _ => said.to_owned(),
    }
}

/// "3 clear, 1 walled (a (WHY)), 4 unknown (b (UNKNOWN), ..), 26 down, written 2m ago": how many can work now, which
/// cannot and why, which nobody could tell.
fn family_words(said: &str) -> Option<String> {
    const WHY: [(&str, &str); 8] = [
        (" (UNKNOWN)", ""), ("TURN-STARVED", "its turns get no answer"), ("QUOTA-WALL", "its quota is used up"), ("QUOTA-402", "its quota is used up"),
        ("RATE-LIMITED", "asked to slow down"), ("AUTH-401", "its sign-in is refused"), ("AUTH-UNAVAILABLE", "it cannot sign in"), ("PROXY-COOLDOWN", "resting after errors"),
    ];
    let (mut rest, written) = said.split_once(", written ").unwrap_or((said, ""));
    let mut out = Vec::new();
    while !rest.is_empty() {
        let mut depth = 0i32;
        let end = rest.char_indices().find(|(_, c)| {
            depth += match c { '(' => 1, ')' => -1, _ => 0 };
            *c == ',' && depth == 0
        }).map_or(rest.len(), |(i, _)| i);
        let (count, tail) = rest[..end].trim().split_once(' ')?;
        let count: usize = count.parse().ok()?;
        let (word, listed) = tail.split_once(" (").map_or((tail, ""), |(w, l)| (w, l.strip_suffix(')').unwrap_or(l)));
        let names = WHY.iter().fold(listed.to_owned(), |s, (code, plain)| s.replace(code, plain));
        let names = if names.is_empty() { names } else { format!(": {names}") };
        out.push(match word {
            "clear" => format!("{count} can work now{names}"),
            "walled" => format!("{count} cannot{names}"),
            "unknown" => format!("{count} not known{names}"),
            "down" => format!("{count} have no agent running"),
            _ => return None,
        });
        rest = rest.get(end + 1..).unwrap_or("");
    }
    Some(format!("{}{}", out.join("; "), if written.is_empty() { String::new() } else { format!(" (read {written})") }))
}

/// A signed record nobody could check, in one plain sentence: whose, and why.
fn unproved_words(line: &str) -> String {
    let Some((seat, rest)) = line.split_once(" notary: ") else { return line.to_owned() };
    let why = rest.rsplit_once("UNKNOWN: ").map_or(rest, |(_, w)| w);
    format!("{seat}'s signed record was not checked: {}", look_feed::unchecked(why))
}

/// A reason of the front's own status without the setting that holds its limit.
fn reason_words(r: &str) -> String {
    let Some((head, rest)) = r.split_once(" exceeds ") else { return r.to_owned() };
    let Some((limit, tail)) = rest.split_once('(').and_then(|(_, l)| l.split_once(')')) else { return r.to_owned() };
    let head = match head.split_once(' ') {
        Some(("unanswered", n)) => format!("{NO_ANSWER}: {}", n.trim_start_matches("calls ")),
        _ => head.replacen(" p95 ", ", 1 in 20 takes longer than ", 1),
    };
    format!("{head}, over the limit of {limit}{tail}")
}
/// The reason in one line, and which calls it was behind one press: a long list hid the count it belongs to.
fn reason_line(r: &str) -> String {
    let said = reason_words(r);
    let at = said.find("over the limit of ").and_then(|i| said[i..].find(": ").map(|j| i + j)).filter(|i| said.len() - i > 80);
    let Some(at) = at else { return esc(&clip(&said, 300)) };
    format!("{}<details><summary>Which</summary>{}</details>", esc(&said[..at]), esc(&clip(&said[at + 2..], 600)))
}
const NO_ANSWER: &str = "calls that got no answer";

/// A signal's own words; the seats signal's list of names is the table under it.
fn signal_said(s: &(String, String, String)) -> &str {
    if s.0 == "seats" { s.2.split(" proven up: ").next().map_or(s.2.as_str(), |h| if h.len() < s.2.len() { &s.2[..h.len() + " proven up".len()] } else { h }) } else { &s.2 }
}

fn agents(ops: &Ops<'_>, query: &Map<String, Value>) -> String {
    let mut out = String::new();
    match ops.readiness() {
        None => out.push_str(&format!("<h2 id=\"readiness\">Readiness</h2>{}", unread("Readiness", ops.why))),
        Some(r) => {
            let tone = match r.verdict.as_str() { "READY" => "ok", "NOT READY" => "bad", _ => "warn" };
            let said = Column::of("What each reads", r.signals.iter().map(|s| Some(s.2.as_str())));
            let _ = write!(out, "<h2 id=\"readiness\">Readiness {} <small><a href=\"/seats\">every agent</a></small></h2>{}<table>", pill(tone, &r.verdict), said.line());
            for s in &r.signals {
                let tone = match s.1.as_str() { "GREEN" => "ok", "RED" => "bad", _ => "warn" };
                let cells = vec![format!("<td class=\"key\">{} <b>{}</b></td>", pill(tone, &s.1), esc(signal_name(&s.0))), format!("<td>{}</td>", esc(&clip(&signal_words(s), 600)))];
                let _ = write!(out, "<tr>{}</tr>", said.row(cells, 1).concat());
            }
            out.push_str("</table>");
            if !r.down.is_empty() {
                let all = groups(&r.down);
                let why = Column::of("Why", all.iter().map(|g| Some(g.reason.as_str())));
                let _ = write!(out, "<h2>Not confirmed running <small>{}, by reason</small></h2>{}<table><tr>{}</tr>", r.down.len(), why.line(), why.row(vec!["<th>Agents</th>", "<th>State</th>", "<th>Why</th>", "<th>Who</th>"], 2).concat());
                for g in all {
                    let named = |who: &[String]| esc(&who.iter().map(|w| if g.state.is_empty() || g.state == "unknown" { w.clone() } else { format!("{w} ({})", crate::pages_people_trace::state_shown(&g.state, &serde_json::json!({"reason": g.reason}))) }).collect::<Vec<_>>().join(", "));
                    let who = if g.who.len() <= NAMES_MAX { named(&g.who) } else { format!("<details><summary>{} names</summary>{}</details>", g.who.len(), named(&g.who)) };
                    let cells = vec![
                        format!("<td data-l=\"Agents\" class=\"num\">{}</td>", g.who.len()),
                        format!("<td data-l=\"State\">{}</td>", pill(if is_proven_down(&g.state) { "bad" } else { "warn" }, if g.state.is_empty() { "no record" } else { crate::pages_people_trace::state_shown(&g.state, &serde_json::json!({"reason": g.reason})) })),
                        format!("<td data-l=\"Why\">{}</td>", esc(&clip(&g.reason, 300))),
                        format!("<td data-l=\"Who\">{who}</td>"),
                    ];
                    let _ = write!(out, "<tr>{}</tr>", why.row(cells, 2).concat());
                }
                out.push_str("</table>");
            }
        }
    }
    let (claims, why) = ops.claims();
    let _ = write!(out, "<h2 id=\"claims\">Claims <small>the work each agent has reserved, so no other starts it</small></h2>");
    if let Some(why) = why { out.push_str(&unread("The claims book", why)); }
    if claims.is_empty() {
        if why.is_none() { out.push_str(if ops.no_claims_book() { "<p class=\"sub\">None yet: the first claim starts the claims book.</p>" } else { "<p class=\"sub\">No live claims.</p>" }); }
        return out;
    }
    let (shown, nav) = row_window(&claims, query, "claims", PATH, CLAIMS_PAGE);
    out.push_str("<table><tr><th>What</th><th>Held by</th><th>Left</th></tr>");
    for c in shown {
        let _ = write!(out, "<tr><td data-l=\"What\" title=\"{}\">{}</td><td data-l=\"Held by\">{}</td><td data-l=\"Left\">{}</td></tr>", esc(&c.what), claim_said(&c.what), esc(if c.holder.is_empty() { "not named" } else { &c.holder }), c.left_s.map_or_else(|| "not stated".into(), ago_words));
    }
    let _ = write!(out, "</table>{nav}");
    out
}

/// A claim as a person says it: a lane is its name and its project.
fn claim_said(what: &str) -> String {
    match what.strip_prefix("worktree:").and_then(|lane| lane.split_once(':')) {
        Some((project, lane)) => format!("<code>{}</code> <small>a branch of {}</small>", esc(lane), esc(project)),
        None => format!("<code>{}</code>", esc(what)),
    }
}

// -- Orca -----------------------------------------------------------------------------------

fn orca(data: &PageData, ops: &Ops<'_>) -> String {
    let mut out = String::new();
    let o = ops.get("orca");
    if let Some((tone, word)) = ops.orca() {
        // Each part's words repeat where the newest release was read; the heading says it once.
        let from = format!(" ({})", sv(o, "bar_from"));
        let plain = |s: &str| esc(&clip(&s.replace(&from, ""), 600));
        let _ = write!(out, "<section data-sensor=\"orca-version\"><h2>Orca release {} <small>{}</small></h2>", pill(tone, word),
            sopt(o, "bar").map_or_else(|| "the newest release is not known".into(), |b| format!("the newest is {}, from {}", esc(b), esc(sopt(o, "bar_from").and_then(|f| f.split(" (").next()).unwrap_or(if ops.hidden { "a source not named here" } else { "an unnamed source" })))));
        if let Some(a) = ops.orca_ask() { let _ = write!(out, "<p class=\"ask\"><b>For you:</b> {}{}.</p>", esc(&a), behind_since(ops)); }
        let parts = arr_field(o, "parts");
        let detail = |v| signed::said(ops.hidden, v, &["detail"]);
        let reading = Column::of("Reading", parts.iter().map(detail));
        if let Some(d) = detail(o).filter(|d| *d != SIGN_IN || parts.is_empty()) { let _ = write!(out, "<p class=\"sub\">{}</p>", plain(d)); }
        if !parts.is_empty() {
            let _ = write!(out, "{}<table><tr>{}</tr>", reading.line(), reading.row(vec!["<th>What</th>", "<th>Runs</th>", "<th>Reading</th>"], 2).concat());
            for p in parts {
                let (tone, word) = orca_tone(sv(p, "color"));
                // Neither the newest nor marked behind: older, where both releases read.
                let word = match (word, sopt(p, "version"), sopt(o, "bar")) { ("CHECK", Some(runs), Some(bar)) if runs != bar => "OLDER", ("CHECK", ..) => "NOT KNOWN", _ => word };
                let what = part_name(p);
                let cells = vec![
                    format!("<td class=\"key\" data-l=\"What\">{} {}</td>", pill(tone, word), esc(&what)),
                    format!("<td data-l=\"Runs\">{}</td>", esc(signed::said(ops.hidden, p, &["version"]).unwrap_or("not read"))),
                    format!("<td data-l=\"Reading\">{}</td>", plain(detail(p).unwrap_or("none"))),
                ];
                let _ = write!(out, "<tr>{}</tr>", reading.row(cells, 2).concat());
            }
            out.push_str("</table>");
        }
        out.push_str("</section>");
    } else {
        out.push_str(&format!("<h2>Orca release</h2><p class=\"sub\">{}.</p>", esc(if ops.facts.is_some() { NO_ORCA } else { ops.why })));
    }
    let Some(old) = data.facts.get("old_orca_daemons").filter(|v| v.is_object()) else {
        out.push_str(&format!("<h2>Agents' windows held by an old Orca</h2>{}", unread("Which daemon each agent runs on was", "no daemon sensor answered this console")));
        return out;
    };
    let (tone, word) = match sopt(old, "status").unwrap_or("ok") { "overdue" => ("bad", "OVERDUE"), "drifted" => ("bad", "STUCK"), "stale" => ("warn", "MIXED"), "unread" => ("warn", "UNREAD"), _ => ("ok", "CLEAN") };
    let mut rows = String::new();
    for r in arr_field(old, "seats") {
        let exe = sopt(r, "daemon_exe").or_else(|| sopt(r, "host_exe")).unwrap_or("not read");
        let age = fopt(r, "age_s").filter(|v| v.is_finite() && *v >= 0.0).map(|s| format!(", age {}", age_m_dh(s))).unwrap_or_default();
        let late = if r.get("overdue").and_then(Value::as_bool) == Some(true) { " (OVERDUE)" } else { "" };
        let _ = write!(rows, "<li>{}: <span title=\"{}\">daemon {}</span>, since {}{age}{late}</li>", esc(sopt(r, "seat").unwrap_or("not named")), esc(exe), esc(sopt(r, "daemon_version").unwrap_or("release not read")), esc(sopt(r, "since_iso").unwrap_or("a time not read")));
    }
    for d in arr_field(old, "drifted_daemons") {
        let why = if d.get("mismatch").and_then(Value::as_bool) == Some(true) { "its start ticks or boot id do not match".to_owned() } else { format!("its start time is off by {} ms (limit {} ms)", num(d, "drift_ms"), num(d, "limit_ms")) };
        let _ = write!(rows, "<li>Orca {} (process {}): {why}, so it is STUCK and cannot hand over its windows</li>", esc(sopt(d, "version").unwrap_or("release not read")), num(d, "pid"));
    }
    let line = sopt(old, "line").filter(|l| *l != "0 seats on an old Orca daemon");
    let body = if rows.is_empty() { format!("<p class=\"sub\">{}</p>", esc(&line.map_or_else(|| if ops.hidden && word != "CLEAN" { SIGN_IN.to_owned() } else { hosts_line(old) }, str::to_owned))) } else { format!("<ul class=\"lines\">{rows}</ul>") };
    let _ = write!(out, "<section data-sensor=\"old-orca-daemons\"><h2>Agents' windows held by an old Orca {} <small>checks for windows stuck on a leftover daemon process after an upgrade, not whether a newer release exists</small></h2>{body}</section>", pill(tone, word));
    out
}

/// Which terminal host the agents run in, and the installed Orca: what was compared, and nothing more.
fn hosts_line(old: &Value) -> String {
    let hosts = arr_field(old, "terminal_hosts");
    if hosts.is_empty() { return "No agent's window is on an old Orca daemon process".to_owned(); }
    let installed = sopt(old, "installed_version");
    let mut out = installed.map_or_else(|| "The installed Orca's release is not read.".to_owned(), |v| format!("Orca {v} is installed."));
    let zone = fleetd_infra::time::Zone::local();
    for h in hosts {
        let n = uopt(h, "seats").unwrap_or(0);
        let who = if n == 1 { "1 agent's process runs".to_owned() } else { format!("{n} agents' processes run") };
        let from = fopt(h, "started").map_or_else(|| "a time not read".to_owned(), |at| { let (_, month, day) = zone.date_at(at as i64); format!("{month:02}-{day:02}") });
        let _ = write!(out, " {who} in {} terminal host from {from} ({}).", if hosts.len() == 1 { "its" } else { "a" }, sopt(h, "version").unwrap_or("release not read"));
    }
    if installed.is_some_and(|v| hosts.iter().any(|h| sopt(h, "version").is_some_and(|host| host != v))) {
        let kept = if hosts.len() == 1 { "this host until its" } else { "a host until its" };
        let _ = write!(out, " That is normal: an update restarts no agent, and Orca keeps {kept} protocol number changes.");
    }
    out
}

// -- Speed ----------------------------------------------------------------------------------

fn speed(data: &PageData) -> String {
    if data.state == "unknown" {
        return format!("<h2>Speed</h2>{}", unread("The front's gauges were", data.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("front gauges unavailable")));
    }
    let null = Value::Null;
    let (g, bars, con) = (data.facts.get("gauges").unwrap_or(&null), data.facts.get("bars").unwrap_or(&null), data.facts.get("console").unwrap_or(&null));
    let mut out = format!("<h2>Speed <small>measured {}</small></h2><table><tr><th>What</th><th>Half are faster than</th><th>19 of 20 are faster than</th><th>Limit</th><th>Samples</th><th>Newest</th></tr>", esc(&covers(g)));
    for (what, half, most, limit, n, newest) in [
        ("Hooks", "hook_p50_ms", "hook_p95_ms", "hook_p95_ms", "hook_samples", "hook_newest_age_s"),
        ("Chat page", "chat_page_p50_ms", "chat_page_p95_ms", "chat_p95_ms", "chat_page_samples", "chat_page_newest_age_s"),
    ] {
        let _ = write!(out, "<tr><td data-l=\"What\"><b>{what}</b></td><td data-l=\"Half faster than\">{}</td><td data-l=\"19 of 20 faster than\">{}</td><td data-l=\"Limit\">{}</td><td data-l=\"Samples\">{}</td><td data-l=\"Newest\">{}</td></tr>",
            ms(fopt(g, half)), ms(fopt(g, most)), ms(fopt(bars, limit)), num(g, n), fopt(g, newest).map_or_else(|| "none since the start".into(), |s| format!("{} ago", ago_words(s.max(0.0) as u64))));
    }
    out.push_str("</table>");
    let notes: Vec<String> = strings(&data.facts, "notes").iter().map(|n| esc(n)).collect();
    if !notes.is_empty() { let _ = write!(out, "<ul class=\"lines\">{}</ul>", items(&notes)); }
    let row = |k: &str, v: String| format!("<dt>{k}</dt><dd>{}</dd>", esc(&v));
    let frames = match uopt(g, "refused_frames") { Some(0) => String::new(), _ => row("Frames refused", num(g, "refused_frames")) };
    let left = match arr_field(g, "left").len() { 0 => String::new(), n => row("Callers that left before their answer", n.to_string()) };
    let _ = write!(out, "<div class=\"two\"><div><h2>Fleet's service</h2><dl>{}{}{}{}{}{frames}{left}</dl></div><div><h2>Console</h2><dl>{}{}{}{}</dl></div></div>",
        row("Up", uopt(g, "uptime_s").map_or_else(|| "not read".into(), |s| age_m_dh(s as f64))),
        row("Calls", num(g, "total_calls")), row("Refused", num(g, "refused_calls")),
        row("Unanswered", format!("{} (limit {})", num(g, "unanswered_calls"), num(bars, "unanswered_max"))),
        row("Connections that said nothing", num(g, "silent_dials")),
        row("Pages drawn", num(con, "draws")), row("Middle draw", ms(fopt(con, "median_build_ms"))),
        row("Listener refusals", num(con, "listener_refusals")), row("Listens on", format!("{}:{}", sopt(con, "bind").unwrap_or("not read"), num(con, "port"))));
    for (title, key) in [("Unanswered calls", "unanswered"), ("Callers that left before their answer", "left"), ("Refused frames", "refused")] {
        let lines: Vec<String> = arr_field(g, key).iter().rev().filter_map(|c| serde_json::from_value::<crate::health::UnansweredCall>(c.clone()).ok()).map(|c| esc(&crate::health::name_call(&c))).collect();
        if lines.is_empty() && !arr_field(g, key).is_empty() && signed::withheld(data) { let _ = write!(out, "<h2>{title}</h2><p class=\"sub\">{SIGN_IN}</p>"); }
        if !lines.is_empty() { let _ = write!(out, "<h2>{title}</h2><ul class=\"lines\">{}</ul>", items(&lines)); }
    }
    if let Some(host_readings) = data.facts.get("host_readings").and_then(Value::as_array).filter(|a| !a.is_empty()) {
        let _ = write!(out, "<h2>This computer</h2>{}", crate::ops_readings::draw_readings_table(host_readings, signed::withheld(data)));
    }
    out
}

fn release(data: &PageData) -> String {
    let mut out = String::from("<h2>The running version, and coming back after a restart <small>each reading with its limit</small></h2>");
    match data.facts.get("release_readings").and_then(Value::as_array) {
        Some(rows) if !rows.is_empty() => out.push_str(&crate::ops_readings::draw_readings_table(rows, signed::withheld(data))),
        _ => out.push_str("<p class=\"notice warn\">Release readings are not bound to this console.</p>"),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stranger_can_read_what_the_checks_say() {
        assert_eq!(family_words("3 clear, 1 walled (glm53 (TURN-STARVED)), 4 unknown (a (UNKNOWN), b (UNKNOWN), 2 more), 26 down, written 2m ago").unwrap(),
            "3 can work now; 1 cannot: glm53 (its turns get no answer); 4 not known: a, b, 2 more; 26 have no agent running (read 2m ago)");
        assert_eq!(family_words("the readiness check is not bound"), None, "words of another shape are shown as they are");
        let seats = ("seats".to_owned(), "UNKNOWN".to_owned(), "50 of 68 owed seats are not proven up: a (unknown), b (gone)".to_owned());
        assert_eq!(signal_words(&seats), "50 of the 68 that should be running are not confirmed running");
        assert_eq!(unproved_words("x notary: entry count unknown; no witnessed head; check: UNKNOWN: the log could not be proved within the status byte budget (notary.prefix_hash_bytes); use --audit"),
            "x's signed record was not checked: it is too long to check on every look");
        assert_eq!(reason_words("unanswered calls 1 exceeds console.health_unanswered_max (0): work.list at 10:51:36Z"), "calls that got no answer: 1, over the limit of 0: work.list at 10:51:36Z");
        assert_eq!(reason_line("unanswered calls 1 exceeds console.health_unanswered_max (0): work.list at 10:51:36Z"), "calls that got no answer: 1, over the limit of 0: work.list at 10:51:36Z");
        let many = format!("unanswered calls 256 exceeds console.health_unanswered_max (0): {}", "hello at 15:23:01Z; ".repeat(9));
        assert!(reason_line(&many).starts_with("calls that got no answer: 256, over the limit of 0<details><summary>Which</summary>hello at"), "{}", reason_line(&many));
    }

    struct FixedHealth(crate::health::FrontGaugesSnapshot);
    impl crate::health::FrontHealth for FixedHealth {
        fn snapshot(&self) -> crate::health::FrontGaugesSnapshot { self.0.clone() }
    }

    #[test]
    fn agent_check_speed_tile_waits_for_hook_p95_min_samples() {
        let metrics = crate::cache::PageMetrics::new(32);
        let started = fleetd_infra::time::now_epoch();
        let settings = crate::settings::ConsoleSettings::default(); // health_hook_p95_ms = 100.0

        // 20 hook calls with p95 = 200.24 ms (< 100 samples): tile must not warn, matching health::read_at.
        let mut few = vec![10.0; 18];
        few.extend([200.24; 2]);
        let g_few = FixedHealth(crate::health::FrontGaugesSnapshot {
            hook_calls: 20, hook_samples_ms: few, ..Default::default()
        });
        let page_few = crate::health::read_at(Some(&g_few), &metrics, &settings, started + 100.0);
        let html_few = draw(&page_few, &Map::new());
        assert_eq!(page_few.state, "ok", "{:?}", page_few.facts);
        assert!(
            html_few.contains(r#"<a class="tile " href="/health?tab=speed"><span class="lab">Agent check speed</span>"#),
            "under HOOK_P95_MIN_SAMPLES the Agent check speed tile must not warn: {html_few}"
        );

        // 100 hook calls with p95 = 200.24 ms (== 100 samples): tile must warn.
        let mut many = vec![10.0; 94];
        many.extend([200.24; 6]);
        let g_many = FixedHealth(crate::health::FrontGaugesSnapshot {
            hook_calls: 100, hook_samples_ms: many, ..Default::default()
        });
        let page_many = crate::health::read_at(Some(&g_many), &metrics, &settings, started + 100.0);
        let html_many = draw(&page_many, &Map::new());
        assert_eq!(page_many.state, "degraded", "{:?}", page_many.facts);
        assert!(
            html_many.contains(r#"<a class="tile warn" href="/health?tab=speed"><span class="lab">Agent check speed</span>"#),
            "at HOOK_P95_MIN_SAMPLES the Agent check speed tile must warn: {html_many}"
        );

        // Missing hook_samples with p95 over bar must fail closed (still warn).
        let mut missing_samples = page_few.clone();
        missing_samples.facts["gauges"].as_object_mut().unwrap().remove("hook_samples");
        let html_missing = draw(&missing_samples, &Map::new());
        assert!(
            html_missing.contains(r#"<a class="tile warn" href="/health?tab=speed"><span class="lab">Agent check speed</span>"#),
            "missing hook_samples must fail closed and warn: {html_missing}"
        );

        // Chat page speed keeps its own rule (warns over bar regardless of sample count).
        let mut chat_slow = page_few;
        chat_slow.facts["gauges"]["chat_page_samples"] = serde_json::json!(2);
        chat_slow.facts["gauges"]["chat_page_p95_ms"] = serde_json::json!(300.0);
        let html_chat = draw(&chat_slow, &Map::new());
        assert!(
            html_chat.contains(r#"<a class="tile warn" href="/health?tab=speed"><span class="lab">Chat page speed</span>"#),
            "Chat page speed must still warn over its bar: {html_chat}"
        );
    }
}
