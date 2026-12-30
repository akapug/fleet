//! One figure, one meaning: the line, the headline, the key and the table all read crate::activity_lanes' cells.

use crate::activity_lanes::{self, Agent, Cell, Lanes, FLEET, REST_COLOR};
use crate::look::{self, nice, Bars, Note, Series};
use crate::pages_b2::{qenc, qv, sopt};
use crate::render::esc;
use crate::settings::ConsoleSettings;
use crate::decisions::owner_zone;
use fleetd_bones::lanecap_sample::{half_hour_of, HALF_HOUR_S};
use fleetd_infra::time::Zone;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// The word in the address, and its hours.
const RANGES: [(&str, i64); 4] = [("6h", 6), ("24h", 24), ("48h", 48), ("7d", 168)];
/// The range of a bare address, an index into RANGES; the agents view's document holds no longer one.
const RANGE_FIRST: usize = 2;
const GROUPS: [(&str, &str); 3] = [("project", "project"), ("family", "model family"), ("agent", "agent")];
/// Agents with a colour of their own; the others are one band, each still in the key.
const AGENTS_NAMED: usize = 8;
/// The least mean of a half hour that a bar shows.
const SEEN_LANES: f64 = 0.5;

/// What the address asks for.
#[derive(Clone)]
pub(crate) struct Ask {
    route: String,
    pub lanes: bool,
    range: usize,
    group: usize,
    /// The names that stand alone; none is all.
    pub only: Vec<String>,
    /// The line of the lanes allowed is drawn. A bare address leaves it out: it stands far above the bars and takes their height.
    line: bool,
    /// The bar that is on; the address counts half hours, a third shorter on each of its bars.
    at: Option<i64>,
    /// The owner's zone for formatting times.
    pub zone: Zone,
}

impl Ask {
    pub(crate) fn read(route: &str, query: &Map<String, Value>, settings: &ConsoleSettings) -> Ask {
        let place = |key: &str, words: &[&str], first: usize| words.iter().position(|w| *w == qv(query, key)).unwrap_or(first);
        let lanes = qv(query, "by") == "lanes";
        let range = place("range", &RANGES.map(|r| r.0), RANGE_FIRST);
        let zone = owner_zone(settings);
        Ask {
            route: route.to_owned(),
            lanes,
            range: if lanes { range } else { range.min(RANGE_FIRST) },
            group: if lanes { place("group", &GROUPS.map(|g| g.0), 0) } else { 0 },
            only: qv(query, "only").split(',').filter(|w| !w.is_empty()).map(str::to_owned).collect(),
            line: qv(query, "line") == "on",
            at: qv(query, "at").parse::<i64>().ok().and_then(|n| n.checked_mul(HALF_HOUR_S)),
            zone,
        }
    }

    /// This view with one thing changed, as an escaped address.
    fn with(&self, change: impl FnOnce(&mut Ask)) -> String {
        let mut next = self.clone();
        change(&mut next);
        let mut asks = Vec::new();
        if next.lanes { asks.push("by=lanes".to_owned()); }
        if next.range != RANGE_FIRST { asks.push(format!("range={}", RANGES[next.range].0)); }
        if next.group != 0 { asks.push(format!("group={}", GROUPS[next.group].0)); }
        if !next.only.is_empty() { asks.push(format!("only={}", next.only.iter().map(|n| qenc(n)).collect::<Vec<_>>().join(","))); }
        if next.lanes && next.line { asks.push("line=on".to_owned()); }
        if let Some(at) = next.at { asks.push(format!("at={}", at.div_euclid(HALF_HOUR_S))); }
        // Every value is encoded or our own word, and no key begins a character's name: the bare & is legal and short.
        if asks.is_empty() { esc(&next.route) } else { format!("?{}", asks.join("&")) }
    }

    /// Where a press on a name leads: it alone, or everything again when it already stands alone.
    pub(crate) fn alone(&self, name: &str) -> String {
        self.with(|a| {
            let on = a.only.iter().any(|n| n == name);
            if on { a.only.retain(|n| n != name) } else { a.only = vec![name.to_owned()] }
        })
    }

    pub(crate) fn shows(&self, name: &str) -> bool { self.only.is_empty() || self.only.iter().any(|n| n == name) }

    pub(crate) fn hours(&self) -> i64 { RANGES[self.range].1 }

