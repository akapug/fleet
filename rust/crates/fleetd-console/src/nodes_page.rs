//! A value nobody read (or whose reading is stale) says "not read" / "not read since …", never 0.

use crate::backing::PageData;
use crate::box_kpis::{self, BoxDetail, BoxEntry, BoxKpis, LoadErr, Tone};
use crate::decisions::owner_zone;
use crate::estate_readers::{card_trials, CardTrial};
use crate::look::{self, nice, Band, Ink, Layer, Track};
use crate::node_history::{History, Hold, Job, Window, STALE_S as HISTORY_STALE_S};
use crate::pages_b2::{arr_field, fopt, qenc, qv, sopt, sv, uopt};
use crate::render::esc;
use crate::settings::ConsoleSettings;
use crate::signed::{self, Column, SIGN_IN};
use fleetd_infra::time::{age_hm, now_epoch as now, Zone};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const ROUTE: &str = "/nodes";
pub(crate) const TABS: [(&str, &str); 3] = [("boxes", "Boxes"), ("queue", "Queue"), ("holds", "Holds")];
/// Every tab address the page answers.
const EVERY_TAB: [(&str, &str); 4] = [("boxes", "Boxes"), ("queue", "Queue"), ("holds", "Holds"), ("readings", "Readings")];
const RANGES: [(&str, f64); 4] = [("6h", 21_600.0), ("24h", 86_400.0), ("3d", 259_200.0), ("7d", 604_800.0)];
const RANGE_FIRST: usize = 1;
const SORTS: [(&str, bool); 4] = [("free", true), ("load", true), ("jobs", true), ("name", false)];
const GROUPS: [&str; 3] = ["kind", "project", "none"];
const TRACKS: [(&str, &str); 4] = [("cores", "Cores"), ("mem", "Memory"), ("jobs", "Jobs"), ("load", "Load")];
const KINDS: [&str; 4] = ["TEST", "BUILD", "LAND", "other"];
const KIND_COLORS: [&str; 4] = ["var(--c-other)", "var(--c-build)", "var(--c-land)", "var(--c-quiet)"];
const BUCKETS: usize = 240;
const MEM_HEADROOM: f64 = 1.25;
const MEM_TOP_FLOOR: f64 = 0.1;
const RANGE_MIN_S: f64 = 120.0;
const ROWS_MAX: usize = 15;

#[derive(Clone, PartialEq)]
struct View {
    tab: &'static str,
    sort: usize,
    down: bool,
    open: Vec<String>,
    range: usize,
    fixed: Option<(f64, f64)>,
    by: usize,
    show: [bool; 4],
    hide: Vec<String>,
    signed_in: bool,
}

impl View {
    fn read(query: &Map<String, Value>, names: &[String], now_s: f64, zone: &Zone) -> View {
        let place = |key: &str, words: &[&str], first: usize| words.iter().position(|w| *w == qv(query, key)).unwrap_or(first);
        let boxes = |key: &str| -> Vec<String> {
            let asked: Vec<&str> = qv(query, key).split(',').collect();
            names.iter().filter(|n| asked.contains(&n.as_str())).cloned().collect()
        };
        let sort = place("sort", &SORTS.map(|s| s.0), 0);
        let shown: Vec<&str> = qv(query, "show").split(',').collect();
        let show = TRACKS.map(|(key, _)| shown.contains(&key));
        let fixed = instant(qv(query, "from"), zone)
            .map(|from| (from, instant(qv(query, "to"), zone).unwrap_or(now_s)))
            .filter(|(from, to)| to - from >= RANGE_MIN_S);
        View {
            tab: look::tab_on(&EVERY_TAB, query),
            sort,
            down: match qv(query, "dir") { "asc" => false, "desc" => true, _ => SORTS[sort].1 },
            open: boxes("open"),
            range: place("range", &RANGES.map(|r| r.0), RANGE_FIRST),
            fixed,
            by: place("by", &GROUPS, 0),
            show: if show.contains(&true) { show } else { [true; 4] },
            hide: boxes("hide"),
            signed_in: false,
        }
    }

    fn asks(&self) -> Vec<(&'static str, String)> {
        let list = |names: &[String]| names.iter().map(|n| qenc(n)).collect::<Vec<_>>().join(",");
        let mut out = Vec::new();
        if self.sort != 0 { out.push(("sort", SORTS[self.sort].0.to_owned())); }
        if self.down != SORTS[self.sort].1 { out.push(("dir", if self.down { "desc" } else { "asc" }.to_owned())); }
        if !self.open.is_empty() { out.push(("open", list(&self.open))); }
        match self.fixed {
            Some((from, to)) => { out.push(("from", format!("{from:.0}"))); out.push(("to", format!("{to:.0}"))); }
            None if self.range != RANGE_FIRST => out.push(("range", RANGES[self.range].0.to_owned())),
            None => {}
        }
        if self.by != 0 { out.push(("by", GROUPS[self.by].to_owned())); }
        if self.show != [true; 4] {
            out.push(("show", TRACKS.iter().zip(self.show).filter(|(_, on)| *on).map(|(t, _)| t.0).collect::<Vec<_>>().join(",")));
        }
        if !self.hide.is_empty() { out.push(("hide", list(&self.hide))); }
        out
    }

    fn keep(&self) -> String { self.asks().iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&") }

    fn with(&self, change: impl FnOnce(&mut View)) -> String {
        let mut next = self.clone();
        change(&mut next);
        let tab = if next.tab == TABS[0].0 { String::new() } else { format!("tab={}", next.tab) };
        let ask = [tab, next.keep()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("&");
        esc(&if ask.is_empty() { ROUTE.to_owned() } else { format!("{ROUTE}?{ask}") })
    }

    fn window(&self, newest: f64, buckets: usize) -> Window {
        let (from, to) = self.fixed.unwrap_or((newest - RANGES[self.range].1, newest));
        Window { from, to, buckets }
    }
}

fn instant(s: &str, zone: &Zone) -> Option<f64> {
    if (9..=11).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) { return s.parse().ok(); }
    let wall = fleetd_infra::time::parse_ts_epoch(s).filter(|wall| *wall >= 0.0)? as i64;
    let guess = wall - zone.offset_at(wall);
    Some((wall - zone.offset_at(guess)) as f64)
}

fn field(epoch: f64, zone: &Zone) -> String {
    let at = epoch as i64;
    let local = at + zone.offset_at(at);
    let (y, m, d) = fleetd_infra::time::civil_from_days(local.div_euclid(86_400));
    let s = local.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}", s / 3600, s % 3600 / 60)
}

fn age(at: Option<f64>) -> String { at.map_or_else(|| "not read".into(), |at| age_hm(now() - at)) }
fn unread() -> String { "<em>not read</em>".into() }
fn said(v: Option<f64>) -> String { v.map_or_else(unread, nice) }

/// Whether a box in this state is down, here and on Home. MAINT is held on purpose; a VISITED computer is never probed, so
/// no reading of it is no sign that it is down.
pub(crate) fn is_down(state: &str) -> bool { !matches!(state, "UP" | "MAINT" | "VISITED") }

/// One box: fab's row and what the page works out of it.
struct Node<'a> { row: &'a Value, name: &'a str, state: &'a str }

impl<'a> Node<'a> {
    fn new(row: &'a Value) -> Self { Node { row, name: sv(row, "host"), state: sv(row, "state") } }
    fn up(&self) -> bool { self.state == "UP" }
    fn free(&self) -> Option<f64> { fopt(&self.row["free"], "cores") }
    fn budget(&self) -> Option<f64> { fopt(self.row, "budget_cores").filter(|b| *b > 0.0) }
    fn running(&self, key: &str) -> Option<f64> { fopt(&self.row["running"], key) }
    fn load(&self) -> Option<f64> { let l = &self.row["probe"]["load"]; l.as_f64().or_else(|| l.as_str()?.parse().ok()) }
    fn threads(&self) -> Option<f64> { fopt(self.row, "online_cpus").or_else(|| fopt(self.row, "threads")).filter(|n| *n > 0.0) }
    fn load_pct(&self) -> Option<f64> { Some(self.load()? / self.threads()? * 100.0) }
    fn holds(&self) -> &'a [Value] { arr_field(self.row, "holds") }
}

fn in_order<'a>(nodes: &[Node<'a>], view: &View) -> Vec<Node<'a>> {
    let value = |n: &Node| match view.sort { 0 => n.free(), 1 => n.load_pct().or_else(|| n.load()), 2 => n.running("jobs"), _ => None };
    let mut out: Vec<Node> = nodes.iter().map(|n| Node::new(n.row)).collect();
    out.sort_by(|a, b| {
        let by_name = a.name.cmp(b.name);
        if view.sort == 3 { return if view.down { by_name.reverse() } else { by_name }; }
        match (value(a), value(b)) {
            (Some(x), Some(y)) => (if view.down { y.total_cmp(&x) } else { x.total_cmp(&y) }).then(by_name),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => by_name,
        }
    });
    out
}

fn history_name<'h>(n: &Node, nodes: &[Node], h: &'h History) -> Option<(&'h str, bool)> {
    let known = |name: &str| h.jobs.contains_key(name) || h.samples.get(name).is_some_and(|s| !s.is_empty());
    let named = |name: &str| h.nodes.get_key_value(name).map(|(k, _)| k.as_str()).filter(|k| known(k));
    if let Some(name) = named(n.name).or_else(|| named(sv(n.row, "also"))) { return Some((name, false)); }
    let (threads, ram) = (fopt(n.row, "threads")?, fopt(&n.row["ram"], "total_gb")?);
    if sv(n.row, "also").is_empty() { return None; }
    let mut alike = h.nodes.iter().filter(|(name, f)| f.threads == Some(threads) && f.ram_gb == Some(ram) && known(name) && !nodes.iter().any(|o| o.name == name.as_str()));
    match (alike.next(), alike.next()) { (Some((name, _)), None) => Some((name, true)), _ => None }
}

fn in_use(n: &Node, nodes: &[Node], h: Option<&History>) -> (Option<f64>, u64) {
    let counted = h.and_then(|h| h.samples.get(history_name(n, nodes, h)?.0)?.iter().rev().find_map(|s| Some((s.t, s.used_cores?))))
        .filter(|(t, _)| now() - t <= HISTORY_STALE_S).map(|(_, used)| f64::from(used));
    match counted { Some(used) => (Some(used), 0), None => (n.running("busy_cores"), uopt(&n.row["running"], "busy_unread").unwrap_or(0)) }
}

struct Colouring<'h> { names: Vec<String>, colors: Vec<&'static str>, of: Box<dyn Fn(&Job) -> usize + 'h> }

fn colouring<'h>(view: &View, h: &'h History, w: &Window) -> Colouring<'h> {
    match GROUPS[view.by] {
        "project" => {
            let ran = h.jobs.values().flatten().filter(|j| w.overlap(j.start, j.end) > 0.0);
            let mut names: Vec<String> = ran.map(|j| crate::activity_lanes::project_name(h.projects.get(usize::from(j.project)).map_or("", String::as_str)))
                .collect::<BTreeSet<_>>().into_iter().collect();
            if names.is_empty() { names.push("no project".into()); }
            let colors = crate::activity_lanes::project_colours(&names);
            let at: BTreeMap<String, usize> = names.iter().enumerate().map(|(i, n)| (n.clone(), i)).collect();
            Colouring { names, colors, of: Box::new(move |j| {
                let name = crate::activity_lanes::project_name(h.projects.get(usize::from(j.project)).map_or("", String::as_str));
                at.get(&name).copied().unwrap_or(0)
            }) }
        }
        "none" => Colouring { names: vec!["claimed".into()], colors: vec![KIND_COLORS[1]], of: Box::new(|_| 0) },
        _ => {
            let of: Vec<usize> = h.kinds.iter().map(|k| KINDS.iter().position(|w| w == k).unwrap_or(KINDS.len() - 1)).collect();
            Colouring { names: KINDS.map(|k| k.to_lowercase()).to_vec(), colors: KIND_COLORS.to_vec(), of: Box::new(move |j| of.get(usize::from(j.kind)).copied().unwrap_or(KINDS.len() - 1)) }
        }
    }
}

fn fills(h: &History, w: &Window, jobs: &[&Job], c: &Colouring, value: impl Fn(&Job) -> f32) -> Vec<Layer> {
    let mut out: Vec<Layer> = h.stack(w, jobs, c.names.len(), value, &c.of).into_iter().enumerate()
        .map(|(i, values)| Layer { label: c.names[i].clone(), said: String::new(), color: c.colors[i.min(c.colors.len() - 1)], ink: Ink::Fill, values }).collect();
    out.retain(|l| l.values.iter().any(|v| v.is_some_and(|v| v > 0.0)));
    out
}

