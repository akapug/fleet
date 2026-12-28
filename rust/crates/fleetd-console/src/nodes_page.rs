//! What a box offers NOW is fab's own capacity reply (estate_readers read_nodes), with memory and cards from vitals;
//! what it did over time is the history document (crate::node_history). The two never stand in for each other.
//!
//! EVERY CHOICE IS IN THE ADDRESS: tab, order, open boxes, range, colouring. Each control is a plain link that keeps the
//! rest, so a view can be kept or sent, the Back button undoes it, and nothing here needs a script. An unknown word
//! falls back to the default. A value nobody read says "not read", never 0.

use crate::backing::PageData;
use crate::look::{self, nice, Band, Ink, Layer, Track};
use crate::node_history::{History, Hold, Job, Window, STALE_S as HISTORY_STALE_S};
use crate::pages_b2::{arr_field, fopt, qenc, qv, sopt, sv, uopt};
use crate::render::esc;
use crate::settings::ConsoleSettings;
use crate::signed::{self, Column, SIGN_IN};
use fleetd_infra::time::{age_hm, Zone};
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const ROUTE: &str = "/nodes";
pub(crate) const TABS: [(&str, &str); 3] = [("boxes", "Boxes"), ("queue", "Queue"), ("holds", "Holds")];
/// Every tab address the page answers.
const EVERY_TAB: [(&str, &str); 4] = [("boxes", "Boxes"), ("queue", "Queue"), ("holds", "Holds"), ("readings", "Readings")];
const RANGES: [(&str, f64); 4] = [("6h", 21_600.0), ("24h", 86_400.0), ("3d", 259_200.0), ("7d", 604_800.0)];
/// The range of a bare address, an index into RANGES.
const RANGE_FIRST: usize = 1;
/// The orders, each with whether its first press runs from the highest down.
const SORTS: [(&str, bool); 4] = [("free", true), ("load", true), ("jobs", true), ("name", false)];
const GROUPS: [&str; 3] = ["kind", "project", "none"];
const TRACKS: [(&str, &str); 4] = [("cores", "Cores"), ("mem", "Memory"), ("jobs", "Jobs"), ("load", "Load")];
const KINDS: [&str; 4] = ["TEST", "BUILD", "LAND", "other"];
const KIND_COLORS: [&str; 4] = ["var(--c-other)", "var(--c-build)", "var(--c-land)", "var(--c-quiet)"];
/// Buckets across an opened box's tracks and across a row's small one.
const BUCKETS: usize = 240;
/// The memory chart's top, over the most that was asked or in use: room above the line.
const MEM_HEADROOM: f64 = 1.25;
/// And at least this share of the box, so a quiet box does not draw a small job as a full one.
const MEM_TOP_FLOOR: f64 = 0.1;
const SPARK_BUCKETS: usize = 96;
const RANGE_MIN_S: f64 = 120.0;
/// Rows a table of the past draws before it says how many more there are.
const ROWS_MAX: usize = 15;

/// What the address asks for.
#[derive(Clone, PartialEq)]
struct View {
    tab: &'static str,
    sort: usize,
    down: bool,
    open: Vec<String>,
    range: usize,
    /// A fixed stretch, which stands in place of the range.
    fixed: Option<(f64, f64)>,
    by: usize,
    show: [bool; 4],
    hide: Vec<String>,
    /// Whether the reader has a session: the history's reasons are no page data, so crate::signed never passes them.
    signed_in: bool,
}

impl View {
    /// `names` are the boxes there are: an open or hidden one that is not among them is dropped.
    fn read(query: &Map<String, Value>, names: &[&str], now: f64) -> View {
        let place = |key: &str, words: &[&str], first: usize| words.iter().position(|w| *w == qv(query, key)).unwrap_or(first);
        let boxes = |key: &str| -> Vec<String> {
            let asked: Vec<&str> = qv(query, key).split(',').collect();
            names.iter().filter(|n| asked.contains(n)).map(|n| (*n).to_owned()).collect()
        };
        let sort = place("sort", &SORTS.map(|s| s.0), 0);
        let shown: Vec<&str> = qv(query, "show").split(',').collect();
        let show = TRACKS.map(|(key, _)| shown.contains(&key));
        let fixed = instant(qv(query, "from")).map(|from| (from, instant(qv(query, "to")).unwrap_or(now))).filter(|(from, to)| to - from >= RANGE_MIN_S);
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

    /// Everything but the tab, as the address says it; a default is left out.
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
        if self.show != [true; 4] { out.push(("show", TRACKS.iter().zip(self.show).filter(|(_, on)| *on).map(|(t, _)| t.0).collect::<Vec<_>>().join(","))); }
        if !self.hide.is_empty() { out.push(("hide", list(&self.hide))); }
        out
    }