    /// The bar the address's moment is in.
    pub(crate) fn on(&self, buckets: &[i64], step_s: i64) -> Option<usize> {
        let at = self.at?;
        buckets.iter().position(|b| (*b..b + step_s).contains(&at))
    }

    /// Where a press on a bar leads: its time, or now again when it is on already.
    pub(crate) fn bar(&self) -> impl Fn(i64) -> String + '_ { |at| self.with(|a| a.at = Some(at).filter(|at| a.at != Some(*at))) }

    /// The heading, the switch between the two views and the choices of this one. The axis speaks the owner's clock
    /// (`self.zone`, `clock.zone`), so the heading names its designation too.
    pub(crate) fn head(&self, what: &str) -> String {
        let pill = |on: bool, href: String, word: &str| if on { format!("<b class=\"pill ok\">{word}</b>") } else { format!("<a class=\"pill\" href=\"{href}\">{word}</a>") };
        let zone = self.zone.abbr_at(fleetd_infra::time::now_epoch() as i64);
        let zone = if zone.is_empty() { String::new() } else { format!(" ({})", esc(&zone)) };
        let window = if self.hours() > 48 { "last 7 days".to_owned() } else { format!("last {} h", self.hours()) };
        let to = |lanes: bool| self.with(|a| *a = Ask { route: a.route.clone(), lanes, range: a.range.min(RANGE_FIRST), group: 0, only: if a.group == 0 { a.only.clone() } else { Vec::new() }, line: a.line, at: a.at, zone: a.zone.clone() });
        let mut out = format!(
            // The page is already called Activity, so the chart's own heading says what it charts and no more.
            "<h2><small>{what}, {window}{zone}</small></h2><p class=\"chips switch\">{}{}</p><div class=\"ctl view\"><span>Last",
            pill(!self.lanes, to(false), "Agents"),
            pill(self.lanes, to(true), "Lanes")
        );
        for (i, (word, hours)) in RANGES.iter().enumerate().take(if self.lanes { RANGES.len() } else { RANGE_FIRST + 1 }) {
            let word = if *word == "7d" { "7 days".to_owned() } else { format!("{hours} h") };
            out.push_str(&look::choice(self.range == i, &self.with(|a| { a.range = i; a.at = None; }), &word));
        }
        out.push_str("</span>");
        if self.lanes {
            out.push_str("<span>By");
            for (i, (_, word)) in GROUPS.iter().enumerate() {
                out.push_str(&look::choice(self.group == i, &self.with(|a| { a.group = i; a.only.clear(); }), word));
            }
            out.push_str("</span>");
        }
        out + "</div>" + if self.lanes { "<p class=\"sub\">A lane is one helper at work; allowed is the most an agent may have at work at once.</p>" } else { "" }
    }

    /// The key under the chart: each name a link that shows it alone, or everything again.
    /// `allowed` is the line's figure, where the chart has one: a press draws the line, or takes it away.
    pub(crate) fn key(&self, items: &[Key], allowed: Option<&str>) -> String {
        let one = |k: &Key| {
            let on = !self.only.is_empty() && self.shows(&k.name);
            let state = if on { " class=\"on\" aria-current=\"true\"" } else if self.only.is_empty() { "" } else { " class=\"off\"" };
            format!("<a{state} href=\"{}\">{}{} <b>{}</b></a>", self.alone(&k.name), look::swatch(k.color), esc(&k.label), k.figure)
        };
        let mut out = String::from("<p class=\"legend\">");
        out.extend(items.iter().map(one));
        if let Some(n) = allowed {
            let gone = if self.line { "" } else { " class=\"gone\"" };
            let _ = write!(out, "<a{gone} href=\"{}\"><i class=\"rule\"></i>allowed <b>{n}</b></a>", self.with(|a| a.line = !a.line));
        }
        if !self.only.is_empty() {
            let _ = write!(out, "<a class=\"all\" href=\"{}\">show all</a>", self.with(|a| a.only.clear()));
        }
        out + "</p>"
    }