fn line(label: &str, said: String, color: &'static str, ink: Ink, values: Vec<Option<f64>>) -> Layer { Layer { label: label.into(), said, color, ink, values } }
fn last(values: &[Option<f64>]) -> Option<f64> { values.iter().rev().copied().flatten().next() }
fn total(layers: &[Layer], i: usize) -> f64 { layers.iter().filter_map(|l| l.values.get(i).copied().flatten()).sum() }
fn past_reason(x: &Hold, signed_in: bool) -> Option<&str> { (!x.reason.is_empty()).then_some(if signed_in { x.reason.as_str() } else { SIGN_IN }) }

fn bands(h: &History, w: &Window, name: &str, signed_in: bool) -> Vec<Band> {
    let place = |t: f64| ((t - w.from) / (w.to - w.from)).clamp(0.0, 1.0);
    let of = |list: &[Hold], idle: bool| -> Vec<Band> {
        list.iter().filter(|x| x.node == name && w.overlap(x.start, x.end) > 0.0)
            .map(|x| {
                let held = if !signed_in { "held; sign in to see by whom".to_owned() }
                    else { format!("held by {}: {}", if x.holder.starts_with("prn_") { "an account with no name here" } else { &x.holder }, past_reason(x, signed_in).unwrap_or("no reason given")) };
                Band { from: place(x.start), to: place(x.end), idle, why: format!("{}{held}", if idle { "idle while " } else { "" }) }
            }).collect()
    };
    let mut out = of(&h.holds, false);
    out.extend(of(&h.held_idle, true));
    out
}

struct Opened<'a> { n: &'a Node<'a>, name: &'a str, guessed: bool, h: &'a History, w: &'a Window, c: &'a Colouring<'a>, view: &'a View, zone: &'a Zone }

fn opened(o: Opened<'_>) -> String {
    let Opened { n, name, guessed, h, w, c, view, zone } = o;
    let jobs: Vec<&Job> = h.jobs_of(name).iter().filter(|j| w.overlap(j.start, j.end) > 0.0).collect();
    let bands = bands(h, w, name, view.signed_in);
    let mut tracks = String::new();
    let mut draw = |name: &str, top: f64, layers: &[Layer]| {
        tracks.push_str(&if layers.iter().all(|l| l.values.iter().all(Option::is_none)) {
            format!("<div class=\"track\"><div class=\"says\"><h4>{}</h4></div><p class=\"sub\">no reading in this range</p></div>", esc(name))
        } else { look::track(&Track { name, top, from: w.from, to: w.to, layers, bands: &bands }) });
    };
    let gb = |v: Option<f64>| v.map_or_else(|| "not read".into(), |v| format!("{} GB", nice(v)));
    let plain = |v: Option<f64>| v.map_or_else(|| "not read".into(), nice);

    let mut cores = fills(h, w, &jobs, c, |j| j.claimed);
    let sums: Vec<f64> = (0..w.buckets).map(|i| total(&cores, i)).collect();
    let (mean, peak) = (sums.iter().sum::<f64>() / w.buckets as f64, sums.iter().copied().fold(0.0, f64::max));
    if view.show[0] {
        let (cap, limit) = h.capacity(w, name);
        let used = h.sampled(w, name, |s| s.used_cores);
        let over = cap.iter().zip(&limit).any(|(c, l)| l > c);
        let then = match (last(&cap), n.budget()) { (Some(then), Some(now_b)) if then != now_b => format!("{} now, {} at the last placement", nice(now_b), nice(then)), (_, now_b) => plain(now_b) };
        cores.push(line("capacity", then, "var(--mut)", Ink::Line, cap));
        if over { cores.push(line("claim limit", plain(last(&limit)), "var(--mut)", Ink::Dash, limit)); }
        cores.push(line("used", plain(last(&used)), "var(--fg)", Ink::Line, used));
        draw("Cores", n.budget().unwrap_or(1.0), &cores);
    }
    if view.show[1] {
        let mut mem = fills(h, w, &jobs, c, |j| j.mem_gb);
        let total_gb = fopt(&n.row["ram"], "total_gb").or_else(|| h.nodes.get(name).and_then(|f| f.ram_gb)).filter(|g| *g > 0.0);
        let (in_use_s, used) = (h.sampled(w, name, |s| s.ram_gb), h.metered(w, &jobs, |j| j.used_mem_gb));
        let high = (0..w.buckets).map(|i| total(&mem, i).max(in_use_s[i].unwrap_or(0.0))).fold(1.0, f64::max);
        let asked = high * MEM_HEADROOM;
        let top = total_gb.map_or(asked, |t| t.min(asked.max(t * MEM_TOP_FLOOR)));
        mem.push(line("in use on the box", gb(last(&in_use_s)), "var(--mut)", Ink::Line, in_use_s));
        if last(&used).is_some() { mem.push(line("used by metered jobs", gb(last(&used)), "var(--fg)", Ink::Line, used)); }
        draw(&format!("Memory, {}", total_gb.map_or_else(|| "size not read".into(), |t| format!("{} GB", nice(t)))), top, &mem);
    }
    if view.show[2] {
        let count = h.stack(w, &jobs, 1, |_| 1.0, |_| 0).remove(0);
        let most = count.iter().copied().flatten().fold(0.0, f64::max);
        draw("Jobs", 1.0, &[line("running", format!("{}, most {}", plain(last(&count)), nice(most)), "var(--accent)", Ink::Line, count)]);
    }
    if view.show[3] {
        let (load, gpu) = (h.sampled(w, name, |s| s.load_pct), h.sampled(w, name, |s| s.gpu_pct));
        let percent = |v: &[Option<f64>]| last(v).map_or_else(|| "not read".into(), |v| format!("{v:.0}%"));
        let mut layers = vec![line("of its threads", percent(&load), "var(--fg)", Ink::Line, load)];
        if gpu.iter().any(|v| v.is_some_and(|v| v > 0.0)) { layers.push(line("graphics card busy", percent(&gpu), "var(--c-hub)", Ink::Line, gpu)); }
        layers.push(line("100%", String::new(), "var(--line2)", Ink::Dash, vec![Some(100.0); w.buckets]));
        if layers[0].values.iter().chain(layers.get(1).filter(|l| l.ink == Ink::Line).into_iter().flat_map(|l| &l.values)).all(Option::is_none) { layers.clear(); }
        draw("Load, %", 100.0, &layers);
    }

    let (mut used_s, mut claimed_s, mut metered) = (0.0, 0.0, 0);
    for j in &jobs { if let Some(used) = j.used_cores { let s = w.overlap(j.start, j.end); used_s += f64::from(used) * s; claimed_s += f64::from(j.claimed) * s; metered += 1; } }
    let idle: f64 = h.held_idle.iter().filter(|x| x.node == name).map(|x| w.overlap(x.start, x.end)).sum();
    let mut facts = format!("<b>{}</b> jobs · claimed <b>{}</b> cores on average, <b>{}</b> at most", jobs.len(), nice(mean), nice(peak));
    if claimed_s > 0.0 { let _ = write!(facts, " · used <b>{:.0}%</b> of what it claimed ({metered} metered jobs, {} of {} core-hours)", used_s / claimed_s * 100.0, nice(used_s / 3600.0), nice(claimed_s / 3600.0)); }
    else { facts.push_str(" · no metered job in this range"); }
    if idle > 0.0 { let _ = write!(facts, " · <b class=\"hot\">held but idle {} h</b>", nice(idle / 3600.0)); }
    let _ = write!(facts, " · {} threads", n.threads().map_or_else(|| "not read".into(), nice));
    if guessed { let _ = write!(facts, " · the history calls this machine {}, matched by its threads and memory", esc(name)); }
    format!("<p class=\"sub\">{facts} · <a href=\"{}\">close charts</a> · <a href=\"{}\">hide this box</a></p>{tracks}{}",
        view.with(|v| v.open.retain(|o| o != n.name)),
        view.with(|v| { v.open.retain(|o| o != n.name); v.hide.push(n.name.to_owned()); }),
        look::span_axis(w.from, w.to, zone))
}

fn controls(view: &View, w: Option<&Window>, names: &[String], zone: &Zone) -> String {
    let mut out = String::from("<div class=\"ctl\"><span>Range");
    for (i, (word, _)) in RANGES.iter().enumerate() { out.push_str(&look::choice(view.fixed.is_none() && view.range == i, &view.with(|v| { v.range = i; v.fixed = None; }), word)); }
    if let Some(abbr) = w.map(|w| zone.abbr_at(w.to as i64)).filter(|a| !a.is_empty()) {
        let _ = write!(out, " <small>({})</small>", esc(&abbr));
    }
    out.push_str("</span>");
    if let Some(w) = w {
        let _ = write!(out, "<details class=\"stretch\"{}><summary>Other dates</summary><form method=\"get\" action=\"{ROUTE}\">", if view.fixed.is_some() { " open" } else { "" });
        for (k, v) in view.asks().iter().filter(|(k, _)| !matches!(*k, "from" | "to" | "range")) {
            let v = if matches!(*k, "open" | "hide") { if *k == "open" { view.open.join(",") } else { view.hide.join(",") } } else { v.clone() };
            let _ = write!(out, "<input type=\"hidden\" name=\"{k}\" value=\"{}\">", esc(&v));
        }
        let _ = write!(out, "<label>from <input type=\"datetime-local\" name=\"from\" value=\"{}\"></label><label>to <input type=\"datetime-local\" name=\"to\" value=\"{}\"></label><button>Show</button></form></details>", field(w.from, zone), field(w.to, zone));
    }
    out.push_str("<span>Colour by");
    for (i, word) in GROUPS.iter().enumerate() { out.push_str(&look::choice(view.by == i, &view.with(|v| v.by = i), word)); }
    out.push_str("</span><span>");
    if !view.open.is_empty() {
        out.push_str("Charts");
        for (i, (_, word)) in TRACKS.iter().enumerate() {
            let next = view.with(|v| { v.show[i] = !v.show[i]; if v.show == [false; 4] { v.show = [true; 4]; } });
            let _ = write!(out, "<a class=\"{}\" href=\"{next}\" title=\"{}\">{word}</a>", if view.show[i] { "on" } else { "off" }, if view.show[i] { "shown; press to leave it out" } else { "left out; press to show it" });
        }
        let _ = write!(out, "<a href=\"{}\">close all</a>", view.with(|v| v.open.clear()));
    }
    if view.open.len() + view.hide.len() < names.len() {
        let _ = write!(out, "<a href=\"{}\">open all</a>", view.with(|v| v.open = names.iter().filter(|n| !v.hide.iter().any(|h| h == *n)).cloned().collect()));
    }
    for name in &view.hide { let _ = write!(out, "<a href=\"{}\">show {}</a>", view.with(|v| v.hide.retain(|h| h != name)), esc(name)); }
    out + "</span></div>"
}

pub(crate) const PUTTING_TO_SLEEP: &str = "being put to sleep";

fn power_change(reason: &str) -> Option<&'static str> {
    let record = reason.strip_prefix("node-power:")?;
    let mode = serde_json::from_str::<Value>(record).ok();
    Some(match mode.as_ref().map(|m| sv(m, "mode")) {
        Some("down") => "powered off on purpose; it stays out until it is powered on",
        Some("sleep") => PUTTING_TO_SLEEP,
        _ => "its power is being changed",
    })
}

pub(crate) fn held_power(row: &Value) -> Option<&'static str> {
    Node::new(row).holds().iter().find_map(|h| power_change(sv(h, "reason")))
}