    fn keep(&self) -> String { self.asks().iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&") }

    /// This view with one thing changed, as an escaped address.
    fn with(&self, change: impl FnOnce(&mut View)) -> String {
        let mut next = self.clone();
        change(&mut next);
        let tab = if next.tab == TABS[0].0 { String::new() } else { format!("tab={}", next.tab) };
        let ask = [tab, next.keep()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("&");
        esc(&if ask.is_empty() { ROUTE.to_owned() } else { format!("{ROUTE}?{ask}") })
    }

    /// The stretch the charts cover, ending at the history's own newest moment.
    fn window(&self, newest: f64, buckets: usize) -> Window {
        let (from, to) = self.fixed.unwrap_or((newest - RANGES[self.range].1, newest));
        Window { from, to, buckets }
    }
}

fn instant(s: &str) -> Option<f64> {
    if (9..=11).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) { return s.parse().ok(); }
    let wall = fleetd_infra::time::parse_ts_epoch(s).filter(|wall| *wall >= 0.0)? as i64;
    let zone = Zone::local();
    let guess = wall - zone.offset_at(wall);
    Some((wall - zone.offset_at(guess)) as f64)
}

/// The same moment as a date field takes it.
fn field(epoch: f64) -> String {
    let at = epoch as i64;
    let local = at + Zone::local().offset_at(at);
    let (y, m, d) = fleetd_infra::time::civil_from_days(local.div_euclid(86_400));
    let s = local.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}", s / 3600, s % 3600 / 60)
}

use fleetd_infra::time::now_epoch as now;
fn age(at: Option<f64>) -> String { at.map_or_else(|| "not read".into(), |at| age_hm(now() - at)) }
fn unread() -> String { "<em>not read</em>".into() }
fn said(v: Option<f64>) -> String { v.map_or_else(unread, nice) }
fn pct(part: f64, whole: f64) -> f64 { if whole > 0.0 { (part / whole * 100.0).clamp(0.0, 100.0) } else { 0.0 } }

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
    /// A number, or a number written as text (an older capacity document).
    fn load(&self) -> Option<f64> { let l = &self.row["probe"]["load"]; l.as_f64().or_else(|| l.as_str()?.parse().ok()) }
    fn threads(&self) -> Option<f64> { fopt(self.row, "online_cpus").or_else(|| fopt(self.row, "threads")).filter(|n| *n > 0.0) }
    /// Load as a share of the box's threads: what "overloaded" is measured by.
    fn load_pct(&self) -> Option<f64> { Some(self.load()? / self.threads()? * 100.0) }
    fn holds(&self) -> &'a [Value] { arr_field(self.row, "holds") }
}

/// The boxes in the asked order. A box whose value was not read comes last either way: unread is not the lowest.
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

/// The name the history knows a box by. fab calls this machine `local`; vitals knows its hostname, and the collector may
/// know it by a third name, which only its hardware gives away: one box of the history that fab does not name, with the
/// same threads and memory. That match is an inference, so the page says it (the second value).
fn history_name<'h>(n: &Node, nodes: &[Node], h: &'h History) -> Option<(&'h str, bool)> {
    let known = |name: &str| h.jobs.contains_key(name) || h.samples.get(name).is_some_and(|s| !s.is_empty());
    let named = |name: &str| h.nodes.get_key_value(name).map(|(k, _)| k.as_str()).filter(|k| known(k));
    if let Some(name) = named(n.name).or_else(|| named(sv(n.row, "also"))) { return Some((name, false)); }
    let (threads, ram) = (fopt(n.row, "threads")?, fopt(&n.row["ram"], "total_gb")?);
    if sv(n.row, "also").is_empty() { return None; }
    let mut alike = h.nodes.iter().filter(|(name, f)| f.threads == Some(threads) && f.ram_gb == Some(ram) && known(name) && !nodes.iter().any(|o| o.name == name.as_str()));
    match (alike.next(), alike.next()) { (Some((name, _)), None) => Some((name, true)), _ => None }
}

/// The cores in use on a box, and the running jobs that number leaves out.
fn in_use(n: &Node, nodes: &[Node], h: Option<&History>) -> (Option<f64>, u64) {
    let counted = h.and_then(|h| h.samples.get(history_name(n, nodes, h)?.0)?.iter().rev().find_map(|s| Some((s.t, s.used_cores?))))
        .filter(|(t, _)| now() - t <= HISTORY_STALE_S).map(|(_, used)| f64::from(used));
    match counted { Some(used) => (Some(used), 0), None => (n.running("busy_cores"), uopt(&n.row["running"], "busy_unread").unwrap_or(0)) }
}

/// How the jobs are coloured: the groups' names and colours, and each job's group.
struct Colouring<'h> { names: Vec<String>, colors: Vec<&'static str>, of: Box<dyn Fn(&Job) -> usize + 'h> }