    /// The bar that is on, in words, with the way to its neighbours and back to now.
    pub(crate) fn steps(&self, buckets: &[i64], step_s: i64) -> Option<String> {
        let i = self.on(buckets, step_s)?;
        let go = |to: Option<&i64>, word: &str| to.map_or(String::new(), |at| format!("<a href=\"{}\">{word}</a>", self.with(|a| a.at = Some(*at))));
        Some(format!(
            "<span class=\"steps\">{}{}{}<a href=\"{}\">now</a></span>",
            esc(&look::stretch(buckets[i], buckets[i] + step_s, &self.zone)),
            go(i.checked_sub(1).and_then(|p| buckets.get(p)), "earlier"),
            go(buckets.get(i + 1), "later"),
            self.with(|a| a.at = None)
        ))
    }
}

/// One name of the key; `figure` is markup.
pub(crate) struct Key { pub name: String, pub label: String, pub color: &'static str, pub figure: String }

/// What a set of agents ran, and was allowed: one figure of the page.
#[derive(Clone, Copy, Default)]
struct Sum {
    running: f64,
    /// Of `running`, by agents that have no limit.
    free: f64,
    allowed: f64,
    /// An agent whose limit the record does not say.
    unknown: bool,
}

impl Sum {
    fn add(&mut self, running: f64, allowed: Option<f64>, no_limit: bool) {
        self.running += running;
        match allowed {
            _ if no_limit => self.free += running,
            Some(n) => self.allowed += n,
            None => self.unknown = true,
        }
    }