fn node_press(n: &Node) -> String {
    let freeable = n.holds().iter().any(|h| matches!(sv(h, "source"), "maint" | "red"));
    let down = n.up() && n.row["power_bound"].as_bool() != Some(false);
    if !freeable && !down { return String::new(); }
    let reason = n.holds().iter()
        .find(|h| sv(h, "source") == "maint")
        .or_else(|| n.holds().iter().find(|h| sv(h, "source") == "red"))
        .map(|h| sv(h, "reason"))
        .filter(|r| !r.is_empty());
    let mut fixed = serde_json::json!({"node": n.name});
    if let Some(reason) = reason { fixed["reason"] = serde_json::json!(reason); }
    let mut out = crate::press::form("/api/owner/node", &format!("node:{}", n.name), &fixed);
    if n.holds().iter().any(|h| power_change(sv(h, "reason")).is_some()) {
        out.push_str(r#"<button name="action" value="up" data-busy="Powering on…">Power on</button>"#);
    } else if freeable {
        out.push_str(r#"<button name="action" value="free" data-busy="Freeing…">Free</button>"#);
    }
    if down {
        let _ = write!(out, r#"<button name="action" value="down" class="risky" data-ask="Power {} off? It takes no work until Power on is pressed here." data-busy="Powering off…">Down</button>"#, esc(n.name));
    }
    out + crate::press::END
}

/// Format seconds cleanly for wait KPIs: "18s", "1m50s", "3m", "1h12m".
fn fmt_secs(s: f64) -> String { crate::land_flow::fmt_wait(s.max(0.0).round() as u64) }

/// Format core-hours with 2 decimals when needed (e.g. 1.26, 0.48) or concise `nice` (e.g. 0.5).
fn fmt_ch(v: f64) -> String {
    if v.abs() < 10.0 && ((v * 100.0).round() as i64).abs() % 10 != 0 {
        format!("{v:.2}")
    } else {
        nice(v)
    }
}

/// Arrow and magnitude explicitly saying "than yesterday". Colour follows the GOAL first: a reading
/// inside its goal is never red, however it moved. Only a reading outside its goal (or with no goal
/// read) is coloured by good vs bad (`higher_is_better`), never by up vs down.
#[allow(clippy::too_many_arguments)]
fn delta_arrow_html(
    delta: Option<f64>,
    val: Option<f64>,
    prev: Option<f64>,
    eps: f64,
    better: Option<&str>,
    default_higher_better: bool,
    goal: Option<f64>,
    want_lower: bool,
    fmt: impl Fn(f64) -> String,
) -> String {
    let d = delta.or_else(|| Some(val? - prev?));
    let Some(d) = d.filter(|v| v.is_finite()) else { return String::new() };
    if d.abs() <= eps {
        return "<span>→ same as yesterday</span>".into();
    }
    let higher_is_better = match better.map(str::trim) {
        Some("higher") => true,
        Some("lower") => false,
        _ => default_higher_better,
    };
    let good = if higher_is_better { d > 0.0 } else { d < 0.0 };
    // Inside the goal first: 15 s against a "Goal ≤ 30s" is not red just because it rose.
    let in_goal = goal.filter(|g| g.is_finite()).zip(val.filter(|v| v.is_finite())).is_some_and(|(g, v)| if want_lower { v <= g } else { v >= g });
    let cls = if good { "delta-good" } else if in_goal { "delta-neutral" } else { "delta-bad" };
    let arrow = if d > 0.0 { "↑" } else { "↓" };
    format!("<span class=\"{cls}\">{arrow} {} than yesterday</span>", esc(&fmt(d.abs())))
}

/// Format `YYYY-MM-DD` as plain `"Dec 28"`, falling back to the raw string if unrecognized.
fn fmt_short_day(s: &str) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let mut parts = s.trim().split('-');
    let (_y, m, d) = match (parts.next(), parts.next().and_then(|v| v.parse::<usize>().ok()), parts.next().and_then(|v| v.parse::<u32>().ok()), parts.next()) {
        (Some(y), Some(m), Some(d), None) if (1..=12).contains(&m) && (1..=31).contains(&d) => (y, m, d),
        _ => return s.trim().to_owned(),
    };
    format!("{} {d}", MONTHS[m - 1])
}

/// Small 7-day SVG sparkline with optional dashed goal mark; gaps (`None`) break the line rather than dropping to 0.
/// Anchored at 0 when readings are non-negative so modest variations do not swing wildly around the middle.
fn kpi_spark_svg(points: &[Option<f64>], goal: Option<f64>, label: &str) -> String {
    let mut vals: Vec<f64> = points.iter().copied().flatten().filter(|v| v.is_finite()).collect();
    if let Some(g) = goal.filter(|v| v.is_finite()) { vals.push(g); }
    let (min_v, max_v) = match (vals.iter().copied().reduce(f64::min), vals.iter().copied().reduce(f64::max)) {
        (Some(lo), Some(hi)) => {
            let floor = if lo >= 0.0 { 0.0 } else { lo - ((hi - lo) * 0.12).max(0.5) };
            let ceil = hi + ((hi - floor) * 0.12).max(0.5);
            (floor, ceil)
        }
        _ => return format!("<svg class=\"kpi-spark\" viewBox=\"0 0 100 26\" role=\"img\" aria-label=\"{}\"></svg>", esc(label)),
    };
    let span = (max_v - min_v).max(f64::MIN_POSITIVE);
    let y = |v: f64| (24.0 - ((v - min_v) / span) * 21.0).clamp(2.0, 24.0);
    let n = points.len().max(1);
    let x = |i: usize| if n == 1 { 50.0 } else { 2.0 + (i as f64 / (n - 1) as f64) * 96.0 };

    let mut out = format!("<svg class=\"kpi-spark\" viewBox=\"0 0 100 26\" preserveAspectRatio=\"none\" role=\"img\" aria-label=\"{}\">", esc(label));
    if let Some(g) = goal.filter(|v| v.is_finite()) {
        let _ = write!(out, "<line class=\"kpi-goal-line\" x1=\"0\" x2=\"100\" y1=\"{:.1}\" y2=\"{:.1}\"/>", y(g), y(g));
    }
    let mut d = String::new();
    let mut pen = false;
    let mut last_pt: Option<(f64, f64)> = None;
    for (i, pt) in points.iter().enumerate() {
        match pt.filter(|v| v.is_finite()) {
            Some(v) => {
                let (px, py) = (x(i), y(v));
                let _ = write!(d, "{}{px:.1} {py:.1}", if pen { "L" } else { "M" });
                pen = true;
                last_pt = Some((px, py));
            }
            None => { pen = false; }
        }
    }
    if !d.is_empty() { let _ = write!(out, "<path class=\"kpi-line\" fill=\"none\" d=\"{d}\"/>"); }
    if let Some((lx, ly)) = last_pt { let _ = write!(out, "<circle class=\"kpi-dot\" cx=\"{lx:.1}\" cy=\"{ly:.1}\" r=\"2.2\"/>"); }
    out.push_str("</svg>");
    out
}

fn kpi_card(title: &str, value_html: &str, delta_html: &str, goal_text: &str, spark: &str, tone: Tone, why: Option<&str>, note: Option<&str>) -> String {
    let mut out = format!("<article class=\"kpi {}\"><h3 class=\"kpi-title\">{}</h3><div class=\"kpi-val\">{value_html}</div>", tone.class(), esc(title));
    if !delta_html.is_empty() || !goal_text.is_empty() {
        let _ = write!(out, "<div class=\"kpi-meta\">{delta_html}<span>{}</span></div>", esc(goal_text));
    }
    out.push_str(spark);
    if let Some(note) = note.filter(|s| !s.is_empty()) {
        let _ = write!(out, "<p class=\"kpi-note\">{}</p>", esc(note));
    }
    if tone == Tone::Red {
        if let Some(why) = why.filter(|s| !s.trim().is_empty()) {
            let _ = write!(out, "<p class=\"kpi-why\">{}</p>", esc(why));
        }
    }
    out.push_str("</article>");
    out
}

/// The five big KPI cards at the top of `/nodes` (plain wording, no jargon).
fn kpi_strip(kpis: &Result<std::sync::Arc<BoxKpis>, LoadErr>, now_s: f64) -> String {
    let (doc, whole_stale, whole_age) = match kpis {
        Ok(d) => (Some(&**d), d.is_stale(now_s), Some(d.age_s(now_s))),
        Err(_) => (None, false, None),
    };
    let mut out = String::new();
    if let (true, Some(age_s)) = (whole_stale, whole_age) {
        let _ = write!(out, "<p class=\"notice warn\">Box KPIs were not read since {} ago.</p>", esc(&age_hm(age_s)));
    }
    out.push_str("<section class=\"kpis\" aria-label=\"Box KPIs\">");

    // 1. Busy now, percent of all threads
    let c1 = if let Some(d) = doc {
        let k = &d.kpis.busy_now;
        let k_stale_s = k.stale_s.or_else(|| k.read_at.map(|at| (now_s - at).max(0.0)));
        let is_stale = whole_stale || k_stale_s.is_some_and(|s| s > d.stale_after_s) || k.value_pct.is_none();
        let (val_html, tone) = if is_stale {
            let msg = k_stale_s.or(whole_age).map_or_else(|| "not read".into(), |s| format!("not read since {} ago", age_hm(s)));
            (format!("<em>{}</em>", esc(&msg)), Tone::Amber)
        } else {
            let v = k.value_pct.unwrap();
            let sub = match (k.used_threads, k.total_threads) {
                (Some(u), Some(t)) if t > 0.0 => format!(" <small class=\"kpi-pair\">{} of {}t</small>", nice(u), nice(t)),
                _ => String::new(),
            };
            (format!("{v:.0}%{sub}"), Tone::from_str_opt(k.status.as_deref()))
        };
        let delta = if is_stale { String::new() } else { delta_arrow_html(k.delta_pct, k.value_pct, k.yesterday_pct, 0.4, k.better.as_deref(), true, k.goal_pct, false, |v| format!("{} pt", nice(v))) };
        let goal_txt = k.goal_pct.map_or_else(String::new, |g| format!("Goal {}%", nice(g)));
        let spark = kpi_spark_svg(&k.spark_7d, k.goal_pct, "Busy now, 7 days");
        kpi_card("Busy now, percent of all threads", &val_html, &delta, &goal_txt, &spark, tone, k.why.as_deref(), None)
    } else {
        kpi_card("Busy now, percent of all threads", &unread(), "", "", &kpi_spark_svg(&[], None, "Busy now, 7 days"), Tone::Neutral, None, None)
    };
    out.push_str(&c1);

    // 2. Idle while work waited, percent of the last 24 h (climbs stale > 3h)
    let c2 = if let Some(d) = doc {
        let k = &d.kpis.idle_while_waited;
        let goal = k.goal_pct.unwrap_or(5.0);
        let climb_age = k.at.or(Some(d.generated_at)).map(|at| (now_s - at).max(0.0));
        let climb_stale = climb_age.is_some_and(|s| s > box_kpis::CLIMB_STALE_3H_S);
        let (val_html, tone, why) = if climb_stale {
            (format!("<em>not read since {} ago</em>", esc(&age_hm(climb_age.unwrap()))), Tone::Amber, None)
        } else {
            let tone = if k.value_pct.is_none() { Tone::Neutral } else { Tone::from_str_opt(k.status.as_deref()) };
            let fallback_why = (tone == Tone::Red).then(|| format!("Over {}% of threads sat idle while work waited.", nice(k.red_at.unwrap_or(20.0))));
            (k.value_pct.map_or_else(unread, |v| format!("{}%", nice(v))), tone, k.why.clone().or(fallback_why))
        };
        let delta = if climb_stale { String::new() } else { delta_arrow_html(k.delta_pct, k.value_pct, k.yesterday_pct, 0.4, k.better.as_deref(), false, Some(goal), true, |v| format!("{} pt", nice(v))) };
        let spark = kpi_spark_svg(&k.spark_7d, Some(goal), "Idle while work waited, 7 days");
        kpi_card("Idle while work waited, percent of the last 24 h", &val_html, &delta, &format!("Goal ≤ {}%", nice(goal)), &spark, tone, why.as_deref(), None)
    } else {
        kpi_card("Idle while work waited, percent of the last 24 h", &unread(), "", "Goal ≤ 5%", &kpi_spark_svg(&[], Some(5.0), "Idle while work waited, 7 days"), Tone::Neutral, None, None)
    };
    out.push_str(&c2);

    // 3. Typical wait, and one in ten waits longer than
    let c3 = if let Some(age_s) = whole_age.filter(|_| whole_stale) {
        let val = format!("<em>not read since {} ago</em>", esc(&age_hm(age_s)));
        kpi_card("Typical wait, and one in ten waits longer than", &val, "", "Goal ≤ 30s / 3m", &kpi_spark_svg(&[], Some(30.0), "Typical wait, 7 days"), Tone::Amber, None, None)
    } else if let Some(d) = doc {
        let k = &d.kpis.wait_1h;
        let (gp50, gp90) = (k.goal_p50().unwrap_or(30.0), k.goal_p90_s.unwrap_or(180.0));
        let p50 = k.p50();
        let val_html = match (p50, k.p90_s) {
            (Some(p50), Some(p90)) => format!("{} <small class=\"kpi-pair\">1 in 10 &gt; {}</small>", esc(&fmt_secs(p50)), esc(&fmt_secs(p90))),
            (Some(p50), None) => esc(&fmt_secs(p50)),
            (None, Some(p90)) => format!("{} <small class=\"kpi-pair\">1 in 10 &gt; {}</small>", unread(), esc(&fmt_secs(p90))),
            (None, None) => unread(),
        };
        let tone = if p50.is_none() && k.p90_s.is_none() { Tone::Neutral } else { Tone::from_str_opt(k.status.as_deref()) };
        let fallback_why = (tone == Tone::Red).then(|| format!("One in ten jobs waited over {}.", fmt_secs(k.red_p90_s.unwrap_or(600.0))));
        let why = k.why.clone().or(fallback_why);
        let delta = delta_arrow_html(k.delta_p50_s, p50, k.yesterday_p50_s, 0.9, k.better.as_deref(), false, Some(gp50), true, fmt_secs);
        let spark = kpi_spark_svg(k.spark(), Some(gp50), "Typical wait, 7 days");
        kpi_card("Typical wait, and one in ten waits longer than", &val_html, &delta, &format!("Goal ≤ {} / {}", fmt_secs(gp50), fmt_secs(gp90)), &spark, tone, why.as_deref(), None)
    } else {
        kpi_card("Typical wait, and one in ten waits longer than", &unread(), "", "Goal ≤ 30s / 3m", &kpi_spark_svg(&[], Some(30.0), "Typical wait, 7 days"), Tone::Neutral, None, None)
    };
    out.push_str(&c3);

    // 4. Core-hours a landed change (climbs stale > 3h)
    let c4 = if let Some(d) = doc {
        let k = &d.kpis.core_hours_per_land;
        let goal = k.goal.unwrap_or(0.5);
        let climb_age = k.at.or(Some(d.generated_at)).map(|at| (now_s - at).max(0.0));
        let climb_stale = climb_age.is_some_and(|s| s > box_kpis::CLIMB_STALE_3H_S);
        let (val_html, tone, why) = if climb_stale {
            (format!("<em>not read since {} ago</em>", esc(&age_hm(climb_age.unwrap()))), Tone::Amber, None)
        } else {
            let tone = if k.value.is_none() { Tone::Neutral } else { Tone::from_str_opt(k.status.as_deref()) };
            let fallback_why = (tone == Tone::Red).then(|| format!("Over {} core-hours per landed change.", fmt_ch(k.red_at.unwrap_or(2.0))));
            (k.value.map_or_else(unread, |v| esc(&fmt_ch(v))), tone, k.why.clone().or(fallback_why))
        };
        let delta = if climb_stale { String::new() } else { delta_arrow_html(k.delta, k.value, k.yesterday, 0.01, k.better.as_deref(), false, Some(goal), true, fmt_ch) };
        let spark = kpi_spark_svg(&k.spark_7d, Some(goal), "Core-hours a landed change, 7 days");
        kpi_card("Core-hours a landed change", &val_html, &delta, &format!("Goal ≤ {}", fmt_ch(goal)), &spark, tone, why.as_deref(), None)
    } else {
        kpi_card("Core-hours a landed change", &unread(), "", "Goal ≤ 0.5", &kpi_spark_svg(&[], Some(0.5), "Core-hours a landed change, 7 days"), Tone::Neutral, None, None)
    };
    out.push_str(&c4);

    // 5. Written to drives a landed change, and days left on the worst drive (climbs stale > 3d)
    let c5 = if let Some(d) = doc {
        let k = &d.kpis.drive_wear;
        let (goal_gb, goal_days) = (k.goal_gb_per_land.unwrap_or(5.6), k.goal_days_left.unwrap_or(90.0));
        let climb_age = k.reading_at().or(Some(d.generated_at)).map(|at| (now_s - at).max(0.0));
        let climb_stale = climb_age.is_some_and(|s| s > box_kpis::CLIMB_STALE_3D_S);
        let gb = k.gb();
        let gb_part = if climb_stale {
            format!("<em>not read since {} ago</em>", esc(&age_hm(climb_age.unwrap())))
        } else {
            gb.map_or_else(unread, |v| format!("{} GB", nice(v)))
        };
        let days_part = match (k.worst_days().filter(|_| !climb_stale), k.worst_label()) {
            _ if climb_stale => String::new(),
            (Some(days), Some(lbl)) => format!(" <small class=\"kpi-pair\">{}d left ({})</small>", nice(days), esc(&lbl)),
            (Some(days), None) => format!(" <small class=\"kpi-pair\">{}d left</small>", nice(days)),
            (None, _) => " <small class=\"kpi-pair\">drive days not read</small>".into(),
        };
        let note = match (
            k.latest_day.as_deref().filter(|l| !l.trim().is_empty()),
            k.pending_day.as_deref().filter(|p| !p.trim().is_empty()),
        ) {
            (Some(latest), Some(pend)) => Some(format!("{} ({} pending)", fmt_short_day(latest), fmt_short_day(pend))),
            (Some(latest), None) => Some(fmt_short_day(latest)),
            (None, Some(pend)) => Some(format!("{} pending", fmt_short_day(pend))),
            (None, None) => None,
        };
        let tone = if climb_stale {
            Tone::Amber
        } else if gb.is_none() && k.worst_days().is_none() {
            Tone::Neutral
        } else {
            Tone::from_str_opt(k.status.as_deref())
        };
        let fallback_why = (tone == Tone::Red).then(|| format!("Worst drive has under {} days left or write wear is high.", nice(goal_days)));
        let why = k.why.clone().or(fallback_why);
        let delta = if climb_stale { String::new() } else { delta_arrow_html(k.delta_gb_per_land, gb, k.yesterday_gb_per_land, 0.09, k.better.as_deref(), false, Some(goal_gb), true, |v| format!("{} GB", nice(v))) };
        let spark = kpi_spark_svg(&k.spark_7d, Some(goal_gb), "Written to drives a landed change, 7 days");
        kpi_card("Written to drives a landed change, and days left on the worst drive", &format!("{gb_part}{days_part}"), &delta, &format!("Goal ≤ {} GB · ≥ {}d", nice(goal_gb), nice(goal_days)), &spark, tone, why.as_deref(), note.as_deref())
    } else {
        kpi_card("Written to drives a landed change, and days left on the worst drive", &unread(), "", "Goal ≤ 5.6 GB · ≥ 90d", &kpi_spark_svg(&[], Some(5.6), "Written to drives a landed change, 7 days"), Tone::Neutral, None, None)
    };
    out.push_str(&c5);
    out.push_str("</section>");
    out
}

/// Plain words for a box whose places are all promised: the ACTUAL idle share of this box,
/// computed from its real reading, never a fixed "half" or "part".
fn booked_full_words(busy_pct: f64) -> String {
    format!("all its places are promised, {:.0}% of it idle", (100.0 - busy_pct).clamp(0.0, 100.0))
}

/// What the fab queue says about a BUILD box. Only a build box may carry these words: the queue is
/// build jobs, so a machine that is not one of them (hub/local, a visited laptop) has no room to
/// offer and no jobs to wait for.
fn queued_words(build_box: bool, queued_now: Option<u64>) -> &'static str {
    if !build_box { return "not a build box"; }
    match queued_now {
        None => "queue not read",
        Some(0) => "nothing to do",
        Some(_) => "has room while jobs wait",
    }
}

fn resolve_holds_back(
    raw: Option<&str>,
    state: &str,
    busy_pct: f64,
    threads: Option<f64>,
    d: &BoxDetail,
    n: Option<&Node>,
    queued_now: Option<u64>,
    build_box: bool,
) -> String {
    let reserved = d.reserved_cores.or_else(|| n.and_then(|n| n.running("claimed_cores")));
    let cap = d.admitted_cores.or(threads).or_else(|| n.and_then(Node::budget));
    let booked_full = match (reserved, cap) {
        (Some(r), Some(c)) if c > 0.0 => r >= c,
        _ => d.free_cores.or_else(|| n.and_then(Node::free)).is_some_and(|f| f <= 0.0) && busy_pct < 85.0,
    };

    if let Some(w) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        return match w {
            "waits for memory set aside" | "full: memory is booked" => "full: memory is booked".into(),
            "waits for its disk" | "builds wait for the disk" => "builds wait for the disk".into(),
            "nothing to do" if booked_full && busy_pct < 85.0 => booked_full_words(busy_pct),
            "nothing to do" => queued_words(build_box, queued_now).into(),
            other => other.to_owned(),
        };
    }

    // Fallback when box-kpis.json is absent: only maint/red/power holds count as resting, never GPU bookings ("book").
    let non_book_hold = n.is_some_and(|n| n.holds().iter().any(|h| sv(h, "source") != "book"));
    let off = n.is_some_and(|n| sopt(n.row, "off").is_some() || (!n.up() && !n.state.is_empty() && n.state != "VISITED"));
    if (off || matches!(state, "SLEEPING" | "DOWN" | "MAINT") || (non_book_hold && busy_pct < 25.0)) && busy_pct < 50.0 {
        return "resting".into();
    }
    let psi_io = d.psi_io.or_else(|| n.and_then(|n| fopt(&n.row["probe"], "io_pressure_pct")));
    let stalled = stalled_text(d.stalled.as_ref()).or_else(|| n.and_then(|n| stalled_text(n.row["probe"].get("stalled")))).unwrap_or_default();
    if stalled.contains("io") || stalled.contains("disk") || psi_io.is_some_and(|v| v >= 10.0) {
        return "builds wait for the disk".into();
    }
    let psi_mem = d.psi_mem.or_else(|| n.and_then(|n| fopt(&n.row["probe"], "memory_pressure_pct")));
    let mem_gate = d.mem_room_gb.is_some_and(|g| g < 5.0)
        || n.is_some_and(|n| n.row["gate_admission"]["memory_room_bytes"].as_f64().is_some_and(|b| b < 5.0 * 1024.0 * 1024.0 * 1024.0))
        || psi_mem.is_some_and(|v| v >= 5.0)
        || stalled.contains("mem");
    if busy_pct < 85.0 && mem_gate {
        return "full: memory is booked".into();
    }
    if booked_full && busy_pct < 85.0 {
        return booked_full_words(busy_pct);
    }
    let psi_cpu = d.psi_cpu.or_else(|| n.and_then(|n| fopt(&n.row["probe"], "cpu_pressure_pct")));
    if busy_pct >= 85.0 || (busy_pct >= 75.0 && psi_cpu.is_some_and(|v| v >= 15.0)) {
        return "full".into();
    }
    queued_words(build_box, queued_now).into()
}