fn colouring<'h>(view: &View, h: &'h History, w: &Window) -> Colouring<'h> {
    match GROUPS[view.by] {
        "project" => {
            // The console's one project rule (crate::activity_lanes): every project in the range is its own band under the
            // Activity page's name for it and in the colour it wears there.
            let ran = h.jobs.values().flatten().filter(|j| w.overlap(j.start, j.end) > 0.0);
            let mut names: Vec<String> = ran.map(|j| crate::activity_lanes::project_name(h.projects.get(usize::from(j.project)).map_or("", String::as_str)))
                .collect::<BTreeSet<_>>().into_iter().collect();
            if names.is_empty() { names.push("no project".into()); }
            let colors = crate::activity_lanes::project_colours(&names);
            let at: BTreeMap<String, usize> = names.iter().enumerate().map(|(i, n)| (n.clone(), i)).collect();
            // Every job the colouring sees overlaps the range, so its project is named; 0 only if that ever stops holding.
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

/// One group's layer per colour, leaving out a group that has nothing in the range.
fn fills(h: &History, w: &Window, jobs: &[&Job], c: &Colouring, value: impl Fn(&Job) -> f32) -> Vec<Layer> {
    let mut out: Vec<Layer> = h.stack(w, jobs, c.names.len(), value, &c.of).into_iter().enumerate()
        .map(|(i, values)| Layer { label: c.names[i].clone(), said: String::new(), color: c.colors[i.min(c.colors.len() - 1)], ink: Ink::Fill, values }).collect();
    out.retain(|l| l.values.iter().any(|v| v.is_some_and(|v| v > 0.0)));
    out
}

fn line(label: &str, said: String, color: &'static str, ink: Ink, values: Vec<Option<f64>>) -> Layer { Layer { label: label.into(), said, color, ink, values } }
/// The newest bucket that was read.
fn last(values: &[Option<f64>]) -> Option<f64> { values.iter().rev().copied().flatten().next() }
fn total(layers: &[Layer], i: usize) -> f64 { layers.iter().filter_map(|l| l.values.get(i).copied().flatten()).sum() }

/// Why a box was held, which is somebody's words: only a session reads it.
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

/// The row's small chart: cores claimed under the capacity, and what the jobs used.
fn spark(h: &History, w: &Window, name: &str, c: &Colouring, budget: Option<f64>, signed_in: bool) -> String {
    let jobs: Vec<&Job> = h.jobs_of(name).iter().filter(|j| w.overlap(j.start, j.end) > 0.0).collect();
    let mut layers = fills(h, w, &jobs, c, |j| j.claimed);
    layers.push(line("used", String::new(), "var(--fg)", Ink::Line, h.sampled(w, name, |s| s.used_cores)));
    if layers.iter().all(|l| l.values.iter().all(Option::is_none)) { return "<em>no reading in this range</em>".into(); }
    look::spark(&Track { name: "Cores claimed and used", top: budget.unwrap_or(1.0), from: w.from, to: w.to, layers: &layers, bands: &bands(h, w, name, signed_in) })
}

/// The four tracks of an opened box under one line of facts.
fn opened(n: &Node, name: &str, guessed: bool, h: &History, w: &Window, c: &Colouring, view: &View) -> String {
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
        // What the box offers now is fab's word; the line is what each placement read, and the two can differ for days.
        let then = match (last(&cap), n.budget()) { (Some(then), Some(now)) if then != now => format!("{} now, {} at the last placement", nice(now), nice(then)), (_, now) => plain(now) };
        cores.push(line("capacity", then, "var(--mut)", Ink::Line, cap));
        if over { cores.push(line("claim limit", plain(last(&limit)), "var(--mut)", Ink::Dash, limit)); }
        cores.push(line("used", plain(last(&used)), "var(--fg)", Ink::Line, used));
        draw("Cores", n.budget().unwrap_or(1.0), &cores);
    }
    if view.show[1] {
        let mut mem = fills(h, w, &jobs, c, |j| j.mem_gb);
        let total_gb = fopt(&n.row["ram"], "total_gb").or_else(|| h.nodes.get(name).and_then(|f| f.ram_gb)).filter(|g| *g > 0.0);
        let (in_use, used) = (h.sampled(w, name, |s| s.ram_gb), h.metered(w, &jobs, |j| j.used_mem_gb));
        // The scale follows what was asked or in use, so a 1 TB box still shows its jobs.
        let high = (0..w.buckets).map(|i| total(&mem, i).max(in_use[i].unwrap_or(0.0))).fold(1.0, f64::max);
        let asked = high * MEM_HEADROOM;
        let top = total_gb.map_or(asked, |t| t.min(asked.max(t * MEM_TOP_FLOOR)));
        mem.push(line("in use on the box", gb(last(&in_use)), "var(--mut)", Ink::Line, in_use));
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

    // Used of claimed, both sides over the same metered jobs.
    let (mut used_s, mut claimed_s, mut metered) = (0.0, 0.0, 0);
    for j in &jobs { if let Some(used) = j.used_cores { let s = w.overlap(j.start, j.end); used_s += f64::from(used) * s; claimed_s += f64::from(j.claimed) * s; metered += 1; } }
    let idle: f64 = h.held_idle.iter().filter(|x| x.node == name).map(|x| w.overlap(x.start, x.end)).sum();
    let mut facts = format!("<b>{}</b> jobs · claimed <b>{}</b> cores on average, <b>{}</b> at most", jobs.len(), nice(mean), nice(peak));
    if claimed_s > 0.0 { let _ = write!(facts, " · used <b>{:.0}%</b> of what it claimed ({metered} metered jobs, {} of {} core-hours)", used_s / claimed_s * 100.0, nice(used_s / 3600.0), nice(claimed_s / 3600.0)); }
    else { facts.push_str(" · no metered job in this range"); }
    if idle > 0.0 { let _ = write!(facts, " · <b class=\"hot\">held but idle {} h</b>", nice(idle / 3600.0)); }
    let _ = write!(facts, " · {} threads", n.threads().map_or_else(|| "not read".into(), nice));
    if guessed { let _ = write!(facts, " · the history calls this machine {}, matched by its threads and memory", esc(name)); }
    format!("<p class=\"sub\">{facts} · <a href=\"{}\">hide this box</a></p>{tracks}{}", view.with(|v| { v.open.retain(|o| o != n.name); v.hide.push(n.name.to_owned()); }), look::span_axis(w.from, w.to))
}

/// The line of answers over the boxes.
fn figures(nodes: &[Node], doc: &Value, view: &View, h: Option<&History>) -> String {
    let up: Vec<&Node> = nodes.iter().filter(|n| n.up()).collect();
    let sum = |of: &dyn Fn(&Node) -> Option<f64>| -> String {
        let read: Vec<f64> = up.iter().filter_map(|n| of(n)).collect();
        if read.is_empty() { return unread(); }
        let left = up.len() - read.len();
        format!("{}{}", nice(read.iter().sum()), if left > 0 { format!(" <small>({left} not read)</small>") } else { String::new() })
    };
    let mut out = format!("<p class=\"figs\"><span><b>{} of {}</b> machines up</span><span><b>{}</b> cores free of the {} the build runner hands out</span>", up.len(), nodes.len(), sum(&|n| n.free()), sum(&|n| n.budget().or(Some(0.0))));
    let _ = write!(out, "<span><b>{}</b> in use</span>", sum(&|n| in_use(n, nodes, h).0));
    let _ = write!(out, "<span><a href=\"{}\">{}</a>{}</span>", view.with(|v| v.tab = "queue"), esc(&crate::pages_b2::queue_count_words(&doc["queue"])), uopt(&doc["queue"], "oldest_wait_s").filter(|_| doc["queue"]["queued"] != 0).map(|s| format!(", oldest waiting for room {}", age_hm(s as f64))).unwrap_or_default());
    if let Some((n, pct)) = up.iter().filter_map(|n| Some((n, n.load_pct()?))).max_by(|a, b| a.1.total_cmp(&b.1)) {
        let _ = write!(out, "<span>busiest {} <b{}>{pct:.0}%</b></span>", esc(n.name), if pct > 100.0 { " class=\"hot\"" } else { "" });
    }
    let held: Vec<&str> = nodes.iter().filter(|n| n.state == "MAINT").map(|n| n.name).collect();
    if !held.is_empty() { let _ = write!(out, "<span><b class=\"hot\">{}</b> in maintenance: {}</span>", held.len(), esc(&held.join(", "))); }
    out + "</p>"
}

fn controls(view: &View, w: Option<&Window>, names: &[&str]) -> String {
    let mut out = String::from("<div class=\"ctl\"><span>Range");
    for (i, (word, _)) in RANGES.iter().enumerate() { out.push_str(&look::choice(view.fixed.is_none() && view.range == i, &view.with(|v| { v.range = i; v.fixed = None; }), word)); }
    // The charts' axis speaks the host's wall clock; the range names its zone designation, as the activity chart's does.
    if let Some(abbr) = w.map(|w| Zone::local().abbr_at(w.to as i64)).filter(|a| !a.is_empty()) {
        let _ = write!(out, " <small>({})</small>", esc(&abbr));
    }
    out.push_str("</span>");
    if let Some(w) = w {
        // Two date fields took two lines of a phone before the first box; a drag across a chart asks for the same.
        let _ = write!(out, "<details class=\"stretch\"{}><summary>Other dates</summary><form method=\"get\" action=\"{ROUTE}\">", if view.fixed.is_some() { " open" } else { "" });
        for (k, v) in view.asks().iter().filter(|(k, _)| !matches!(*k, "from" | "to" | "range")) {
            // A list is the one value whose parts are encoded for an address; a form encodes them itself.
            let v = if matches!(*k, "open" | "hide") { if *k == "open" { view.open.join(",") } else { view.hide.join(",") } } else { v.clone() };
            let _ = write!(out, "<input type=\"hidden\" name=\"{k}\" value=\"{}\">", esc(&v));
        }
        let _ = write!(out, "<label>from <input type=\"datetime-local\" name=\"from\" value=\"{}\"></label><label>to <input type=\"datetime-local\" name=\"to\" value=\"{}\"></label><button>Show</button></form></details>", field(w.from), field(w.to));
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
    if view.open.len() + view.hide.len() < names.len() { let _ = write!(out, "<a href=\"{}\">open all</a>", view.with(|v| v.open = names.iter().filter(|n| !v.hide.iter().any(|h| h == *n)).map(|n| (*n).to_owned()).collect())); }
    for name in &view.hide { let _ = write!(out, "<a href=\"{}\">show {}</a>", view.with(|v| v.hide.retain(|h| h != name)), esc(name)); }
    out + "</span></div>"
}

/// What a hold that fab itself set for a power change says to a person; its reason is fab's own record, not words.
fn power_change(reason: &str) -> Option<&'static str> {
    let record = reason.strip_prefix("node-power:")?;
    let mode = serde_json::from_str::<Value>(record).ok();
    Some(match mode.as_ref().map(|m| sv(m, "mode")) {
        Some("down") => "powered off on purpose; it stays out until it is powered on",
        Some("sleep") => "being put to sleep",
        _ => "its power is being changed",
    })
}

fn node_press(n: &Node) -> String {
    // A booking is not a hold these doors end (`fab book` is its own), so Free stands only for a maintenance or RED hold.
    let freeable = n.holds().iter().any(|h| matches!(sv(h, "source"), "maint" | "red"));
    // fab says which boxes it has a power switch for; an older fab says nothing, and then the press asks it.
    let down = n.up() && n.row["power_bound"].as_bool() != Some(false);
    if !freeable && !down {
        return String::new();
    }
    let reason = n.holds().iter()
        .find(|h| sv(h, "source") == "maint")
        .or_else(|| n.holds().iter().find(|h| sv(h, "source") == "red"))
        .map(|h| sv(h, "reason"))
        .filter(|r| !r.is_empty());
    let mut fixed = serde_json::json!({"node": n.name});
    if let Some(reason) = reason {
        fixed["reason"] = serde_json::json!(reason);
    }
    let mut out = crate::press::form("/api/owner/node", &format!("node:{}", n.name), &fixed);
    // A power change ends once the box is on and ready, by `fab wake` and then `fab up`; a clear would only drop its fence.
    if n.holds().iter().any(|h| power_change(sv(h, "reason")).is_some()) {
        out.push_str(r#"<button name="action" value="up" data-busy="Powering on…">Power on</button>"#);
    } else if freeable {
        let _ = write!(out, r#"<button name="action" value="free" data-busy="Freeing…">Free</button>"#);
    }
    if down {
        let _ = write!(
            out,
            r#"<button name="action" value="down" class="risky" data-ask="Power {} off? It takes no work until Power on is pressed here." data-busy="Powering off…">Down</button>"#,
            esc(n.name)
        );
    }
    out + crate::press::END
}

/// One box's cells. Each carries its column's name for a phone, where a row stands as a block.
fn row(n: &Node, view: &View, chart: &str, (used, missing): (Option<f64>, u64), press: bool, held_col: bool) -> String {
    let open = view.open.iter().any(|o| o == n.name);
    let toggle = view.with(|v| if open { v.open.retain(|o| o != n.name) } else { v.open.push(n.name.to_owned()) });
    // An opened box is brought into sight: its charts can be under the last row of the screen.
    let toggle = if open { toggle } else { format!("{toggle}#{}", esc(&qenc(n.name))) };
    let state = match n.state { "UP" => String::new(), "" => " <span class=\"pill warn\">state not read</span>".into(), s => format!(" <span class=\"pill {}\">{}</span>", if is_down(s) { "bad" } else { "warn" }, match s { "MAINT" => "in maintenance".into(), "VISITED" => "visited: not probed".into(), s => esc(s) }) };
    let also = sopt(n.row, "also").map(|a| format!(" <small>{}</small>", esc(a))).unwrap_or_default();
    let cores = match (n.free(), n.budget()) {
        _ if !n.up() && !n.state.is_empty() => "no cores to offer".into(),
        (Some(free), Some(budget)) => format!("<b>{}</b> of {} cores free<div class=\"meter\"><i style=\"width:{:.0}%\"></i></div>", nice(free), nice(budget), pct(budget - free, budget)),
        (Some(free), None) if free > 0.0 => format!("<b>{}</b> cores free", nice(free)),
        (Some(_), None) => "no cores to offer".into(),
        (None, budget) => format!("{} of {} cores free", unread(), said(budget)),
    };
    let use_ = match (used, n.running("claimed_cores")) {
        (None, None) => unread(),
        (used, widths) => format!("{} / {}{}", said(used), said(widths), if missing > 0 { format!(" <small>{missing} job{} not read</small>", if missing == 1 { "" } else { "s" }) } else { String::new() }),
    };
    let load = match (n.load(), n.threads()) {
        (Some(load), Some(threads)) => { let p = load / threads * 100.0; format!("<b{}>{p:.0}%</b> <small>{load:.2} on {}</small>", if p > 100.0 { " class=\"hot\"" } else { "" }, nice(threads)) }
        (Some(load), None) => format!("{load:.2} <small>threads not read</small>"),
        (None, _) => unread(),
    };
    let ram = &n.row["ram"];
    let ram = match (fopt(ram, "free_gb"), fopt(ram, "total_gb")) { (None, None) => unread(), (free, total) => format!("{} <small>of {} GB</small>", said(free), said(total)) };
    let cards = arr_field(n.row, "gpu_cards");
    let gpu = if cards.is_empty() { "<em>none seen</em>".into() } else {
        cards.iter().map(|c| format!("<span title=\"{}\">{}% busy <small>{} of {} GB memory</small></span>", esc(sv(c, "name")), said(fopt(c, "busy_pct")), said(fopt(c, "mem_used_mb").map(|m| m / 1024.0)), said(fopt(c, "mem_total_mb").map(|m| m / 1024.0)))).collect::<Vec<_>>().join("<br>")
    };
    let mut note: Vec<String> = n.holds().iter().map(|x| format!("<span class=\"one\" title=\"{0}\">{0}</span><small>{1}</small>", esc(said_here(view, x)), until(x))).collect();
    if let Some(e) = sopt(n.row, "probe_error") { note.insert(0, format!("<span class=\"one hot\" title=\"{0}\">{0}</span>", esc(e))); }
    let cell = |label: &str, class: &str, body: &str| format!("<td data-l=\"{label}\" class=\"{class}\">{body}</td>");
    let presses = if press { format!("<td data-l=\"Press\" class=\"presses\">{}</td>", node_press(n)) } else { String::new() };
    let held_cell = if held_col { cell("Held or wrong", "note", &note.join("<br>")) } else { String::new() };
    format!(
        "<tr id=\"{}\"{}><td class=\"box\"><a href=\"{toggle}\" aria-expanded=\"{open}\">{}</a>{also}{state}</td>{}{}{}{}{}{}{}{}{}{}</tr>",
        esc(n.name), if open { " class=\"on\"" } else { "" }, esc(n.name),
        cell("Cores", "free", &cores), cell("Over the range", "chart", chart), cell("In use / may grow to", "", &use_), cell("Load", "", &load),
        cell("Jobs", "", &said(n.running("jobs"))), cell("Memory free", "", &ram), cell("Graphics card", "", &gpu), held_cell,
        cell("Read", "age", &fopt(&n.row["probe"], "stale_s").map_or_else(unread, |s| if s > HISTORY_STALE_S { format!("<b class=\"hot\">{} old, out of date</b>", age_hm(s)) } else { format!("{} old", age_hm(s)) })),
        presses
    )
}

/// The reason a hold or a waiting job gives in fab's own answer.
fn said_here<'a>(view: &View, row: &'a Value) -> &'a str { 
    let said = signed::said(!view.signed_in, row, &["reason"]).unwrap_or("no reason given");
    power_change(said).unwrap_or(said)
}

fn until(hold: &Value) -> String { fopt(hold, "expires_at").map_or_else(|| "no end said".into(), |t| format!("until {}", esc(&look::moment(t)))) }

fn boxes(doc: &Value, view: &View, history: &Result<std::sync::Arc<History>, String>, settings: &ConsoleSettings, press: bool) -> String {
    let nodes: Vec<Node> = arr_field(doc, "nodes").iter().map(Node::new).collect();
    let names: Vec<&str> = nodes.iter().map(|n| n.name).collect();
    let read = history.as_ref().ok().map(|h| &**h);
    let mut out = figures(&nodes, doc, view, read);
    if sv(doc, "basis") == "snapshot" {
        let _ = write!(out, "<p class=\"notice warn\">Not live: these are the last utilization snapshot's numbers, {} old. fab did not answer: {}</p>", esc(&age(fopt(doc, "at"))), esc(sv(doc, "why")));
    }
    let newest = history.as_ref().map_or_else(|_| now(), |h| h.generated);
    let (small, wide) = (view.window(newest, SPARK_BUCKETS), view.window(newest, BUCKETS));
    out.push_str(&controls(view, Some(&wide), &names));
    let colours = history.as_ref().ok().map(|h| colouring(view, h, &wide));
    match history {
        Err(why) => { let _ = write!(out, "<p class=\"notice warn\">No history to chart: {}. It is written by a collector outside this console, into <code>console.node_history_dir</code> ({}).</p>", esc(why), esc(&settings.node_history_dir)); }
        Ok(h) => {
            if now() - h.generated > HISTORY_STALE_S { let _ = write!(out, "<p class=\"notice warn\">The charts are stale: their history was written {} ago.</p>", age(Some(h.generated))); }
            if let Some(e) = &h.error { let _ = write!(out, "<p class=\"notice warn\">The history's collector could not read fab's jobs: {}</p>", esc(e)); }
            if h.window_s > 0.0 && small.from < h.generated - h.window_s - 60.0 { let _ = write!(out, "<p class=\"sub\">The history holds only the last {} days; before that the charts are empty.</p>", nice(h.window_s / 86_400.0)); }
        }
    }
    // The key and the times the small charts run over stand before the first of them.
    if let (Some(c), Ok(h)) = (&colours, history) {
        let seen: Vec<bool> = { let mut seen = vec![false; c.names.len()]; for j in h.jobs.values().flatten().filter(|j| wide.overlap(j.start, j.end) > 0.0) { seen[(c.of)(j)] = true; } seen };
        out.push_str("<p class=\"legend\">Cores claimed by ");
        for (i, name) in c.names.iter().enumerate().filter(|(i, _)| seen[*i]) { let _ = write!(out, "<span>{}{}</span>", look::swatch(c.colors[i]), esc(name)); }
        let _ = write!(out, "<span>{}used</span><span><i class=\"held\"></i>held</span><span><i class=\"held idle\"></i>held but idle</span></p>", look::swatch("var(--fg)"));
    }
    let times: String = [small.from, (small.from + small.to) / 2.0, small.to].iter().map(|&t| format!("<b>{}</b>", esc(&look::moment(t)).replacen(", ", "<br>", 1))).collect();
    let sort = |i: usize, word: &str| {
        let (on, next) = (view.sort == i, view.with(|v| { v.down = if v.sort == i { !v.down } else { SORTS[i].1 }; v.sort = i; }));
        format!("<a href=\"{next}\"{}>{word}{}</a>", if on { " class=\"on\"" } else { "" }, if !on { "" } else if view.down { " ↓" } else { " ↑" })
    };
    let press_head = if press { "<th class=\"plain\"></th>" } else { "" };
    let held_col = nodes.iter().filter(|n| !view.hide.iter().any(|h| h == n.name)).any(|n| !n.holds().is_empty() || sopt(n.row, "probe_error").is_some());
    let held_head = if held_col { "<th class=\"plain\">Held or wrong</th>" } else { "" };
    let _ = write!(out, "<table class=\"boxes\"><thead><tr><th>{}</th><th>{}</th><th style=\"flex-basis:100%;order:1\">Over the range<span style=\"display:flex;justify-content:space-between;gap:6px;white-space:normal;font-weight:400\">{times}</span></th><th class=\"plain\">In use / may grow to</th><th>{}</th><th>{}</th><th class=\"plain\">Memory free</th><th class=\"plain\">Graphics card</th>{held_head}<th class=\"plain\">Read</th>{press_head}</tr></thead><tbody>", sort(3, "Box"), sort(0, "Cores"), sort(1, "Load"), sort(2, "Jobs"));
    let span = if press { 11 } else { 10 } - if held_col { 0 } else { 1 };
    for n in in_order(&nodes, view).iter().filter(|n| !view.hide.iter().any(|h| h == n.name)) {
        let past = history.as_ref().ok().zip(colours.as_ref()).map(|(h, c)| (h, c, history_name(n, &nodes, h)));
        let chart = match &past { None => unread(), Some((_, _, None)) => "<em>not in the history</em>".into(), Some((h, c, Some((name, _)))) => spark(h, &small, name, c, n.budget(), view.signed_in) };
        out.push_str(&row(n, view, &chart, in_use(n, &nodes, read), press, held_col));
        if view.open.iter().any(|o| o == n.name) {
            let body = match &past {
                None => "<p class=\"sub\">No history to chart; the reason is above.</p>".into(),
                Some((_, _, None)) => format!("<p class=\"sub\">The history has no box called {}.</p>", esc(n.name)),
                Some((h, c, Some((name, guessed)))) => opened(n, name, *guessed, h, &wide, c, view),
            };
            let _ = write!(out, "<tr class=\"in\"><td colspan=\"{span}\">{body}</td></tr>");
        }
    }
    out.push_str("</tbody></table>");
    out.push_str(r#"<p class="sub">Cores are what the build runner hands out on a box, fewer than its threads, which Load counts. In use is the box's own count of the cores its jobs keep busy. May grow to adds up how wide those jobs may go: it keeps no core from a job that waits, so it can pass what the box has. “None seen” is a box that reported no graphics card.</p>"#);
    out
}

/// A table whose cells carry their column's name for a phone.
fn table(heads: &[&str], rows: Vec<Vec<String>>) -> String {
    let head: String = heads.iter().map(|h| format!("<th>{h}</th>")).collect();
    let body: String = rows.iter().map(|r| format!("<tr>{}</tr>", r.iter().zip(heads).map(|(c, h)| format!("<td data-l=\"{h}\">{c}</td>")).collect::<String>())).collect();
    format!("<table><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table>")
}

fn more(all: usize) -> String { if all > ROWS_MAX { format!("<p class=\"sub\">…and {} more; a shorter range shows fewer.</p>", all - ROWS_MAX) } else { String::new() } }

fn queue(doc: &Value, view: &View) -> String {
    let q = &doc["queue"];
    let mut out = format!("<h2>Queued <small>{}</small></h2>", esc(&crate::pages_b2::queue_count_words(q)));
    if q["state"] != "ok" { let _ = write!(out, "<p class=\"notice warn\">UNKNOWN: {}</p>", esc(sopt(q, "why").unwrap_or("fab's queue was not read"))); }
    if q.get("unplaced").is_some() {
        let n = |k: &str| uopt(q, k).map_or_else(|| "not read".into(), |v| v.to_string());
        // fab's oldest wait counts only the jobs that wait for room.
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

/// Why a box is held, in words; a kind this does not know is shown as it is.
pub(crate) fn hold_kind(kind: &str) -> &str { match kind { "maint" => "in maintenance", "book" => "booked", "red" => "failing its checks", other => other } }

fn holds(doc: &Value, view: &View, history: &Result<std::sync::Arc<History>, String>) -> String {
    let why = &Column::of("Why", arr_field(doc, "nodes").iter().flat_map(|n| arr_field(n, "holds")).map(|h| Some(said_here(view, h))));
    let now_held: Vec<Vec<String>> = arr_field(doc, "nodes").iter().flat_map(|n| arr_field(n, "holds").iter().map(move |h| {
        why.row(vec![esc(sv(n, "host")), esc(said_here(view, h)), holder_said(view, sv(h, "holder"), sopt(h, "holder_name")), esc(hold_kind(sv(h, "source"))), fopt(h, "cores").map_or_else(unread, |c| if c > 0.0 { nice(c) } else { "none".into() }), until(h)], 1)
    })).collect();
    let mut out = String::from("<h2>Held now</h2>");
    out.push_str(&if now_held.is_empty() { "<p class=\"sub\">Nothing is held.</p>".into() } else { why.line() + &table(&why.row(vec!["Box", "Why", "Who", "Kind", "Cores", "Ends"], 1), now_held) });
    out.push_str("<h2>Held in the range</h2>");
    out.push_str(&controls_range(view));
    match history {
        Err(why) => { let _ = write!(out, "<p class=\"notice warn\">UNKNOWN: {}</p>", esc(why)); }
        Ok(h) => {
            let w = view.window(h.generated, 1);
            let mut past: Vec<&Hold> = h.holds.iter().filter(|x| w.overlap(x.start, x.end) > 0.0).collect();
            past.sort_by(|a, b| b.start.total_cmp(&a.start));
            if past.is_empty() { return out + "<p class=\"sub\">No hold recorded in this range.</p>"; }
            let why = Column::of("Why", past.iter().take(ROWS_MAX).map(|x| past_reason(x, view.signed_in)));
            out.push_str(&why.line());
            out.push_str(&table(&why.row(vec!["Box", "Why", "Who", "Kind", "Since", "Held", "Idle"], 1), past.iter().take(ROWS_MAX).map(|x| {
                let idle: f64 = h.held_idle.iter().filter(|i| i.node == x.node && i.holder == x.holder).map(|i| (i.end.min(x.end) - i.start.max(x.start)).max(0.0)).sum();
                why.row(vec![esc(&x.node), esc(past_reason(x, view.signed_in).unwrap_or("no reason given")), holder_said(view, &x.holder, None), esc(hold_kind(&x.kind)), esc(&look::moment(x.start)), age_hm(x.end - x.start), if idle > 0.0 { age_hm(idle) } else { "none".into() }], 1)
            }).collect()));
            out.push_str(&more(past.len()));
        }
    }
    out
}

fn controls_range(view: &View) -> String {
    let mut out = String::from("<div class=\"ctl\"><span>Range");
    for (i, (word, _)) in RANGES.iter().enumerate() {
        out.push_str(&look::choice(view.fixed.is_none() && view.range == i, &view.with(|v| { v.range = i; v.fixed = None; }), word));
    }
    if let Some((from, to)) = view.fixed { let _ = write!(out, "<b aria-current=\"true\">{} to {}</b>", esc(&look::moment(from)), esc(&look::moment(to))); }
    out + "</span></div>"
}

/// Where a reading comes from, by its file's name: the folders it lies in are the builders' matter.
fn file_of(path: &str) -> String { crate::pages_b1::code_path(std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path)) }

fn readings(data: &PageData, doc: &Value, history: &Result<std::sync::Arc<History>, String>, settings: &ConsoleSettings) -> String {
    let mut rows: Vec<Vec<String>> = data.sources.iter().map(|s| {
        let at = match s.name.as_str() { "vitals" => fopt(doc, "vitals_at"), "fab capacity" if sv(doc, "basis") != "fab" => None, _ => fopt(doc, "at") };
        let gives = match s.name.as_str() { "vitals" => "memory and graphics cards", "fab capacity" => "state, cores, load, jobs, holds, the queue", _ => "the boxes, when fab does not answer" };
        vec![esc(&s.name), gives.into(), if s.state == "ok" { age(at) } else { unread() }, file_of(&s.path)]
    }).collect();
    let whys: Vec<Option<String>> = data.sources.iter().map(|s| s.why.clone()).chain([history.as_ref().err().cloned()]).collect();
    rows.push(vec!["history".into(), "every chart, past holds".into(), history.as_ref().map_or_else(|_| unread(), |h| age(Some(h.generated))), file_of(&crate::node_history::data_path(settings).display().to_string())]);
    let mut out = String::from("<h2>Readings <small>where each number comes from and how old it is</small></h2>");
    let col = Column::of("Why not", whys.iter().map(|w| w.as_deref()));
    let rows = rows.into_iter().zip(&whys).map(|(mut cells, why)| { cells.push(esc(why.as_deref().unwrap_or("it was read"))); col.row(cells, 4) }).collect();
    out.push_str(&table(&col.row(vec!["Source", "Gives", "Age", "Read from", "Why not"], 4), rows));
    if let Ok(h) = history {
        let shown: Vec<&str> = arr_field(doc, "nodes").iter().map(|n| sv(n, "host")).collect();
        let beyond: Vec<&str> = h.nodes.keys().map(String::as_str).filter(|n| !shown.contains(n)).collect();
        if !beyond.is_empty() { let _ = write!(out, "<p class=\"sub\">The history also names {}, which fab does not under that name.</p>", esc(&beyond.join(", "))); }
    }
    let idle = history.as_ref().ok().and_then(|h| h.idle_frac).map_or_else(|| "a set share".into(), |f| format!("{:.0}%", f * 100.0));
    let _ = write!(out, "<h2>How to read the charts</h2><p>Claimed cores are what fab held for each job, averaged over each column: the grant, or less once the job's kind is measured. \
        Used cores are what fab's jobs used, from their processor counters between two passes; a gap is a pass without a reading, never idle. \
        The capacity line is what each placement read then; the number beside it is fab's now. Memory used by metered jobs is known only for jobs that finished, for about a day. \
        Load is tasks waiting, for a disk too, over the box's threads, so a box can read over 100% beside idle processors. \
        A grey stretch was held; a hatched one was held while its load stayed under {idle} of its capacity. A stretch without a sample was not read, never idle.</p>\
        <p class=\"sub\">With a script, the pointer reads out every chart at one moment, a drag across a chart zooms to it, and a double press leaves the zoom. The same document without the page: <a href=\"{}\">history.json</a>.</p>", crate::node_history::DATA_PATH);
    out
}

/// The page under the address's own view. `press` is whether this draw may offer the box writes (the owner's loopback
/// page with write routes admitted); without it the boxes table is read-only as it always was.
pub(crate) fn draw(data: &PageData, settings: &ConsoleSettings, query: &Map<String, Value>, press: bool, signed_in: bool) -> String {
    let doc = data.facts.get("document").unwrap_or(&Value::Null);
    let names: Vec<&str> = arr_field(doc, "nodes").iter().map(|n| sv(n, "host")).collect();
    let view = View { signed_in, ..View::read(query, &names, now()) };
    let history = crate::node_history::load(settings);
    let body = match view.tab {
        _ if sopt(doc, "off").is_some() => format!("<p class=\"sub\">{}.</p>", esc(sv(doc, "off"))),
        "queue" if data.state != "unknown" => queue(doc, &view),
        "holds" => holds(doc, &view, &history),
        "readings" => readings(data, doc, &history, settings),
        _ if data.state == "unknown" => format!("<p class=\"notice warn\">UNKNOWN: {}</p>", esc(&crate::pages_b1::unread_why(data))),
        _ => boxes(doc, &view, &history, settings, press),
    };
    format!("{}{}", crate::navplan::strip_on("nodes", crate::navplan::Here { route: ROUTE, on: Some(view.tab), keep: &view.keep() }, false), look::sheet(view.tab, &body))
}