    /// "12 of 25", and what ran beside it with no limit.
    fn says(&self, any_limit: bool) -> String {
        let of = if self.unknown { format!("{}, limit not known", nice(self.running - self.free)) } else { format!("{} of {}", nice(self.running - self.free), nice(self.allowed)) };
        match (any_limit, self.free > 0.0) {
            (false, _) => format!("{}, no limit", nice(self.running)),
            (true, true) => format!("{of} <small>+ {} with no limit</small>", nice(self.free)),
            (true, false) => of,
        }
    }
}

/// The half hours of one bar, each with its samples.
type Halves = Vec<(i64, f64)>;

/// An agent's means over the half hours of a bar; None where it was in none of them.
fn over(agent: &Agent, halves: &Halves) -> Option<Cell> {
    let all: f64 = halves.iter().map(|h| h.1).sum();
    let mut out = Cell { allowed: Some(0.0), ..Cell::default() };
    let mut seen = false;
    for (at, samples) in halves {
        let Some(c) = agent.halves.get(at) else { continue };
        seen = true;
        out.running += c.running * samples / all;
        out.allowed = out.allowed.zip(c.allowed).map(|(sum, n)| sum + n * samples / all);
        out.free |= c.free;
    }
    seen.then_some(out)
}

/// The lanes view: lanes running, stacked, under the lanes allowed as one line, and the same figures for one moment.
pub(crate) fn lanes_sheet(facts: &Value, ask: &Ask, settings: &ConsoleSettings) -> String {
    let zone = owner_zone(settings);
    let head = ask.head(&format!("lanes running, by {}, per {}", GROUPS[ask.group].1, if ask.hours() > 48 { "two hours" } else { "half hour" }));
    let lanes = sopt(facts, "record").and_then(activity_lanes::held);
    let Some(lanes) = lanes.filter(|l| !l.samples.is_empty()) else {
        // With no reason it is not a fault, only empty: it fills in while helpers run.
        return match sopt(facts, "why") {
            Some(why) => format!("{head}<p class=\"notice warn\">Not read: {}</p>", esc(why)),
            None => format!("{head}<p class=\"sub\">Nothing recorded yet. This fills in while helpers run.</p>"),
        };
    };
    draw(&lanes, facts, ask, fleetd_infra::time::now_epoch(), &head, &zone)
}

fn draw(lanes: &Lanes, facts: &Value, ask: &Ask, now: f64, head: &str, zone: &Zone) -> String {
    let step_s = if ask.hours() > 48 { 4 * HALF_HOUR_S } else { HALF_HOUR_S };
    // A bar of two hours begins on an even hour of the wall clock, so a day begins with one.
    let zone_s = zone.offset_at(now as i64);
    let newest = (half_hour_of(now) + zone_s).div_euclid(step_s) * step_s - zone_s;
    let bars = ask.hours() * 3600 / step_s + 1;
    let buckets: Vec<i64> = (0..bars).map(|i| newest - (bars - 1 - i) * step_s).collect();
    let (from, to) = (buckets[0], newest + step_s);
    let halves: Vec<Halves> = buckets.iter().map(|b| lanes.samples.range(*b..b + step_s).map(|(at, n)| (*at, *n as f64)).collect()).collect();

    // The groups: every agent in one, the agents too many for a colour each in one together.
    let ran = |a: &Agent, from: i64| a.halves.range(from..to).map(|(at, c)| c.running * lanes.samples.get(at).copied().unwrap_or(0) as f64).sum::<f64>();
    let group_of = |a: &Agent| match ask.group { 0 => a.project.clone(), 1 => a.family.clone(), _ => a.name.clone() };
    let named: BTreeSet<String> = if ask.group == 2 {
        // The busiest of the whole record, so that a range does not repaint an agent.
        let mut all: Vec<(f64, &str)> = lanes.agents.iter().map(|a| (ran(a, i64::MIN), a.name.as_str())).collect();
        all.sort_by(|a, b| b.0.total_cmp(&a.0));
        all.iter().take(AGENTS_NAMED).map(|a| a.1.to_owned()).collect()
    } else { lanes.agents.iter().map(&group_of).collect() };
    let names: Vec<String> = named.iter().cloned().collect();
    let colors: BTreeMap<&String, &'static str> = if ask.group == 0 { names.iter().zip(activity_lanes::project_colours(&names)).collect() } else { names.iter().enumerate().map(|(i, n)| (n, activity_lanes::hue(i))).collect() };
    // Left out: what ran nothing in the time shown (no bar would show it) and is allowed nothing now.
    let mut groups: BTreeMap<String, Vec<&Agent>> = BTreeMap::new();
    for a in &lanes.agents { groups.entry(group_of(a)).or_default().push(a); }
    groups.retain(|_, who| who.iter().any(|a| {
        a.halves.range(from..to).any(|(_, c)| c.running >= SEEN_LANES) || lanes.now.get(&a.name).is_some_and(|n| n.running > 0 || n.free || n.allowed.is_some_and(|n| n > 0))
    }));
    let mut order: Vec<(String, f64)> = groups.iter().map(|(g, who)| (g.clone(), who.iter().map(|a| ran(a, from)).sum())).collect();
    // fleet at the foot, then the busiest.
    order.sort_by(|a, b| (b.0 == FLEET).cmp(&(a.0 == FLEET)).then(b.1.total_cmp(&a.1)));
    let mut ask = ask.clone();
    ask.only.retain(|n| groups.contains_key(n));
    let ask = &ask;
    let shown: Vec<&Agent> = groups.iter().filter(|(g, _)| ask.shows(g)).flat_map(|(_, who)| who.iter().copied()).collect();

    // An agent with no real limit at some time shown is out of the line for all of it: the line never steps because an
    // agent left it, only because a limit changed.
    let no_limit: BTreeSet<&str> = groups.values().flatten().filter(|a| a.halves.range(from..to).any(|(_, c)| c.free) || lanes.now.get(&a.name).is_some_and(|n| n.free)).map(|a| a.name.as_str()).collect();
    let sum_at = |who: &[&Agent], i: usize| -> Option<Sum> {
        if halves[i].is_empty() { return None; }
        let mut out = Sum::default();
        for a in who {
            if let Some(c) = over(a, &halves[i]) { out.add(c.running, c.allowed, no_limit.contains(a.name.as_str())); }
        }
        Some(out)
    };
    let sum_now = |who: &[&Agent]| {
        let mut out = Sum::default();
        for a in who {
            if let Some(n) = lanes.now.get(&a.name) { out.add(n.running as f64, n.allowed.map(|n| n as f64), no_limit.contains(a.name.as_str())); }
        }
        out
    };

    let (first, rest): (Vec<_>, Vec<_>) = order.iter().partition(|(g, _)| named.contains(g));
    let place = |t: i64| ((t - from) as f64 / (to - from) as f64).clamp(0.0, 1.0);
    let values = |who: &[&Agent]| -> Vec<f64> { (0..buckets.len()).map(|i| sum_at(who, i).map_or(0.0, |s| s.running)).collect() };
    let color = |g: &str| colors.iter().find(|(n, _)| n.as_str() == g).map(|(_, c)| *c);
    let mut series: Vec<Series> = first.iter().filter(|(g, _)| ask.shows(g)).map(|(g, _)| Series {
        label: g.clone(), color: color(g).unwrap_or(REST_COLOR), values: values(&groups[g]), href: ask.alone(g),
    }).collect();
    if ask.only.is_empty() {
        let who: Vec<&Agent> = rest.iter().flat_map(|(g, _)| groups[g].iter().copied()).collect();
        if !who.is_empty() { series.push(Series { label: format!("{} more agents", rest.len()), color: REST_COLOR, values: values(&who), href: String::new() }); }
    } else {
        // One of them alone is large enough to see.
        series.extend(rest.iter().filter(|(g, _)| ask.shows(g)).map(|(g, _)| Series { label: g.clone(), color: activity_lanes::hue(AGENTS_NAMED), values: values(&groups[g]), href: ask.alone(g) }));
    }
    let limited: Vec<&Agent> = shown.iter().copied().filter(|a| !no_limit.contains(a.name.as_str())).collect();
    let allowed: Vec<Option<f64>> = (0..buckets.len()).map(|i| sum_at(&limited, i).filter(|s| !s.unknown && !limited.is_empty()).map(|s| s.allowed)).collect();
    let unread: Vec<bool> = halves.iter().map(Vec::is_empty).collect();

    // What stands over the plot, each with its sentence under it.
    let (mut notes, mut said) = (Vec::new(), String::new());
    let begins = lanes.samples.keys().next().copied().unwrap_or(from);
    if let Some(first) = halves.iter().position(|h| !h.is_empty()).filter(|i| *i > 0 && begins >= from) {
        notes.push(Note { from: 0.0, to: place(buckets[first]), kind: "before", says: format!("recorded since {}", look::moment_in(zone, begins as f64)) });
    }
    for a in &shown {
        let again: Vec<(i64, f64, f64)> = a.halves.range(from..to).filter_map(|(at, c)| Some((*at, c.was?, c.running))).collect();
        let (Some(start), Some(end)) = (again.first(), again.last()) else { continue };
        let most = |f: fn(&(i64, f64, f64)) -> f64| nice(again.iter().map(f).fold(0.0, f64::max));
        let words = format!(
            "{}: {} is counted again from its transcripts, at most {} lanes where the record says up to {}: {}.",
            look::stretch(start.0, end.0 + HALF_HOUR_S, zone), a.name, most(|x| x.2), most(|x| x.1), a.why
        );
        let _ = write!(said, "<p class=\"sub\"><i class=\"redo\"></i>{}</p>", esc(&words));
        notes.push(Note { from: place(start.0), to: place(end.0 + HALF_HOUR_S), kind: "redo", says: String::new() });
    }
    for mark in facts["marks"].as_array().into_iter().flatten() {
        let Some(at) = mark["at"].as_i64().filter(|at| (from..to).contains(at)) else { continue };
        let words = format!("{}: {}.", look::moment_in(zone, at as f64), sopt(mark, "title").unwrap_or("limits changed"));
        let _ = write!(said, "<p class=\"sub\"><i class=\"mark\"></i>{}</p>", esc(&words));
        notes.push(Note { from: place(at), to: place(at), kind: "mark", says: String::new() });
    }

    let on = ask.on(&buckets, step_s);
    let bar = ask.bar();
    let chart = look::stacked_bars(&Bars {
        step_s, unread: &unread, href: Some(&bar), on, notes: &notes,
        over: Some(("allowed", &allowed)), over_hidden: !ask.line,
        ..Bars::of(&buckets, &series, "Stacked bars: lanes running over time, with the lanes allowed as a line", zone)
    });

    // One moment: the bar that is on, or the newest sample.
    let figure = |who: &[&Agent]| match on { Some(i) => sum_at(who, i), None => Some(sum_now(who)) };
    let has_limit = |who: &[&Agent]| who.iter().any(|a| !no_limit.contains(a.name.as_str()));
    let when = ask.steps(&buckets, step_s).unwrap_or_else(|| {
        match lanes.newest_at.filter(|_| facts["newest_is_now"].as_bool() != Some(true)) {
            Some(at) => format!("<span class=\"steps\">At the last sample, {}</span>", esc(&look::moment_in(zone, at))),
            None => "<span class=\"steps\">Now</span>".to_owned(),
        }
    });
    let answer = figure(&shown).map_or_else(|| "no sample".to_owned(), |s| {
        let limit = if s.unknown { format!("<b>{}</b> lanes running; how many were allowed is not known", nice(s.running - s.free)) } else { format!("<b>{} of {}</b> allowed lanes running", nice(s.running - s.free), nice(s.allowed)) };
        let free: Vec<&str> = shown.iter().map(|a| a.name.as_str()).filter(|n| no_limit.contains(n)).collect();
        let beside = format!("<b>{}</b> by {}, which {} no limit", nice(s.free), esc(&free.join(", ")), if free.len() == 1 { "has" } else { "have" });
        match (has_limit(&shown), free.is_empty()) { (true, true) => limit, (true, false) => format!("{limit}, and {beside}"), (false, true) => "No lanes running".to_owned(), (false, false) => beside }
    });
    let key = |(g, _): &&(String, f64)| Key {
        name: g.clone(), label: g.clone(), color: color(g).unwrap_or(activity_lanes::hue(AGENTS_NAMED)),
        figure: figure(&groups[g]).map_or_else(|| "no sample".into(), |s| s.says(has_limit(&groups[g]))),
    };
    let limit = figure(&shown).filter(|_| has_limit(&shown)).map(|s| if s.unknown { "not known".to_owned() } else { nice(s.allowed) });
    // Of the others, the one that stands alone; each of them is a link in the table below.
    let keys = ask.key(&first.iter().chain(rest.iter().filter(|(g, _)| ask.only.contains(g))).map(key).collect::<Vec<_>>(), limit.as_deref());

    // Who ran, one row an agent.
    let mut who: Vec<(f64, String)> = shown.iter().filter_map(|a| {
        let s = figure(&[a])?;
        let limit = if no_limit.contains(a.name.as_str()) { "no limit".to_owned() } else if s.unknown { "not known".to_owned() } else { nice(s.allowed) };
        let name = if ask.group == 2 { format!("<a href=\"{}\">{}</a>", ask.alone(&a.name), esc(&a.name)) } else { esc(&a.name) };
        (ask.group == 2 || s.running > 0.0 || s.allowed > 0.0).then(|| (s.running, format!("<tr><td>{name} <small>{}</small></td><td>{}</td><td>{limit}</td></tr>", esc(&if ask.group == 1 { a.project.clone() } else { a.family.clone() }), nice(s.running))))
    }).collect();
    who.sort_by(|a, b| b.0.total_cmp(&a.0));
    let table = format!(
        "<details{}><summary>{}</summary><table class=\"act who\"><tr><th>Agent</th><th>Running</th><th>Allowed</th></tr>{}</table></details>",
        if on.is_some() || !ask.only.is_empty() { " open" } else { "" }, if ask.group == 2 && ask.only.is_empty() { format!("All {} agents", who.len()) } else if who.len() == 1 { "1 agent".to_owned() } else { format!("{} agents", who.len()) }, who.iter().map(|w| w.1.as_str()).collect::<String>()
    );

    let read_back = shown.iter().flat_map(|a| a.halves.range(from..to)).filter(|(_, c)| c.read_back).map(|(at, _)| *at).max();
    let mut how = String::new();
    let _ = write!(how, "<li>A bar is the average of the one-minute samples in its {}. No bar means no sample. Agents that did not report are not counted.</li>", if step_s > HALF_HOUR_S { "two hours" } else { "half hour" });
    how.push_str("<li>The allowed line adds up each agent's own limit as it stood then, its own turn counted, also while the agent is paused.");
    if !no_limit.is_empty() {
        let _ = write!(how, " A limit of 100 or more is no real limit: {} is not in it.</li>", esc(&no_limit.iter().copied().collect::<Vec<_>>().join(", ")));
    } else {
        how.push_str("</li>");
    }
    if let Some(at) = read_back {
        let _ = write!(how, "<li>Until {} the record kept what an agent ran where that was more than its limit. Those limits are read back from the settings' history.</li>", esc(&look::moment_in(zone, (at + HALF_HOUR_S) as f64)));
    }
    how.push_str("<li>It does not show whether an account has credit left.</li><li>A press on a bar shows its time, a press on a name shows it alone, and the same press again takes it back. A press on the word allowed draws the limits as a line over the bars.</li>");
    format!("{head}{chart}<p class=\"moment\">{when} {answer}</p>{keys}{table}{said}<details><summary>How this is counted</summary><ul class=\"lines\">{how}</ul></details>")
}