fn why_class(words: &str) -> &'static str {
    if words == "full" {
        "why-ok"
    } else if words == "nothing to do" || words == "resting" || words == "not a build box" || words.starts_with("visited") || words.starts_with("load ") {
        "why-quiet"
    } else {
        "why-warn"
    }
}

/// Summary of one rendered row for the headline sentence above the box list.
struct RowVerdict { host: String, busy_pct: Option<f64>, threads: Option<f64>, why: String, stale: bool, resting: bool }

impl RowVerdict {
    fn wasted_threads(&self) -> f64 {
        if self.resting || self.stale || matches!(self.why.as_str(), "full" | "nothing to do" | "queue not read") { return 0.0; }
        let bp = self.busy_pct.unwrap_or(100.0).clamp(0.0, 100.0);
        let t = self.threads.unwrap_or(1.0).max(1.0);
        ((100.0 - bp) / 100.0) * t
    }
}

/// One plain headline sentence above the build-box rows naming the most wasted box and any other held-back boxes by name.
fn boxes_headline(verdicts: &[RowVerdict]) -> String {
    if verdicts.is_empty() { return String::new(); }
    let mut wasted: Vec<&RowVerdict> = verdicts.iter().filter(|v| v.wasted_threads() > 0.0).collect();
    wasted.sort_by(|a, b| b.wasted_threads().total_cmp(&a.wasted_threads()));
    if let Some(top) = wasted.first() {
        let pct = top.busy_pct.map_or_else(String::new, |p| format!("{p:.0}% in use"));
        let of_t = top.threads.map_or_else(String::new, |t| format!(" of {} threads", nice(t)));
        let others: Vec<String> = wasted.iter().skip(1).map(|v| format!("<b>{}</b>", esc(&v.host))).collect();
        let tail = if others.is_empty() { String::new() } else { format!(" Also held back: {}.", others.join(", ")) };
        return format!("<p class=\"boxes-headline warn\">Most wasted right now: <b>{}</b> ({pct}{of_t} — {}).{tail}</p>", esc(&top.host), esc(&top.why));
    }
    let stale: Vec<&RowVerdict> = verdicts.iter().filter(|v| v.stale).collect();
    if let Some(first) = stale.first() {
        let others: Vec<String> = stale.iter().skip(1).map(|v| format!("<b>{}</b>", esc(&v.host))).collect();
        let tail = if others.is_empty() { String::new() } else { format!(", {}", others.join(", ")) };
        return format!("<p class=\"boxes-headline warn\">Reading missing on <b>{}</b> ({}){tail}; other active boxes are pulling evenly.</p>", esc(&first.host), esc(&first.why));
    }
    if verdicts.iter().all(|v| v.resting) {
        return "<p class=\"boxes-headline\">All boxes are resting.</p>".into();
    }
    "<p class=\"boxes-headline\">All active boxes are pulling evenly.</p>".into()
}

fn stalled_text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Bool(true) => Some("yes".into()),
        Value::Array(a) if !a.is_empty() => Some(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")),
        _ => None,
    }
}

/// What one box says of itself now, from box-kpis.json's entry for it and fab's row: the row and the picture for a project's home
/// draw this one reading.
struct Reading<'a> { state: &'a str, threads: Option<f64>, busy_pct: Option<f64>, effective_stale_s: Option<f64>, is_visited: bool, is_resting: bool, fresh_load_fallback: bool, is_stale: bool }

fn reading<'a>(entry: Option<&'a BoxEntry>, node: Option<&Node<'a>>, stale_after_s: f64, whole_stale: bool, whole_age_s: Option<f64>, now_s: f64, doc_at: Option<f64>) -> Reading<'a> {
    let state = entry.map(|e| e.state.as_str()).filter(|s| !s.is_empty()).or_else(|| node.map(|n| n.state)).unwrap_or("");
    let threads = entry.and_then(|e| e.threads).or_else(|| node.and_then(Node::threads)).filter(|t| *t > 0.0);
    let busy_pct = entry.and_then(|e| e.busy_pct).or_else(|| {
        node.and_then(|n| fopt(&n.row["probe"], "measured_idle_pct").map(|idle| (100.0 - idle).clamp(0.0, 100.0)))
    });
    let entry_age = entry.and_then(|e| e.read_at.map(|at| (now_s - at).max(0.0)).or_else(|| e.stale_s.map(|s| whole_age_s.unwrap_or(0.0) + s)));
    let node_age = node.and_then(|n| fopt(&n.row["probe"], "sampled_at").map(|sa| (now_s - sa).max(0.0))
        .or_else(|| fopt(&n.row["probe"], "stale_s").map(|s| doc_at.map_or(s, |at| (now_s - at).max(0.0) + s))));
    // A box known only to fab (or whose busy share comes from fab's live probe) uses fab's probe age, not the stale document's age.
    let from_fab = entry.is_none() || (entry.and_then(|e| e.busy_pct).is_none() && busy_pct.is_some());
    let box_stale_s = if from_fab { node_age } else { entry_age.or(node_age) };
    let is_visited = state == "VISITED";
    let is_resting = entry.and_then(|e| e.holds_back.as_deref()) == Some("resting")
        || matches!(state, "SLEEPING" | "DOWN" | "MAINT")
        || (entry.is_none() && node.is_some_and(|n| sopt(n.row, "off").is_some() || (!n.up() && !n.state.is_empty() && n.state != "VISITED")));
    let doc_stale_applies = !from_fab && whole_stale;
    let effective_stale_s = box_stale_s.or(if doc_stale_applies { whole_age_s } else { None });
    let doc_age = doc_at.map(|at| (now_s - at).max(0.0));
    let load_age = box_stale_s.or(doc_age);
    // Non-build machines (like hub/local) often report fresh probe.load without measured_idle_pct; show their real load instead of "not read since 0s ago".
    let fresh_load_fallback = entry.is_none()
        && !is_resting
        && !is_visited
        && busy_pct.is_none()
        && !load_age.is_some_and(|s| s > stale_after_s)
        && node.and_then(Node::load).is_some();
    let is_stale = !is_resting
        && !is_visited
        && !fresh_load_fallback
        && (doc_stale_applies
            || box_stale_s.is_some_and(|s| s > stale_after_s)
            || busy_pct.is_none()
            || (busy_pct.is_some() && box_stale_s.is_none())
            || entry.and_then(|e| e.holds_back.as_deref()).is_some_and(|w| w.starts_with("not read")));
    Reading { state, threads, busy_pct, effective_stale_s, is_visited, is_resting, fresh_load_fallback, is_stale }
}

/// The boxes of the picture for a project's home (http/picture.rs), as the Boxes tab lists them: the build boxes, then the other
/// machines. In "busy" a box works at nine tenths of its threads or more; one that rests or was not read lately is "unknown".
pub(crate) fn pictured(data: &PageData, settings: &ConsoleSettings, now_s: f64) -> Vec<Value> {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let nodes: Vec<Node> = arr_field(doc, "nodes").iter().map(Node::new).collect();
    let kpis = box_kpis::load(settings).ok();
    let whole = kpis.as_ref().map_or((box_kpis::DEFAULT_STALE_S, false, None), |k| (k.stale_after_s, k.is_stale(now_s), Some(k.age_s(now_s))));
    let boxes: &[BoxEntry] = kpis.as_ref().map_or(&[], |k| &k.boxes);
    let mut out: Vec<(Option<&BoxEntry>, Option<&Node>)> = boxes.iter().filter(|b| !b.host.is_empty())
        .map(|b| (Some(b), nodes.iter().find(|n| n.name == b.host || sv(n.row, "also") == b.host))).collect();
    out.extend(nodes.iter().filter(|n| !boxes.iter().any(|b| !b.host.is_empty() && (b.host == n.name || b.host == sv(n.row, "also")))).map(|n| (None, Some(n))));
    out.into_iter().map(|(entry, node)| {
        let r = reading(entry, node, whole.0, whole.1, whole.2, now_s, fopt(doc, "at"));
        let d = entry.map(BoxEntry::merged_detail).unwrap_or_default();
        let ram = |key: &str| node.and_then(|n| fopt(&n.row["ram"], key));
        let (total, free) = (d.ram_total_gb.or_else(|| ram("total_gb")), d.ram_free_gb.or_else(|| ram("free_gb")));
        let load = || Some((node?.load()? / r.threads? * 100.0).clamp(0.0, 100.0));
        let busy = if r.is_visited || r.is_resting || r.is_stale { None } else { r.busy_pct.or_else(load).map(f64::round) };
        // fab calls the computer Fleet runs on "local"; its own name stands beside that.
        let local = node.is_some_and(|n| n.name == "local" || sv(n.row, "executor") == "local");
        let host = entry.map(|e| e.host.as_str()).or_else(|| node.map(|n| if n.name == "local" && !sv(n.row, "also").is_empty() { sv(n.row, "also") } else { n.name })).unwrap_or("");
        let role = node.and_then(|n| arr_field(n.row, "roles").first()?.as_str()).unwrap_or(if local { "hub" } else { "" });
        let state = if !r.state.is_empty() && r.state != "SLEEPING" && is_down(r.state) { "down" } else if busy.is_none() { "unknown" } else if busy >= Some(90.0) { "busy" } else { "ok" };
        json!({"name": host, "role": role, "state": state, "busy": busy, "threads": r.threads, "mem_total_gb": total, "mem_used_gb": total.zip(free).map(|(total, free)| ((total - free).max(0.0) * 10.0).round() / 10.0),
            "jobs": d.jobs.or_else(|| uopt(&node?.row["running"], "jobs")), "read_at": r.effective_stale_s.map_or_else(|| fopt(doc, "at"), |s| Some(now_s - s))})
    }).collect()
}

/// One box row: collapsed `<summary>` carries ONLY name, full-width thread bar + used %, and what holds it back.
/// All details (reserved, admitted, load, PSI, temp, jobs, holds, buttons, 4-track charts) sit in `.box-detail`.
#[allow(clippy::too_many_arguments)]
fn box_row(
    host: &str,
    entry: Option<&BoxEntry>,
    node: Option<&Node>,
    nodes: &[Node],
    view: &View,
    history: Option<(&History, &Colouring, &Window)>,
    stale_after_s: f64,
    whole_stale: bool,
    whole_age_s: Option<f64>,
    now_s: f64,
    doc_at: Option<f64>,
    queued_now: Option<u64>,
    build_box: bool,
    press: bool,
    zone: &Zone,
    trials: &str,
    pack_node: Option<&Value>,
) -> (String, RowVerdict) {
    let Reading { state, threads, busy_pct, effective_stale_s, is_visited, is_resting, fresh_load_fallback, is_stale } = reading(entry, node, stale_after_s, whole_stale, whole_age_s, now_s, doc_at);

    let d: BoxDetail = entry.map(BoxEntry::merged_detail).unwrap_or_default();
    let threads_tag = threads.map_or_else(String::new, |t| format!(" <small>of {}t</small>", nice(t)));
    // Spelled out: a stranger never reads a lone "1t" beside a name with no bar to read it against.
    let t_only = threads.map_or_else(String::new, |t| format!(" <small>{}{}</small>", nice(t), if nice(t) == "1" { " thread" } else { " threads" }));
    // Every row keeps a fixed-width `.tbar-txt` so `.tbar` has the exact same track length across all rows.
    let (bar_html, why_text, why_cls, verdict_busy) = if is_visited {
        (format!("<span class=\"tbar resting\" aria-label=\"visited\"></span><span class=\"tbar-txt\"><em>—</em>{t_only}</span>"),
            "visited (not probed)".to_owned(), "why-quiet", None)
    } else if is_resting {
        (format!("<span class=\"tbar resting\" aria-label=\"resting\"></span><span class=\"tbar-txt\"><em>—</em>{t_only}</span>"),
            "resting".to_owned(), "why-quiet", None)
    } else if fresh_load_fallback {
        let l = node.and_then(Node::load).unwrap();
        let bp = threads.map_or(0.0, |t| (l / t * 100.0).clamp(0.0, 100.0));
        let txt = match threads {
            Some(_) => format!("<b>{bp:.0}%</b>{threads_tag}"),
            None => format!("<b>{l:.1}</b> <small>load</small>"),
        };
        (format!("<span class=\"tbar\" aria-label=\"load {l:.1}\"><i class=\"tbar-fill\" style=\"width:{bp:.1}%\"></i></span><span class=\"tbar-txt\">{txt}</span>"),
            format!("load {l:.1}"), "why-quiet", Some(bp))
    } else if is_stale {
        // Never print "not read since 0s ago": only add "since <age> ago" when the reading is actually old (>= 60s).
        let msg = entry.and_then(|e| e.holds_back.as_deref()).filter(|w| w.starts_with("not read")).map(str::to_owned)
            .or_else(|| effective_stale_s.filter(|s| *s >= 60.0).map(|s| format!("not read since {} ago", age_hm(s))))
            .unwrap_or_else(|| "not read".to_owned());
        (format!("<span class=\"tbar unread\" aria-label=\"{}\"></span><span class=\"tbar-txt\"><em>not read</em></span>", esc(&msg)),
            msg, "why-warn", None)
    } else {
        let bp = busy_pct.unwrap().clamp(0.0, 100.0);
        let words = resolve_holds_back(entry.and_then(|e| e.holds_back.as_deref()), state, bp, threads, &d, node, queued_now, build_box);
        let cls = why_class(&words);
        (format!("<span class=\"tbar\" aria-label=\"{bp:.0}% in use\"><i class=\"tbar-fill\" style=\"width:{bp:.1}%\"></i></span><span class=\"tbar-txt\"><b>{bp:.0}%</b>{threads_tag}</span>"),
            words, cls, Some(bp))
    };
    let verdict = RowVerdict { host: host.to_owned(), busy_pct: verdict_busy, threads, why: why_text.clone(), stale: is_stale, resting: is_resting };
    let mut detail = String::new();
    if let Some(why) = entry.and_then(|e| e.holds_back_why.as_deref()).filter(|s| !s.trim().is_empty()) {
        let _ = write!(detail, "<p class=\"box-detail-why\">{}</p>", esc(why));
    }
    let mut dl = String::new();
    let mut fact = |k: &str, v: String| { let _ = write!(dl, "<div><dt>{k}</dt><dd>{v}</dd></div>"); };
    let reserved = d.reserved_cores.or_else(|| node.and_then(|n| n.running("claimed_cores")));
    let admitted = d.admitted_cores.or_else(|| node.and_then(Node::budget));
    let free = d.free_cores.or_else(|| node.and_then(Node::free));
    let fab_used = d.fab_used_cores.or_else(|| node.and_then(|n| in_use(n, nodes, history.map(|(h, ..)| h)).0));
    if reserved.is_some() || admitted.is_some() {
        fact("Reserved / admitted", format!("{} / {} cores", said(reserved), said(admitted)));
    }
    if free.is_some() || fab_used.is_some() {
        fact("Free / Fab used", format!("{} / {} cores", said(free), said(fab_used)));
    }
    let jobs = d.jobs.map(|j| j as f64).or_else(|| node.and_then(|n| n.running("jobs")));
    if jobs.is_some() { fact("Jobs", said(jobs)); }
    let load = d.load_1m.or_else(|| node.and_then(Node::load));
    if let Some(l) = load {
        let pct = threads.map(|t| format!(" ({:.0}%)", l / t * 100.0)).unwrap_or_default();
        fact("Load", format!("{l:.2}{pct}"));
    }
    let psi_cpu = d.psi_cpu.or_else(|| node.and_then(|n| fopt(&n.row["probe"], "cpu_pressure_pct")));
    let psi_io = d.psi_io.or_else(|| node.and_then(|n| fopt(&n.row["probe"], "io_pressure_pct")));
    let psi_mem = d.psi_mem.or_else(|| node.and_then(|n| fopt(&n.row["probe"], "memory_pressure_pct")));
    let stalled = stalled_text(d.stalled.as_ref()).or_else(|| node.and_then(|n| stalled_text(n.row["probe"].get("stalled"))));
    if psi_cpu.is_some() || psi_io.is_some() || psi_mem.is_some() || stalled.is_some() {
        let mut parts = Vec::new();
        if let Some(v) = psi_cpu { parts.push(format!("CPU {v:.1}%")); }
        if let Some(v) = psi_io { parts.push(format!("disk {v:.1}%")); }
        if let Some(v) = psi_mem { parts.push(format!("mem {v:.1}%")); }
        if let Some(st) = stalled { parts.push(format!("stalled: {}", esc(&st))); }
        fact("Pressure (PSI)", parts.join(" · "));
    }
    let ram_free = d.ram_free_gb.or_else(|| node.and_then(|n| fopt(&n.row["ram"], "free_gb")));
    let ram_total = d.ram_total_gb.or_else(|| node.and_then(|n| fopt(&n.row["ram"], "total_gb")));
    if ram_free.is_some() || ram_total.is_some() || d.mem_room_gb.is_some() {
        let room = d.mem_room_gb.map(|r| format!(" (room {} GB)", nice(r))).unwrap_or_default();
        fact("Memory", format!("{} <small>of {} GB</small>{room}", said(ram_free), said(ram_total)));
    }
    if let Some(t) = d.temp_c { fact("Temperature", format!("{} °C", nice(t))); }
    if let Some(n) = node {
        // fab's own words for each drive (its drive_wear), the ones `fab node status` prints.
        for d in arr_field(&n.row["drive_wear"], "drives") {
            fact("Drive", format!("{} <small>{}</small>: {}", esc(sv(d, "name")), esc(sv(d, "model")), esc(signed::said(!view.signed_in, d, &["said"]).unwrap_or_default())));
        }
        let cards = arr_field(n.row, "gpu_cards");
        if !cards.is_empty() {
            let gpu = cards.iter().map(|c| format!("<span title=\"{}\">{}% busy <small>{} of {} GB memory</small></span>",
                esc(sv(c, "name")), said(fopt(c, "busy_pct")), said(fopt(c, "mem_used_mb").map(|m| m / 1024.0)), said(fopt(c, "mem_total_mb").map(|m| m / 1024.0)))).collect::<Vec<_>>().join("<br>");
            fact("Graphics card", gpu);
        }
    }
    if view.signed_in {
        if let Some(pn) = pack_node {
            let srv = serving_workloads(pn);
            if !srv.is_empty() {
                fact("Serving", srv.into_iter().map(|s| esc(&s)).collect::<Vec<_>>().join(" · "));
            }
            if let Some(clock) = clock_line(pn, now_s) { fact("Clock", clock); }
        }
    }
    let src_age = match (entry.and_then(|e| e.busy_source.as_deref()), effective_stale_s) {
        (Some(src), Some(s)) => Some(format!("{} · {} old", esc(src), esc(&age_hm(s)))),
        (None, Some(s)) => Some(format!("{} old", esc(&age_hm(s)))),
        (Some(src), None) => Some(esc(src)),
        (None, None) => None,
    };
    if let Some(sa) = src_age { fact("Reading", sa); }
    if !dl.is_empty() { let _ = write!(detail, "<dl class=\"box-facts\">{dl}</dl>"); }
    if !trials.is_empty() {
        let _ = write!(detail, "<div class=\"box-holds\">{trials}<p class=\"sub\">Booked for tests counts every booking of a card from start to end, but not serving (coding, Genie), the load test and the release walk. A test nobody booked is not in it. 7 days is the last 168 hours.</p></div>");
    }

    // Holds & probe errors (gated by signed_in).
    let mut notes: Vec<String> = Vec::new();
    if let Some(n) = node {
        if let Some(e) = sopt(n.row, "probe_error") { notes.push(format!("<span class=\"hot\">{}</span>", esc(e))); }
        for h in n.holds() {
            notes.push(format!("<span>{}</span> <small>{}</small>", esc(said_here(view, h)), until(h, zone)));
        }
    } else if !d.holds.is_empty() {
        for h in &d.holds {
            notes.push(format!("<span>{}</span> <small>{}</small>", esc(said_here(view, h)), until(h, zone)));
        }
    }
    if !notes.is_empty() { let _ = write!(detail, "<div class=\"box-holds\">{}</div>", notes.join("<br>")); }

    // Owner presses (Free / Down / Power on) when admitted.
    if press {
        if let Some(n) = node {
            let btns = node_press(n);
            if !btns.is_empty() { let _ = write!(detail, "<div class=\"box-actions presses\">{btns}</div>"); }
        }
    }

    // 4-track history charts when opened via ?open=host, else link to open them.
    let is_open = view.open.iter().any(|o| o == host);
    if let Some((h, c, wide)) = history {
        if is_open {
            if let Some(n) = node {
                match history_name(n, nodes, h) {
                    Some((name, guessed)) => detail.push_str(&opened(Opened { n, name, guessed, h, w: wide, c, view, zone })),
                    None => { let _ = write!(detail, "<p class=\"sub\">The history has no box called {}.</p>", esc(host)); }
                }
            }
        } else {
            let open_href = view.with(|v| v.open.push(host.to_owned()));
            let _ = write!(detail, "<p class=\"sub\"><a href=\"{open_href}#{}\">Show history charts</a></p>", esc(&qenc(host)));
        }
    }

    let open_attr = if is_open { " open" } else { "" };
    let html = format!(
        "<tr id=\"{0}\"><td class=\"box-cell\"><details class=\"box-row\"{open_attr}><summary class=\"box-head\"><span class=\"box\"><b class=\"box-name\">{0}</b></span><span class=\"box-bar-wrap\">{bar_html}</span><span class=\"box-why {why_cls}\">{1}</span></summary><div class=\"box-detail\">{detail}</div></details></td></tr>",
        esc(host), esc(&why_text)
    );
    (html, verdict)
}

fn said_here<'a>(view: &View, row: &'a Value) -> &'a str {
    let said = signed::said(!view.signed_in, row, &["reason"]).unwrap_or("no reason given");
    power_change(said).unwrap_or(said)
}

fn until(hold: &Value, zone: &Zone) -> String { fopt(hold, "expires_at").map_or_else(|| "no end said".into(), |t| format!("until {}", esc(&look::moment_in(zone, t)))) }

type Bookings<'a> = Option<&'a Result<std::sync::Arc<Value>, String>>;

fn trial_lines(trials: &BTreeMap<(String, String), CardTrial>, n: &Node, zone: &Zone, at: i64) -> String {
    let hours = |s: i64| { let h = s as f64 / 3600.0; if s == 0 || h >= 9.95 { format!("{h:.0} h") } else { format!("{h:.1} h") } };
    let here = [sv(n.row, "host"), sv(n.row, "also")];
    trials.iter().filter(|((node, _), _)| here.contains(&node.as_str())).map(|((_, card), t)| {
        let next = t.next.map_or_else(String::new, |next| format!(" · next {}", zone.day_clock(next, zone.date_at(at))));
        format!("<span class=\"trial\">{}: booked for tests {} today, {} in 7 days{}</span>", esc(card), hours(t.today_s), hours(t.week_s), esc(&next))
    }).collect()
}

fn boxes(doc: &Value, view: &View, history: &Result<std::sync::Arc<History>, String>, kpis: &Result<std::sync::Arc<BoxKpis>, LoadErr>, settings: &ConsoleSettings, press: bool, bookings: Bookings) -> String {
    let zone = owner_zone(settings);
    let now_s = now();
    let doc_at = fopt(doc, "at");
    let nodes: Vec<Node> = arr_field(doc, "nodes").iter().map(Node::new).collect();
    let mut out = kpi_strip(kpis, now_s);
    // fabd's own computer where it is no box of fab's: its drives have no row to stand in.
    for d in arr_field(&doc["drive_wear"], "drives") {
        let _ = write!(out, "<p class=\"sub\">This computer, drive {}: {}</p>", esc(sv(d, "name")), esc(signed::said(!view.signed_in, d, &["said"]).unwrap_or_default()));
    }

    if sv(doc, "basis") == "snapshot" {
        let _ = write!(out, "<p class=\"notice warn\">Not live: these are the last utilization snapshot's numbers, {} old. fab did not answer: {}</p>", esc(&age(fopt(doc, "at"))), esc(sv(doc, "why")));
    }

    let newest = history.as_ref().map_or(now_s, |h| h.generated);
    let wide = view.window(newest, BUCKETS);
    let colours = history.as_ref().ok().map(|h| colouring(view, h, &wide));
    let hist_ctx = history.as_ref().ok().zip(colours.as_ref()).map(|(h, c)| (&**h, c, &wide));

    let at = now_s as i64;
    let (y, m, d) = zone.date_at(at);
    let midnight = zone.wall_to_utc(fleetd_infra::time::days_from_civil(y, m, d) * 86_400);
    let trials = bookings.and_then(|b| b.as_ref().ok()).map(|reply| card_trials(reply, at, midnight)).unwrap_or_default();

    let (stale_after_s, whole_stale, whole_age_s, queued_now) = match kpis {
        Ok(k) => (
            k.stale_after_s,
            k.is_stale(now_s),
            Some(k.age_s(now_s)),
            k.kpis.wait_1h.queued_now.or_else(|| uopt(&doc["queue"], "queued")),
        ),
        Err(_) => (box_kpis::DEFAULT_STALE_S, false, None, uopt(&doc["queue"], "queued")),
    };

    let pack_vitals = read_pack_vitals(settings);
    let pack_nodes: &[Value] = pack_vitals.as_ref().and_then(|v| v.get("nodes")).and_then(Value::as_array).map_or(&[], Vec::as_slice);
    let find_pack = |host: &str| pack_nodes.iter().find(|n| sv(n, "host") == host);

    // Build boxes follow box-kpis.json's order so :7433/nodes and :8787/vitals.html match row-for-row;
    // non-build machines (hub/local, visited laptops) sit below under "Other machines".
    let mut all_names: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut rows_html = String::new();
    let mut other_html = String::new();
    let mut verdicts: Vec<RowVerdict> = Vec::new();
    let mut drawn: Vec<String> = Vec::new();
    let has_kpi_boxes = kpis.as_ref().is_ok_and(|k| !k.boxes.is_empty());
    if let Ok(k) = kpis {
        for entry in &k.boxes {
            if entry.host.is_empty() { continue; }
            all_names.push(entry.host.clone());
            seen.insert(entry.host.clone());
            if view.hide.iter().any(|h| h == &entry.host) { continue; }
            let matched = nodes.iter().find(|n| n.name == entry.host || sv(n.row, "also") == entry.host);
            let lines = matched.map(|n| trial_lines(&trials, n, &zone, at)).unwrap_or_default();
            let (html, v) = box_row(&entry.host, Some(entry), matched, &nodes, view, hist_ctx, stale_after_s, whole_stale, whole_age_s, now_s, doc_at, queued_now, true, press, &zone, &lines, find_pack(&entry.host));
            rows_html.push_str(&html);
            verdicts.push(v);
        }
    }
    for n in in_order(&nodes, view) {
        if seen.contains(n.name) || seen.contains(sv(n.row, "also")) { continue; }
        all_names.push(n.name.to_owned());
        if view.hide.iter().any(|h| h == n.name) { continue; }
        let lines = trial_lines(&trials, &n, &zone, at);
        // fab calls the computer Fleet runs on `local`; there it can have a name of its own and the role `hub`.
        let hub = || pack_nodes.iter().find(|p| n.name == "local" && sv(p, "role") == "hub");
        let pack = find_pack(n.name).or_else(|| find_pack(sv(n.row, "also"))).or_else(hub);
        drawn.extend(pack.map(|p| sv(p, "host").to_owned()));
        // Only a machine the document DID list boxes and left out is not one of them. With no document
        // at all every machine is drawn here, build boxes among them, so none is told it is not a box.
        let (html, v) = box_row(n.name, None, Some(&n), &nodes, view, hist_ctx, stale_after_s, whole_stale, whole_age_s, now_s, doc_at, queued_now, !has_kpi_boxes, press, &zone, &lines, pack);
        if has_kpi_boxes {
            other_html.push_str(&html);
        } else {
            rows_html.push_str(&html);
            verdicts.push(v);
        }
    }
    out.push_str(&boxes_headline(&verdicts));
    out.push_str("<table class=\"boxes\"><tbody>");
    out.push_str(&rows_html);
    out.push_str("</tbody></table>");
    if !other_html.is_empty() {
        out.push_str("<h3 class=\"other-head\">Other machines</h3><table class=\"boxes other-boxes\"><tbody>");
        out.push_str(&other_html);
        out.push_str("</tbody></table>");
    }

    if !view.open.is_empty() || !view.hide.is_empty() {
        out.push_str(&controls(view, Some(&wide), &all_names, &zone));
    }
    if let Ok(h) = history {
        out.push_str(&energy_panel(h, &zone));
        out.push_str(&push_proof_panel(h, &wide, &zone));
    }
    if view.signed_in {
        if let Some(pv) = &pack_vitals {
            let fab_names: BTreeSet<String> = all_names.iter().cloned().chain(drawn).collect();
            out.push_str(&services_panel(pv, &fab_names));
        }
    }
    match history {
        Err(why) => { let _ = write!(out, "<p class=\"notice warn\">{}</p>", esc(why)); }
        Ok(h) => {
            if now_s - h.generated > HISTORY_STALE_S { let _ = write!(out, "<p class=\"notice warn\">The charts are stale: their history was written {} ago.</p>", age(Some(h.generated))); }
            if let Some(e) = &h.error { let _ = write!(out, "<p class=\"notice warn\">The history's collector could not read fab's jobs: {}</p>", esc(e)); }
        }
    }
    if let Some(Err(why)) = bookings { let _ = write!(out, "<p class=\"sub\">Hours booked for tests: not read{}</p>", if view.signed_in { format!(". {}", esc(why)) } else { ".".into() }); }
    out
}

fn table(heads: &[&str], rows: Vec<Vec<String>>) -> String {
    let head: String = heads.iter().map(|h| format!("<th>{h}</th>")).collect();
    let body: String = rows.iter().map(|r| format!("<tr>{}</tr>", r.iter().zip(heads).map(|(c, h)| format!("<td data-l=\"{h}\">{c}</td>")).collect::<String>())).collect();
    format!("<table><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table>")
}

fn more(all: usize) -> String { if all > ROWS_MAX { format!("<p class=\"sub\">…and {} more; a shorter range shows fewer.</p>", all - ROWS_MAX) } else { String::new() } }

fn queue(doc: &Value, view: &View) -> String {
    let q = &doc["queue"];
    let mut out = format!("<h2>Queued <small>{}</small></h2>", esc(&crate::pages_b2::queue_count_words(q)));
    if q["state"] != "ok" { let _ = write!(out, "<p class=\"notice warn\">Not read: {}</p>", esc(sopt(q, "why").unwrap_or("fab's queue was not read"))); }
    if q.get("unplaced").is_some() {
        let n = |k: &str| uopt(q, k).map_or_else(|| "not read".into(), |v| v.to_string());
        let oldest = if q["unplaced"] == 0 { String::new() } else { format!(" (oldest {})", uopt(q, "oldest_wait_s").map_or_else(|| "not read".into(), |s| age_hm(s as f64))) };
        let _ = write!(out, "<p>{} wait for room{oldest}, {} for the box they ask for, {} are pinned to one box by their caller.</p>", n("unplaced"), n("pin_waiting"), n("hard_pinned"));
    }
    if let (Some(min), Some(h)) = (uopt(q, "beside_room_min"), uopt(q, "beside_room_h")) {
        let span = if h <= 1 { "hour".to_owned() } else { format!("{h} hours") };
        let _ = write!(out, "<p>Jobs waited {min} minutes in the last {span} while a box had the cores and memory for them.</p>");
    }
    match doc.get("queued").and_then(Value::as_array) {
        None => out.push_str("<p class=\"sub\">fab sent no list of the waiting jobs.</p>"),
        Some(rows) if rows.is_empty() => out.push_str("<p class=\"sub\">No waiting job that this console may read. The count above covers every project.</p>"),
        Some(rows) => {
            let why = Column::of("Why", rows.iter().map(|r| Some(said_here(view, r))));
            out.push_str(&why.line());
            out.push_str(&table(&why.row(vec!["Job", "Cores", "Waited", "Why"], 3), rows.iter().map(|r| why.row(vec![format!("<code>{}</code>", esc(sv(r, "job_id"))), said(fopt(r, "cores")), fopt(r, "waited_s").map_or_else(unread, age_hm), esc(said_here(view, r))], 3)).collect()));
            out.push_str("<p class=\"sub\">Only the jobs this console may read; the count above covers every project.</p>");
        }
    }
    out
}

fn holder_said(view: &View, holder: &str, name: Option<&str>) -> String {
    if let Some(name) = name {
        let title = if holder.starts_with("prn_") { String::new() } else { format!(" title=\"{}\"", esc(holder)) };
        return format!("<code{title}>{}</code>", esc(name));
    }
    if holder.starts_with("prn_") { format!("an account{}", if view.signed_in { " with no name here" } else { "" }) } else { format!("<code>{}</code>", esc(holder)) }
}

pub(crate) fn hold_kind(kind: &str) -> &str { match kind { "maint" => "in maintenance", "book" => "booked", "red" => "failing its checks", other => other } }

fn holds(doc: &Value, view: &View, history: &Result<std::sync::Arc<History>, String>, zone: &Zone) -> String {
    let why = &Column::of("Why", arr_field(doc, "nodes").iter().flat_map(|n| arr_field(n, "holds")).map(|h| Some(said_here(view, h))));
    let now_held: Vec<Vec<String>> = arr_field(doc, "nodes").iter().flat_map(|n| arr_field(n, "holds").iter().map(move |h| {
        why.row(vec![esc(sv(n, "host")), esc(said_here(view, h)), holder_said(view, sv(h, "holder"), sopt(h, "holder_name")), esc(hold_kind(sv(h, "source"))), fopt(h, "cores").map_or_else(unread, |c| if c > 0.0 { nice(c) } else { "none".into() }), until(h, zone)], 1)
    })).collect();
    let mut out = String::from("<h2>Held now</h2>");
    out.push_str(&if now_held.is_empty() { "<p class=\"sub\">Nothing is held.</p>".into() } else { why.line() + &table(&why.row(vec!["Box", "Why", "Who", "Kind", "Cores", "Ends"], 1), now_held) });
    out.push_str("<h2>Held in the range</h2>");
    out.push_str(&controls_range(view, zone));
    match history {
        Err(why) => { let _ = write!(out, "<p class=\"notice warn\">Not read: {}</p>", esc(why)); }
        Ok(h) => {
            let w = view.window(h.generated, 1);
            let mut past: Vec<&Hold> = h.holds.iter().filter(|x| w.overlap(x.start, x.end) > 0.0).collect();
            past.sort_by(|a, b| b.start.total_cmp(&a.start));
            if past.is_empty() { return out + "<p class=\"sub\">No hold recorded in this range.</p>"; }
            let why = Column::of("Why", past.iter().take(ROWS_MAX).map(|x| past_reason(x, view.signed_in)));
            out.push_str(&why.line());
            out.push_str(&table(&why.row(vec!["Box", "Why", "Who", "Kind", "Since", "Held", "Idle"], 1), past.iter().take(ROWS_MAX).map(|x| {
                let idle: f64 = h.held_idle.iter().filter(|i| i.node == x.node && i.holder == x.holder).map(|i| (i.end.min(x.end) - i.start.max(x.start)).max(0.0)).sum();
                why.row(vec![esc(&x.node), esc(past_reason(x, view.signed_in).unwrap_or("no reason given")), holder_said(view, &x.holder, None), esc(hold_kind(&x.kind)), esc(&look::moment_in(zone, x.start)), age_hm(x.end - x.start), if idle > 0.0 { age_hm(idle) } else { "none".into() }], 1)
            }).collect()));
            out.push_str(&more(past.len()));
        }
    }
    out
}

fn controls_range(view: &View, zone: &Zone) -> String {
    let mut out = String::from("<div class=\"ctl\"><span>Range");
    for (i, (word, _)) in RANGES.iter().enumerate() {
        out.push_str(&look::choice(view.fixed.is_none() && view.range == i, &view.with(|v| { v.range = i; v.fixed = None; }), word));
    }
    if let Some((from, to)) = view.fixed { let _ = write!(out, "<b aria-current=\"true\">{} to {}</b>", esc(&look::moment_in(zone, from)), esc(&look::moment_in(zone, to))); }
    out + "</span></div>"
}

fn file_of(path: &str) -> String { crate::pages_b1::code_path(std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path)) }

fn readings(data: &PageData, doc: &Value, history: &Result<std::sync::Arc<History>, String>, kpis: &Result<std::sync::Arc<BoxKpis>, LoadErr>, settings: &ConsoleSettings) -> String {
    let mut rows: Vec<Vec<String>> = data.sources.iter().map(|s| {
        let at = match s.name.as_str() { "vitals" => fopt(doc, "vitals_at"), "fab capacity" if sv(doc, "basis") != "fab" => None, _ => fopt(doc, "at") };
        let gives = match s.name.as_str() { "vitals" => "memory and graphics cards", "fab capacity" => "state, cores, load, jobs, holds, the queue", _ => "the boxes, when fab does not answer" };
        vec![esc(&s.name), gives.into(), if s.state == "ok" { age(at) } else { unread() }, file_of(&s.path)]
    }).collect();
    let kpi_why = match kpis { Ok(_) => None, Err(LoadErr::Missing) => Some("not written yet".to_owned()), Err(LoadErr::Unreadable) => Some("could not be read".to_owned()) };
    let whys: Vec<Option<String>> = data.sources.iter().map(|s| s.why.clone()).chain([kpi_why, history.as_ref().err().cloned()]).collect();
    rows.push(vec!["box kpis".into(), "five KPIs and per-box thread use".into(), kpis.as_ref().map_or_else(|_| unread(), |k| age(Some(k.generated_at))), file_of(&box_kpis::data_path(settings).display().to_string())]);
    rows.push(vec!["history".into(), "every chart, past holds".into(), history.as_ref().map_or_else(|_| unread(), |h| age(Some(h.generated))), file_of(&crate::node_history::data_path(settings).display().to_string())]);
    let mut out = String::from("<h2>Readings <small>where each number comes from and how old it is</small></h2>");
    let col = Column::of("Why not", whys.iter().map(|w| w.as_deref()));
    let rows = rows.into_iter().zip(&whys).map(|(mut cells, why)| { cells.push(esc(why.as_deref().unwrap_or("it was read"))); col.row(cells, 4) }).collect();
    out.push_str(&table(&col.row(vec!["Source", "Gives", "Age", "Read from", "Why not"], 4), rows));
    if let Ok(h) = history {
        let shown: Vec<&str> = arr_field(doc, "nodes").iter().map(|n| sv(n, "host")).collect();
        let beyond: Vec<&str> = h.nodes.keys().map(String::as_str).filter(|n| !shown.contains(n)).collect();
        if !beyond.is_empty() { let _ = write!(out, "<p class=\"sub\">The history also holds machines fab does not list now: {}.</p>", esc(&beyond.join(", "))); }
    }
    let idle = history.as_ref().ok().and_then(|h| h.idle_frac).map_or_else(|| "a set share".into(), |f| format!("{:.0}%", f * 100.0));
    let _ = write!(out, "<h2>How to read the charts</h2><p>Claimed cores are what fab held for each job, averaged over each column: the grant, or less once the job's kind is measured. \
        Used cores are what fab's jobs used, from their processor counters between two passes; a gap is a pass without a reading, never idle. \
        The capacity line is what each placement read then; the number beside it is fab's now. Memory used by metered jobs is known only for jobs that finished, for about a day. \
        Load is tasks waiting, for a disk too, over the box's threads, so a box can read over 100% beside idle processors. \
        A grey stretch was held; a hatched one was held while its load stayed under {idle} of its capacity. A stretch without a sample was not read, never idle.</p>\
        <p class=\"sub\">Raw documents: <a href=\"{}\">box-kpis.json</a> · <a href=\"{}\">history.json</a>.</p>", box_kpis::DATA_PATH, crate::node_history::DATA_PATH);
    out
}

pub(crate) fn draw(data: &PageData, settings: &ConsoleSettings, query: &Map<String, Value>, press: bool, signed_in: bool, bookings: Bookings) -> String {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let kpis = box_kpis::load(settings).map(|k| if signed_in { k } else { std::sync::Arc::new(k.unsigned()) });
    let mut names: Vec<String> = arr_field(doc, "nodes").iter().map(|n| sv(n, "host").to_owned()).collect();
    if let Ok(k) = &kpis {
        for b in &k.boxes {
            if !b.host.is_empty() && !names.iter().any(|n| n == &b.host) { names.push(b.host.clone()); }
        }
    }
    let zone = owner_zone(settings);
    let view = View { signed_in, ..View::read(query, &names, now(), &zone) };
    let history = crate::node_history::load(settings);
    let body = match view.tab {
        _ if sopt(doc, "off").is_some() => format!("<p class=\"sub\">{}.</p>", esc(sv(doc, "off"))),
        "queue" if data.state != "unknown" => queue(doc, &view),
        "holds" => holds(doc, &view, &history, &zone),
        "readings" => readings(data, doc, &history, &kpis, settings),
        _ if data.state == "unknown" && kpis.is_err() => format!("<p class=\"notice warn\">Not read: {}</p>", esc(&crate::pages_b1::unread_why(data))),
        _ => boxes(doc, &view, &history, &kpis, settings, press, bookings),
    };
    format!("{}{}", crate::navplan::strip_on("nodes", crate::navplan::Here { route: ROUTE, on: Some(view.tab), keep: &view.keep(), held: &[] }, false), look::sheet(view.tab, &body))
}

fn read_pack_vitals(settings: &ConsoleSettings) -> Option<Value> {
    let path = crate::node_history::dir(settings).join("vitals.json");
    let (bytes, false) = fleetd_infra::fs::read_no_follow(&path, 2 * 1024 * 1024, false).ok()? else { return None };
    serde_json::from_slice::<Value>(&bytes).ok().filter(Value::is_object)
}

/// A clock is read with the temperatures, every few minutes.
const CLOCK_STALE_S: f64 = 1800.0;

/// The highest clock a machine allows now against what it should, in the words its reader wrote. For 15 days the hub stood
/// at half its clock and no page showed it.
fn clock_line(node: &Value, now_s: f64) -> Option<String> {
    let clock = &node["clock"];
    let text = sopt(clock, "text").map(str::trim).filter(|t| !t.is_empty())?;
    let text = esc(&text.chars().take(160).collect::<String>());
    Some(match fopt(clock, "at").map(|at| (now_s - at).max(0.0)) {
        Some(old) if old <= CLOCK_STALE_S => text,
        Some(old) => format!("<em>not read since {} ago</em>, then: {text}", age_hm(old)),
        None => format!("<em>no time of reading</em>: {text}"),
    })
}

fn serving_workloads(node: &Value) -> Vec<String> {
    arr_field(node, "workloads").iter().filter_map(|w| {
        let (kind, name, status) = (sv(w, "kind"), sv(w, "name"), sv(w, "status"));
        let keep = kind != "sustained-proc" || ["serve", "llama", "vllm", "sglang", "ollama"].iter().any(|k| name.contains(k));
        (keep && !name.is_empty()).then(|| if status.is_empty() { name.to_owned() } else { format!("{name} ({status})") })
    }).take(6).collect()
}

/// Folded Energy (`work_per_kwh`) panel from history.json (moved from history.html).
fn energy_panel(h: &History, zone: &Zone) -> String {
    let Some(wk) = &h.work_per_kwh else { return String::new() };
    let span_row = |label: &str, s: &crate::node_history::EnergySpan| -> String {
        let per_t = match (s.kwh_per_landed_ticket, s.ticket_err) {
            (Some(v), Some(e)) => format!("{v:.3} &plusmn; {e:.3} kWh"),
            (Some(v), None) => format!("{v:.3} kWh"),
            _ => "<em>not read</em>".into(),
        };
        let ch_kwh = s.landed_core_h_per_kwh.map_or_else(unread, |v| format!("{v:.2}"));
        let fab_kwh = s.kwh.map_or_else(unread, |v| format!("{v:.1} kWh ({:.0}% meas.)", s.measured.unwrap_or(0.0) * 100.0));
        let other = format!("{} non-fab &middot; {} cards", s.not_fab_kwh.map_or_else(unread, |v| format!("{v:.1}")), s.cards_kwh.map_or_else(unread, |v| format!("{v:.1}")));
        format!("<tr><td><b>{label}</b></td><td>{per_t}</td><td>{ch_kwh}</td><td>{fab_kwh}</td><td>{other}</td></tr>")
    };
    let mut body = String::new();
    let mut rows = String::new();
    if let Some(s) = &wk.h24 { rows.push_str(&span_row("Last 24 h", s)); }
    if let Some(s) = &wk.d7 { rows.push_str(&span_row("Last 7 d", s)); }
    if !rows.is_empty() {
        let _ = write!(body, "<div class=\"scroll\"><table class=\"cols\"><thead><tr><th>Window</th><th>kWh / landed</th><th>Landed core-h / kWh</th><th>Fab energy</th><th>Other kWh</th></tr></thead><tbody>{rows}</tbody></table></div>");
    }
    if let Some(s) = wk.h24.as_ref().filter(|s| !s.where_kwh.is_empty()) {
        let tot: f64 = s.where_kwh.values().copied().filter(|v| *v > 0.0).sum::<f64>().max(0.001);
        let parts: Vec<String> = s.where_kwh.iter().map(|(k, v)| format!("{}: <b>{:.1}</b> kWh ({:.0}%)", esc(&k.replace('_', " ")), v, v / tot * 100.0)).collect();
        let _ = write!(body, "<p class=\"sub\">Where 24 h energy went: {}.</p>", parts.join(" &middot; "));
    }
    if !wk.days.is_empty() {
        let mut drows = String::new();
        for d in wk.days.iter().rev().take(7) {
            let day = look::moment_in(zone, d.from);
            let _ = write!(drows, "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&day),
                d.kwh_per_landed_ticket.map_or_else(unread, |v| format!("{v:.3}")),
                d.landed_core_h_per_kwh.map_or_else(unread, |v| format!("{v:.2}")),
                d.kwh.map_or_else(unread, |v| format!("{v:.1} kWh")));
        }
        let _ = write!(body, "<div class=\"scroll\"><table class=\"cols\"><thead><tr><th>Day</th><th>kWh / landed</th><th>Core-h / kWh</th><th>Total</th></tr></thead><tbody>{drows}</tbody></table></div>");
    }
    let mut unpriced: BTreeSet<&str> = BTreeSet::new();
    for s in [wk.h24.as_ref(), wk.d7.as_ref()].into_iter().flatten() {
        for b in &s.unpriced_boxes { unpriced.insert(b.as_str()); }
    }
    if !unpriced.is_empty() {
        let _ = write!(body, "<p class=\"notice warn\">Unpriced boxes: {}.</p>", esc(&unpriced.into_iter().collect::<Vec<_>>().join(", ")));
    }
    for err in &wk.errors {
        let _ = write!(body, "<p class=\"notice warn\">{}</p>", esc(err));
    }
    if body.is_empty() { return String::new(); }
    let summary = wk.h24.as_ref().and_then(|s| s.kwh_per_landed_ticket).map_or_else(
        || "Energy (work per kWh)".to_owned(),
        |v| format!("Energy &mdash; {v:.3} kWh per landed change (24 h)"),
    );
    format!("<details class=\"quiet\"><summary>{summary}</summary>{body}</details>")
}

/// Folded Land rung (`push-proof`) starvation panel from history.json (moved from history.html).
fn push_proof_panel(h: &History, w: &Window, zone: &Zone) -> String {
    let mut checks: Vec<(&str, &Job, f64, Option<f64>)> = Vec::new();
    for (host, list) in &h.jobs {
        for j in list {
            if !j.is_push_proof || w.overlap(j.start, j.end) <= 0.0 { continue; }
            let wall_s = (j.end - j.start).max(0.0);
            let frac = j.used_cores.filter(|_| j.granted > 0.0).map(|u| f64::from(u / j.granted));
            checks.push((host.as_str(), j, wall_s, frac));
        }
    }
    if checks.is_empty() { return String::new(); }
    let mut walls: Vec<f64> = checks.iter().map(|c| c.2).collect();
    walls.sort_by(f64::total_cmp);
    let med_min = walls[walls.len() / 2] / 60.0;
    let metered: Vec<f64> = checks.iter().filter_map(|c| c.3).collect();
    let starved = metered.iter().filter(|f| **f >= 0.90).count();
    let used_pct = if metered.is_empty() { "not read".to_owned() } else { format!("{:.0}%", metered.iter().sum::<f64>() / metered.len() as f64 * 100.0) };
    checks.sort_by(|a, b| b.3.unwrap_or(-1.0).total_cmp(&a.3.unwrap_or(-1.0)).then_with(|| b.2.total_cmp(&a.2)));
    let mut rows = String::new();
    for (host, j, wall_s, frac) in checks.iter().take(10) {
        let pct = frac.map_or_else(unread, |f| format!("{:.0}%{}", f * 100.0, if f >= 0.90 { " (pegged)" } else { "" }));
        let _ = write!(rows, "<tr><td><code>{}</code></td><td>{:.1}m</td><td>{}c</td><td>{pct}</td><td>{}</td></tr>",
            esc(host), wall_s / 60.0, nice(f64::from(j.granted)), esc(&look::moment_in(zone, j.start)));
    }
    format!(
        "<details class=\"quiet\"><summary>Land rung (push-proof) &mdash; {} checks, median {med_min:.1}m, {starved} pegged &ge;90% of grant</summary>\
         <p class=\"sub\">Mean used share of grant over {} metered push-proof checks: <b>{used_pct}</b>.</p>\
         <div class=\"scroll\"><table class=\"cols\"><thead><tr><th>Box</th><th>Wall</th><th>Grant</th><th>Used</th><th>Started</th></tr></thead><tbody>{rows}</tbody></table></div></details>",
        checks.len(), metered.len()
    )
}

/// Folded Other machines & services panel from pack-vitals/vitals.json (moved from vitals.html).
fn services_panel(pv: &Value, fab_names: &BTreeSet<String>) -> String {
    let mut body = String::new();
    let nodes = arr_field(pv, "nodes");
    let others: Vec<&Value> = nodes.iter().filter(|n| !fab_names.contains(sv(n, "host"))).collect();
    if !others.is_empty() {
        let mut rows = String::new();
        for n in &others {
            let reach = match n.get("reachable").and_then(Value::as_bool) { Some(true) => "up", Some(false) => "unreachable", None => "not read" };
            let ram = match (sopt(n, "ram_free"), fopt(n, "ram_gb")) { (Some(f), Some(t)) => format!("{f} / {}G", nice(t)), (_, Some(t)) => format!("{}G", nice(t)), _ => "not read".into() };
            let w = esc(&serving_workloads(n).join(", ")) + &clock_line(n, now()).map_or_else(String::new, |c| format!("<br><small>Clock: {c}</small>"));
            let _ = write!(rows, "<tr><td><code>{}</code></td><td>{}</td><td>{reach}</td><td>{}</td><td>{}</td></tr>",
                esc(sv(n, "host")), esc(sv(n, "role")), esc(&ram), w);
        }
        let _ = write!(body, "<h3>Other machines ({})</h3><div class=\"scroll\"><table class=\"cols\"><thead><tr><th>Machine</th><th>Role</th><th>Reachable</th><th>Memory</th><th>Workloads</th></tr></thead><tbody>{rows}</tbody></table></div>", others.len());
    }
    let mut gov_rows = String::new();
    for n in nodes {
        let Some(g) = n.get("governance").and_then(Value::as_object) else { continue };
        let req = g.get("required").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        if req.is_empty() { continue; }
        let all_ok = g.get("all_active").and_then(Value::as_bool) == Some(true);
        let bad: Vec<&str> = g.get("timers").and_then(Value::as_array).into_iter().flatten()
            .filter(|t| t.get("required").and_then(Value::as_bool) == Some(true) && t.get("active").and_then(Value::as_bool) != Some(true))
            .map(|t| sv(t, "unit")).filter(|u| !u.is_empty()).collect();
        let state = if all_ok && bad.is_empty() { format!("<span class=\"pill ok\">all {} active</span>", req.len()) }
            else { format!("<span class=\"pill bad\">stopped: {}</span>", esc(&bad.join(", "))) };
        let _ = write!(gov_rows, "<tr><td><code>{}</code></td><td>{state}</td></tr>", esc(sv(n, "host")));
    }
    if !gov_rows.is_empty() {
        let _ = write!(body, "<h3>Governance timers</h3><div class=\"scroll\"><table class=\"cols\"><thead><tr><th>Machine</th><th>Required timers</th></tr></thead><tbody>{gov_rows}</tbody></table></div>");
    }
    let runners = pv.pointer("/ci_runners/runners").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if !runners.is_empty() {
        let items: Vec<String> = runners.iter().map(|r| {
            let st = if r.get("busy").and_then(Value::as_bool) == Some(true) { "busy" } else { sv(r, "status") };
            format!("<code>{}</code> ({})", esc(sv(r, "name")), esc(st))
        }).collect();
        let _ = write!(body, "<h3>CI runners ({})</h3><p class=\"sub\">{}</p>", runners.len(), items.join(" &middot; "));
    }
    if let Some(pa) = pv.pointer("/placement_audit/summary").and_then(Value::as_object) {
        let (ok, tot, mov) = (pa.get("ok").and_then(Value::as_u64).unwrap_or(0), pa.get("total").and_then(Value::as_u64).unwrap_or(0), pa.get("movable_now").and_then(Value::as_u64).unwrap_or(0));
        let _ = write!(body, "<h3>Placement audit</h3><p class=\"sub\"><b>{ok}</b> of <b>{tot}</b> placed well &middot; <b>{mov}</b> movable now.</p>");
    }
    if body.is_empty() { String::new() } else { format!("<details class=\"quiet\"><summary>Other machines &amp; services</summary>{body}</details>") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_machine_probe_keeps_its_sample_time() {
        let sampled = 1000.0;
        let data = PageData::ready(Vec::new(), Map::from_iter([("document".into(), json!({
            "at": 1010.0, "basis": "fab", "nodes": [{"host":"box-a", "state":"UP", "online_cpus":8,
            "probe":{"sampled_at":sampled, "stale_s":10.0, "measured_idle_pct":5.0}}]
        }))]));
        let settings = ConsoleSettings { node_history_dir: std::env::temp_dir().join(format!("fleet-machine-stamp-no-kpis-{}", std::process::id())).to_string_lossy().into_owned(), ..Default::default() };
        let first = pictured(&data, &settings, 1010.0);
        let later = pictured(&data, &settings, 1311.0);
        assert_eq!(first[0]["read_at"].as_f64(), Some(sampled));
        assert_eq!(first[0]["state"], "busy");
        assert_eq!(later[0]["read_at"].as_f64(), Some(sampled));
        assert_eq!(later[0]["state"], "unknown");
        assert!(later[0]["busy"].is_null());
        let load_only = PageData::ready(Vec::new(), Map::from_iter([("document".into(), json!({
            "at": 1010.0, "basis": "fab", "nodes": [{"host":"box-b", "state":"UP", "online_cpus":8,
            "probe":{"load":8.0}}]
        }))]));
        let fresh = pictured(&load_only, &settings, 1010.0);
        assert_eq!(fresh[0]["read_at"].as_f64(), Some(1010.0));
        assert_eq!(fresh[0]["state"], "busy");
        let aged = pictured(&load_only, &settings, 1311.0);
        assert_eq!(aged[0]["read_at"].as_f64(), Some(1010.0));
        assert_eq!(aged[0]["state"], "unknown");
        assert!(aged[0]["busy"].is_null());
    }
}
