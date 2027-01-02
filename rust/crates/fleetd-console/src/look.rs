
use crate::render::esc;
use fleetd_infra::time::Zone;
use serde_json::{Map, Value};
use std::fmt::Write as _;

/// The tab the address asks for (`?tab=<key>`). An absent or unknown word is the first tab: never an empty screen.
pub(crate) fn tab_on(tabs: &[(&'static str, &'static str)], query: &Map<String, Value>) -> &'static str {
    let asked = query.get("tab").and_then(Value::as_str).unwrap_or("");
    tabs.iter().map(|(key, _)| *key).find(|key| *key == asked).or_else(|| tabs.first().map(|(key, _)| *key)).unwrap_or("")
}

/// The words before the tabs: the page's own heading, or the menu row's name over a page whose body has its heading.
pub(crate) enum Heading<'a> { Page(&'a str), Row(&'a str) }

/// The console's one tab strip: links to addresses, each `(address, word, on)`. crate::navplan fills it from the menu's table.
pub(crate) fn strip(title: Heading<'_>, links: &[(String, &str, bool)]) -> String {
    let title = match title { Heading::Page(t) => format!("<h1>{}</h1>", esc(t)), Heading::Row(t) => format!("<div class=\"row\">{}</div>", esc(t)) };
    let mut tabs = String::new();
    for (href, label, on) in links {
        let mark = if *on { " ok\" aria-current=\"page" } else { "" };
        let _ = write!(tabs, "<a class=\"pill{mark}\" href=\"{}\">{}</a>", esc(href), esc(label));
    }
    format!("<div class=\"tabhead\">{title}<div class=\"chips tabs\">{tabs}</div></div>")
}

/// One of a row of choices (`.ctl`): the one that is on is a word, every other a link to its own address, escaped already.
pub(crate) fn choice(on: bool, href: &str, word: &str) -> String {
    if on { format!("<b aria-current=\"true\">{}</b>", esc(word)) } else { format!("<a href=\"{href}\">{}</a>", esc(word)) }
}

/// One screen's frame.
pub(crate) fn sheet(id: &str, body: &str) -> String {
    format!("<section class=\"sheet\" id=\"{}\">{body}</section>", esc(id))
}

/// The coloured square beside a series' name; `color` is a token, `var(--c-land)`.
pub(crate) fn swatch(color: &str) -> String {
    format!("<i style=\"background:{color}\"></i>")
}

/// One series of a stacked chart: a value per bucket, drawn in `color` (a token of console_charts.css). `href`
/// (escaped, or empty) is where a press on its name leads.
pub(crate) struct Series {
    pub label: String,
    pub color: &'static str,
    pub values: Vec<f64>,
    pub href: String,
}

/// A stacked chart: one bar per bucket (its start, epoch seconds), `step_s` long, the first series at the bottom.
pub(crate) struct Bars<'a> {
    pub buckets: &'a [i64],
    pub step_s: i64,
    pub series: &'a [Series],
    /// One thin line across the bars with its name; a bucket where it is None breaks it.
    pub over: Option<(&'a str, &'a [Option<f64>])>,
    /// The line is left undrawn and out of the scale; the hover still says it.
    pub over_hidden: bool,
    /// The chart in words, for a reader who does not see it.
    pub what: &'a str,
    /// The bars nobody sampled, where the caller knows them.
    pub unread: &'a [bool],
    /// Where a press on a bar leads (escaped), and the bar that is on.
    pub href: Option<&'a dyn Fn(i64) -> String>,
    pub on: Option<usize>,
    /// Drawn over the plot, in fractions of its width.
    pub notes: &'a [Note],
    /// The series a phone labels even where their band is thinner than a word.
    pub lead: &'a [String],
    /// The owner's zone (`clock.zone`), so the axis and hover name the zone the times are in.
    pub zone: &'a Zone,
}

/// What stands over a stretch of the plot: a time before the record, bars counted again, a moment something changed. Its
/// words, where it has any, stand in its middle.
pub(crate) struct Note { pub from: f64, pub to: f64, pub kind: &'static str, pub says: String }

impl<'a> Bars<'a> {
    pub(crate) fn of(buckets: &'a [i64], series: &'a [Series], what: &'a str, zone: &'a Zone) -> Bars<'a> {
        Bars { buckets, step_s: 1800, series, over: None, over_hidden: false, what, unread: &[], href: None, on: None, notes: &[], lead: &[], zone }
    }
}

/// The plot's own vertical units (`0..PLOT_H`), with one horizontal unit per bucket (`0..n`). The SVG stretches to the
/// width it is given; every word of the chart is HTML placed over it by percent, so text stays its own size at 390 px
/// and at 1900 px.
const PLOT_H: f64 = 100.0;
/// Max individual series lines written verbatim inside one bar's hover `<title>` before summarizing the tail.
const TITLE_LINES_MAX: usize = 4;
const TITLE_TOP_SHOWN: usize = 3;

/// Stacked bars over time. Hovering a bar says what it holds, and a press on it asks for its own address. A band thick
/// and long enough carries its own name. No script.
pub(crate) fn stacked_bars(b: &Bars) -> String {
    let (buckets, series, over) = (b.buckets, b.series, b.over);
    let n = buckets.len().max(1);
    let value = |s: &Series, i: usize| s.values.get(i).copied().filter(|v| *v > 0.0).unwrap_or(0.0);
    let line = |i: usize| over.and_then(|(_, l)| l.get(i).copied().flatten());
    // The scale is the tallest stacked bar (one bucket's total) or the line, not one series' sum.
    let tallest = (0..n)
        .map(|i| series.iter().map(|s| value(s, i)).sum::<f64>().max(line(i).filter(|_| !b.over_hidden).unwrap_or(0.0)))
        .fold(1.0_f64, f64::max)
        .ceil() as u64;
    let step: u64 = if tallest > 30 { (tallest / 4).next_multiple_of(10).max(10) } else if tallest > 12 { 5 } else { 2 };
    let ticks = tallest.div_ceil(step);
    let ymax = ticks.saturating_mul(step).max(1) as f64;
    let y = |v: f64| PLOT_H - v / ymax * PLOT_H;
    let (mut grid, mut scale) = (String::new(), String::new());
    for k in 0..=ticks {
        let g = k.saturating_mul(step);
        let _ = write!(grid, "M0 {:.0}h{n}", y(g as f64));
        let _ = write!(scale, "<b style=\"top:{:.1}%\">{g}</b>", y(g as f64) / PLOT_H * 100.0);
    }

    let zone = b.zone;
    let mut paths = vec![String::new(); series.len()];
    let mut pens: Vec<Option<(i64, i64)>> = vec![None; series.len()];
    let mut hits = String::new();
    let mut over_path = String::new();
    let mut over_pen: Option<i64> = None;
    for (i, at) in buckets.iter().enumerate() {
        let xi = i as i64;
        let mut acc = 0.0_f64;
        let mut bucket_vals: Vec<(f64, usize, &str)> = Vec::new();
        for (s_idx, (s, d)) in series.iter().zip(paths.iter_mut()).enumerate() {
            let v = value(s, i);
            if v == 0.0 {
                continue;
            }
            let next = acc + v;
            let y0 = (y(acc).round() as i64).max(1);
            let y1 = (y(next).round() as i64).min(y0 - 1).max(0);
            let abs_m = format!("M{xi} {y0}");
            let move_cmd = match pens[s_idx] {
                Some((px, py)) => {
                    let (dx, dy) = (xi - px, y0 - py);
                    let rel_m = if dy < 0 { format!("m{dx}{dy}") } else { format!("m{dx} {dy}") };
                    if rel_m.len() < abs_m.len() { rel_m } else { abs_m }
                }
                None => abs_m,
            };
            let abs_v = format!("V{y1}");
            let rel_v = format!("v{}", y1 - y0);
            let v_cmd = if rel_v.len() < abs_v.len() { rel_v } else { abs_v };
            d.push_str(&move_cmd);
            d.push_str(&v_cmd);
            pens[s_idx] = Some((xi, y1));
            bucket_vals.push((v, s_idx, s.label.as_str()));
            acc = next;
        }
        let mut said = String::new();
        if over.is_some() && bucket_vals.len() > 1 {
            let _ = write!(said, "\nin all {}", nice(acc));
        }
        if bucket_vals.len() <= TITLE_LINES_MAX {
            for (v, _, label) in &bucket_vals {
                let _ = write!(said, "\n{label} {}", nice(*v));
            }
        } else {
            bucket_vals.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (v, _, label) in bucket_vals.iter().take(TITLE_TOP_SHOWN) {
                let _ = write!(said, "\n{label} {}", nice(*v));
            }
            // Beside the whole, the rest is said by it.
            let rest = &bucket_vals[TITLE_TOP_SHOWN..];
            if over.is_none() {
                let _ = write!(said, "\n{} others {}", rest.len(), nice(rest.iter().map(|(v, _, _)| *v).sum()));
            }
        }
        match (line(i), over) {
            (Some(v), Some((name, _))) => {
                let yi = (y(v).round() as i64).clamp(0, PLOT_H as i64);
                let next_same = (i + 1 < buckets.len())
                    && line(i + 1).is_some_and(|nv| (y(nv).round() as i64).clamp(0, PLOT_H as i64) == yi);
                if over_pen != Some(yi) {
                    if over_pen.is_some() {
                        let _ = write!(over_path, "V{yi}");
                    } else {
                        let _ = write!(over_path, "M{xi} {yi}");
                    }
                    over_pen = Some(yi);
                }
                if !next_same {
                    let _ = write!(over_path, "H{}", xi + 1);
                }
                let _ = write!(said, "\n{name} {}", nice(v));
            }
            (None, Some(_)) => {
                said.push_str(if b.unread.get(i).copied().unwrap_or(true) { "\nno sample" } else { "\nallowed not known" });
                over_pen = None;
            }
            _ => {}
        }
        let wall = Wall::at(zone, *at);
        let abbr = zone.abbr_at(*at);
        let zone_word = if abbr.is_empty() { String::new() } else { format!(" {}", esc(&abbr)) };
        let on = if b.on == Some(i) { " class=\"on\"" } else { "" };
        let title = format!("<title>{} {}{}{}</title>", wall.date_word(), wall.compact_clock(), zone_word, esc(&said));
        let _ = match b.href {
            Some(href) => write!(hits, "<a href=\"{}\">{title}<rect{on} x=\"{xi}\"/></a>", href(*at)),
            None => write!(hits, "<rect{on} x=\"{xi}\">{title}</rect>"),
        };
    }
    let mut bars = String::new();
    for (s, d) in series.iter().zip(&paths) {
        if !d.is_empty() {
            let _ = write!(bars, "<path style=\"stroke:{}\" d=\"{d}\"/>", s.color);
        }
    }
    let mut names: String = b.notes.iter().map(|m| {
        let mut out = format!("<i class=\"{}\" style=\"left:{:.2}%;width:{:.2}%\"></i>", m.kind, m.from * 100.0, (m.to - m.from) * 100.0);
        if !m.says.is_empty() { let _ = write!(out, "<b style=\"left:{:.1}%;top:50%\">{}</b>", (m.from + m.to) * 50.0, esc(&m.says)); }
        out
    }).collect();
    names.push_str(&band_names(n, series, ymax, b.lead));
    let mut line_svg = String::new();
    if let Some((name, values)) = over.filter(|_| !b.over_hidden) {
        if !over_path.is_empty() {
            let _ = write!(line_svg, "<path class=\"over\" d=\"{over_path}\"/>");
        }
        if let Some(v) = values.iter().rev().flatten().next() {
            let _ = write!(names, "<b class=\"over-name\" style=\"top:{:.1}%\">{}</b>", y(*v) / PLOT_H * 100.0, esc(name));
        }
    }
    format!(
        "<div class=\"stack-chart\"><div class=\"scale\">{scale}</div><svg viewBox=\"0 0 {n} {PLOT_H}\" preserveAspectRatio=\"none\" role=\"img\" aria-label=\"{}\"><path class=\"grid\" d=\"{grid}\"/><g transform=\"translate(.5)\" stroke-width=\"0.86\">{bars}</g>{line_svg}<g class=\"hit\">{hits}</g></svg><div class=\"names\">{names}</div>{}</div>",
        esc(b.what),
        time_axis(buckets, b.step_s, zone)
    )
}

/// Each band's own name, inside the band: the run of buckets as wide as the word in which the band is thickest. A band
/// with no room for a 12 px word gets none (the key below names it); one with room only on a wide screen is marked so a
/// phone leaves it out. Bands never overlap, so neither do their names.
fn band_names(n: usize, series: &[Series], ymax: f64, lead: &[String]) -> String {
    /// The plot's least drawn height, px (console_look.css), and the room a word needs in it.
    const PHONE_PX: f64 = 220.0;
    const WIDE_PX: f64 = 320.0;
    const WORD_PX: f64 = 16.0;
    let mut base = vec![0.0_f64; n];
    let mut out = String::new();
    // Where a phone's labels stand: (middle in buckets, height in px, half width in buckets).
    let mut placed: Vec<(f64, f64, f64)> = Vec::new();
    for s in series {
        let top: Vec<f64> = (0..n).map(|i| base[i] + s.values.get(i).copied().unwrap_or(0.0).max(0.0)).collect();
        // (start, end, floor, ceiling) of the best run for a plot `px` wide.
        let best = |px: f64, high: f64| {
            let w = (((s.label.chars().count() as f64 * 6.4 + 6.0) / px * n as f64).ceil() as usize).clamp(1, n);
            (0..=n - w)
                .map(|a| {
                    let floor = base[a..a + w].iter().copied().fold(0.0_f64, f64::max);
                    let ceil = top[a..a + w].iter().copied().fold(f64::INFINITY, f64::min);
                    (a, a + w, floor, ceil)
                })
                .max_by(|a, b| (a.3 - a.2).total_cmp(&(b.3 - b.2)))
                .filter(|r| (r.3 - r.2) / ymax * high >= WORD_PX)
        };
        let (phone, wide) = (best(300.0, PHONE_PX), best(1000.0, WIDE_PX));
        let mut at = phone.or(wide);
        let mut on_phone = phone.is_some();
        // A leading band too thin and ragged for a word inside it: its label stands where it is thickest on average, clear
        // of the others.
        if !on_phone && lead.contains(&s.label) {
            let w = (((s.label.chars().count() as f64 * 6.4 + 6.0) / 300.0 * n as f64).ceil() as usize).clamp(1, n);
            let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
            let clear = |a: usize, floor: f64, ceil: f64| {
                let (x, y) = (a as f64 + w as f64 / 2.0, (floor + ceil) / 2.0 / ymax * PHONE_PX);
                placed.iter().all(|p| (p.0 - x).abs() >= p.2 + w as f64 / 2.0 || (p.1 - y).abs() >= WORD_PX)
            };
            let spot = (0..=n - w).map(|a| (a, a + w, mean(&base[a..a + w]), mean(&top[a..a + w])))
                .filter(|r| r.3 > r.2 && clear(r.0, r.2, r.3))
                .max_by(|a, b| (a.3 - a.2).total_cmp(&(b.3 - b.2)));
            if spot.is_some() { at = spot; on_phone = true; }
        }
        if let Some((a, b, floor, ceil)) = at {
            if on_phone { placed.push(((a + b) as f64 / 2.0, (floor + ceil) / 2.0 / ymax * PHONE_PX, (b - a) as f64 / 2.0)); }
            let name = if s.href.is_empty() { esc(&s.label) } else { format!("<a href=\"{}\">{}</a>", s.href, esc(&s.label)) };
            let _ = write!(
                out,
                "<b{} style=\"left:{:.1}%;top:{:.1}%\">{name}</b>",
                if on_phone { "" } else { " class=\"wide\"" },
                (a + b) as f64 / 2.0 / n as f64 * 100.0,
                (1.0 - (floor + ceil) / 2.0 / ymax) * 100.0,
            );
        }
        base = top;
    }
    out
}

/// The time axis: hour words on the hour, as far apart as the chart's length needs (a phone keeps every other one), and
/// under them one line of dates, each under its own midnight. Over three days the days alone. A first date (the day the
/// chart begins in, at its left edge) with no room before the next midnight is left out rather than drawn over it;
/// dates that only fit on a wide screen carry `class="wide"` so a 390 px phone hides them too.
fn time_axis(buckets: &[i64], step_s: i64, zone: &Zone) -> String {
    const HOUR_ROOM: f64 = 4.0;
    // Half a date's width, and a whole one with its gap: on a wide screen, then on a phone.
    const DATE: (f64, f64) = (4.5, 13.0);
    const PHONE_DATE: (f64, f64) = (12.0, 25.0);
    let n = buckets.len().max(1) as f64;
    let hours_shown = n * step_s as f64 / 3600.0;
    let step = if hours_shown <= 8.0 { 1 } else if hours_shown <= 30.0 { 3 } else { 6 };
    let days_only = hours_shown > 80.0;
    let (mut hours, mut dates) = (String::new(), Vec::<(f64, String, bool)>::new());
    let mut days = 0;
    for (i, at) in buckets.iter().enumerate() {
        let (left, wall) = (i as f64 / n * 100.0, Wall::at(zone, *at));
        let midnight = wall.minute == 0 && wall.hour == 0;
        if days_only {
            if midnight && (HOUR_ROOM..=100.0 - HOUR_ROOM).contains(&left) {
                days += 1;
                let _ = write!(hours, "<b{} style=\"left:{left:.1}%\">{}</b>", if days % 2 == 0 { " class=\"six\"" } else { "" }, wall.day());
            }
            continue;
        }
        if i == 0 || midnight {
            let near = |before: f64, room: (f64, f64)| left - before < room.1 + if before == 0.0 { room.0 } else { 0.0 };
            if dates.last().is_some_and(|(before, _, _)| near(*before, DATE)) {
                dates.pop();
            }
            // The scale's column on the left takes what a date under an early midnight needs.
            if left <= 100.0 - DATE.0 {
                let mut wide = i > 0 && left > 100.0 - PHONE_DATE.0;
                if let Some((before, _, prev_wide)) = dates.iter_mut().rev().find(|(_, _, w)| !*w).filter(|_| !wide) {
                    if near(*before, PHONE_DATE) {
                        if *before == 0.0 { *prev_wide = true; } else { wide = true; }
                    }
                }
                dates.push((left, wall.day(), wide));
            }
        }
        if wall.minute == 0 && wall.hour % step == 0 && (HOUR_ROOM..=100.0 - HOUR_ROOM).contains(&left) {
            let class = if wall.hour % (2 * step) == 0 { "" } else { " class=\"six\"" };
            let _ = write!(hours, "<b{class} style=\"left:{left:.1}%\">{}</b>", wall.hour_word());
        }
    }
    let dates: String = dates
        .iter()
        .map(|(left, day, wide)| {
            let class = match (*left == 0.0, wide) { (true, true) => " class=\"wide first\"", (true, false) => " class=\"first\"", (false, true) => " class=\"wide\"", _ => "" };
            format!("<b{class} style=\"left:{left:.1}%\">{day}</b>")
        })
        .collect();
    let abbr = buckets.last().map(|at| zone.abbr_at(*at)).unwrap_or_default();
    format!("<div class=\"hours\">{hours}</div><div class=\"dates\" title=\"times are {}\">{dates}</div>", esc(&abbr))
}

/// How a layer of a track is drawn: a filled band stacked on the fills before it, or a line over them.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Ink { Fill, Line, Dash }

/// One layer of a track, a value per bucket. None is a bucket nobody read: it draws nothing, where a 0 that was read
/// draws at the foot of the plot.
pub(crate) struct Layer {
    pub label: String,
    /// The value said beside the chart, "38 now"; empty says only the label.
    pub said: String,
    pub color: &'static str,
    pub ink: Ink,
    pub values: Vec<Option<f64>>,
}

/// A stretch of a track's time, as fractions of its width: a hold, or the part of one that ran idle.
pub(crate) struct Band { pub from: f64, pub to: f64, pub idle: bool, pub why: String }

/// A short chart over the times `from` to `to`, one of several that share an axis (`span_axis`).
pub(crate) struct Track<'a> {
    pub name: &'a str,
    /// The top of the scale; a value over it raises the scale.
    pub top: f64,
    pub from: f64,
    pub to: f64,
    pub layers: &'a [Layer],
    pub bands: &'a [Band],
}

/// A value as the page says it: whole from 10 up, one decimal below.
pub(crate) fn nice(v: f64) -> String {
    let v = v + 0.0; // an empty sum is -0
    let s = if v.abs() >= 9.95 { format!("{v:.0}") } else { format!("{v:.1}") };
    s.strip_suffix(".0").map_or(s.clone(), str::to_owned)
}

/// The drawing alone: small enough for a table cell, no words.
pub(crate) fn spark(t: &Track) -> String {
    format!("<div class=\"plot spark\">{}{}</div>", bands(t.bands), plot(t, false))
}

/// The drawing with its name, its top value and what each layer says. Each path carries its buckets' values
/// (`data-v`), which the page's script reads out under the pointer; without the script nothing is missing but that.
pub(crate) fn track(t: &Track) -> String {
    let mut words = String::new();
    for l in t.layers.iter().filter(|l| !l.said.is_empty()) {
        let _ = write!(words, "<span>{}{} <b>{}</b></span>", swatch(l.color), esc(&l.label), esc(&l.said));
    }
    format!(
        "<div class=\"track\"><div class=\"says\"><h4>{}</h4>{words}</div><div class=\"plot\" data-from=\"{:.0}\" data-to=\"{:.0}\">{}{}<b class=\"top\">{}</b></div></div>",
        esc(t.name), t.from, t.to, bands(t.bands), plot(t, true), nice(scale_top(t))
    )
}

fn bands(bands: &[Band]) -> String {
    bands.iter().filter(|b| b.to > b.from).map(|b| {
        format!("<i class=\"{}\" style=\"left:{:.2}%;width:{:.2}%\" title=\"{}\"></i>", if b.idle { "held idle" } else { "held" }, b.from * 100.0, (b.to - b.from) * 100.0, esc(&b.why))
    }).collect()
}

fn scale_top(t: &Track) -> f64 {
    let n = t.layers.iter().map(|l| l.values.len()).max().unwrap_or(0);
    let mut high = t.top.max(f64::MIN_POSITIVE);
    for i in 0..n {
        let at = |l: &Layer| l.values.get(i).copied().flatten().unwrap_or(0.0);
        high = high.max(t.layers.iter().filter(|l| l.ink == Ink::Fill).map(at).sum());
        high = t.layers.iter().filter(|l| l.ink != Ink::Fill).map(at).fold(high, f64::max);
    }
    high
}

/// One bucket is one unit wide and the plot is 100 high; equal neighbours are one stroke. A fill is drawn as the whole
/// stack up to and with it, the highest first, so each is one outline and the next covers all but its own band.
fn plot(t: &Track, values: bool) -> String {
    let (top, n) = (scale_top(t), t.layers.iter().map(|l| l.values.len()).max().unwrap_or(0));
    let y = |v: f64| (100.0 - v / top * 100.0).clamp(0.0, 100.0).round() as i64;
    let at = |l: &Layer, i: usize| l.values.get(i).copied().flatten();
    let (mut foot, mut fills, mut lines) = (vec![0.0; n], String::new(), String::new());
    for l in t.layers.iter().filter(|l| l.values.iter().any(Option::is_some)) {
        let fill = l.ink == Ink::Fill;
        if fill { for (i, f) in foot.iter_mut().enumerate() { *f += at(l, i).unwrap_or(0.0); } }
        let high = |i: usize| if fill { Some(y(foot[i])) } else { at(l, i).map(y) };
        let (mut d, mut pen, mut i) = (if fill { "M0 100".to_owned() } else { String::new() }, fill, 0);
        while i < n {
            let (now, start) = (high(i), i);
            while i < n && high(i) == now { i += 1; }
            match now {
                Some(v) if pen => { let _ = write!(d, "V{v}H{i}"); }
                Some(v) => { let _ = write!(d, "M{start} {v}H{i}"); }
                None => {}
            }
            pen = now.is_some();
        }
        if fill { d.push_str("V100z"); }
        let (class, ink) = match l.ink { Ink::Fill => ("fill", "fill"), Ink::Line => ("line", "stroke"), Ink::Dash => ("line dash", "stroke") };
        let data = if values {
            format!(" data-n=\"{}\" data-v=\"{}\"", esc(&l.label), l.values.iter().map(|v| v.map(nice).unwrap_or_default()).collect::<Vec<_>>().join(","))
        } else { String::new() };
        let path = format!("<path class=\"{class}\" style=\"{ink}:{}\"{data} d=\"{d}\"/>", l.color);
        if fill { fills.insert_str(0, &path); } else { lines.push_str(&path); }
    }
    format!("<svg viewBox=\"0 0 {} 100\" preserveAspectRatio=\"none\" role=\"img\" aria-label=\"{}\">{fills}{lines}</svg>", n.max(1), esc(t.name))
}

/// The axis under tracks that share the times `from` to `to`: at most eight labels on round local times, a phone
/// keeping every other one. Hours below a day's step, with midnight said as its date; dates above it.
pub(crate) fn span_axis(from: f64, to: f64, zone: &Zone) -> String {
    const STEPS: [i64; 11] = [300, 600, 1800, 3600, 10_800, 21_600, 43_200, 86_400, 172_800, 604_800, 2_592_000];
    const ROOM: f64 = 5.0;
    let span = (to - from).max(1.0);
    let step = STEPS.into_iter().find(|s| span / *s as f64 <= 8.0).unwrap_or(STEPS[10]);
    let (first, last) = (from.ceil() as i64, to.floor() as i64);
    let offset = zone.offset_at(first);
    let mut at = (first + offset).div_euclid(step).saturating_add(1) * step - offset;
    let (mut out, mut k) = (String::new(), 0);
    while at <= last {
        let left = (at as f64 - from) / span * 100.0;
        if (ROOM..=100.0 - ROOM).contains(&left) {
            let wall = Wall::at(zone, at);
            let time = if wall.minute == 0 { wall.hour_word() } else { wall.clock() };
            // The first label carries its date: a phone, which keeps every other one, may show no other that does.
            let word = if step >= 86_400 || (wall.hour == 0 && wall.minute == 0) { wall.date_word() } else if k == 0 { format!("{} {time}", wall.date_word()) } else { time };
            let _ = write!(out, "<b{} style=\"left:{left:.1}%\">{word}</b>", if k % 2 == 1 { " class=\"six\"" } else { "" });
            k += 1;
        }
        at = at.saturating_add(step);
    }
    format!("<div class=\"track axis\"><div class=\"says\"></div><div class=\"hours\" title=\"times are {}\">{out}</div></div>", esc(&zone.abbr_at(last)))
}

/// A moment on the owner's clock, "Dec 21, 6:30 PM". The zone is `clock.zone` (the owner's own), never the computer's.
pub(crate) fn moment_in(zone: &Zone, epoch: f64) -> String {
    let wall = Wall::at(zone, epoch as i64);
    format!("{}, {}", wall.date_word(), wall.clock())
}

/// "Sun Dec 20 2026"
pub(crate) fn day_and_year(zone: &Zone, epoch: f64) -> String {
    let wall = Wall::at(zone, epoch as i64);
    format!("{} {}", wall.day(), wall.date.0)
}

/// A stretch of time on the owner's clock, "Dec 21, 6:30 PM to 7:00 PM", its second day named where it is another.
pub(crate) fn stretch(from: i64, to: i64, zone: &Zone) -> String {
    let (a, b) = (Wall::at(zone, from), Wall::at(zone, to));
    let day = if a.date == b.date || (b.hour, b.minute) == (0, 0) { String::new() } else { format!("{}, ", b.date_word()) };
    format!("{}, {} to {day}{}", a.date_word(), a.clock(), b.clock())
}

/// A bucket's start on the reader's wall clock.
struct Wall {
    date: (i64, i64, i64),
    weekday: usize,
    hour: i64,
    minute: i64,
}

impl Wall {
    fn at(zone: &Zone, epoch: i64) -> Wall {
        let local = epoch.saturating_add(zone.offset_at(epoch));
        let (days, second) = (local.div_euclid(86_400), local.rem_euclid(86_400));
        // Day 0 of the epoch was a Thursday.
        let weekday = (days + 4).rem_euclid(7) as usize;
        Wall { date: fleetd_infra::time::civil_from_days(days), weekday, hour: second / 3600, minute: second % 3600 / 60 }
    }

    /// "Sun Dec 20"
    fn day(&self) -> String {
        const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let (_, month, day) = self.date;
        format!("{} {} {day}", DAYS[self.weekday], MONTHS[(month - 1).rem_euclid(12) as usize])
    }

    /// "Dec 20"
    fn date_word(&self) -> String {
        self.day().split_once(' ').map(|(_, date)| date.to_owned()).unwrap_or_default()
    }

    fn half(&self) -> (i64, &'static str) {
        (if self.hour % 12 == 0 { 12 } else { self.hour % 12 }, if self.hour < 12 { "AM" } else { "PM" })
    }

    /// "6 PM"
    fn hour_word(&self) -> String {
        let (h, half) = self.half();
        format!("{h} {half}")
    }

    /// "6:30 PM"
    fn clock(&self) -> String {
        let (h, half) = self.half();
        format!("{h}:{:02} {half}", self.minute)
    }

    /// "6PM" on the hour, "6:30PM" otherwise — compact for per-bar `<title>` tooltips.
    fn compact_clock(&self) -> String {
        let (h, half) = self.half();
        if self.minute == 0 {
            format!("{h}{half}")
        } else {
            format!("{h}:{:02}{half}", self.minute)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The labels of one axis row as (left percent, word, drawn on a phone).
    fn axis(html: &str, row: &str) -> Vec<(f64, String, bool)> {
        let body = html.split(&format!("<div class=\"{row}\"")).nth(1).and_then(|s| s.split("</div>").next()).unwrap_or("");
        body.split("<b").skip(1).map(|b| {
            let left = b.split("left:").nth(1).and_then(|s| s.split('%').next()).and_then(|s| s.parse().ok()).unwrap();
            let word = b.split('>').nth(1).and_then(|s| s.split('<').next()).unwrap().to_owned();
            let class = b.split("style=").next().unwrap_or("");
            (left, word, !class.contains("six") && !class.contains("wide"))
        }).collect()
    }

    /// The labels of the time axis are thinned so that none touches its neighbour, wherever in the day the window starts.
    /// A 12 px label takes at most 7.2 px a character; the plot is 850 px wide in a 960 px window and 310 px in 390.
    #[test]
    fn the_time_labels_do_not_overlap_at_960_or_at_390_pixels() {
        let clear = |labels: &[(f64, String, bool)], plot: f64, what: &str| {
            // A label stands under its own moment; the day the chart begins in stands at its left edge.
            let span = |(left, word, _): &(f64, String, bool)| {
                let (x, wide) = (left / 100.0 * plot, word.chars().count() as f64 * 7.2);
                if *left > 0.0 { (x - wide / 2.0, x + wide / 2.0) } else { (x, x + wide) }
            };
            for two in labels.windows(2) {
                assert!(span(&two[0]).1 + 4.0 <= span(&two[1]).0, "{what} at {plot} px: {two:?} overlap");
            }
            assert!(labels.iter().all(|l| span(l).1 <= plot + 8.0), "{what} at {plot} px runs off the chart: {labels:?}");
        };
        let zone = Zone::local();
        for half_hours in 0..48 {
            let end = 1_797_919_200 + half_hours * 1800;
            let buckets: Vec<i64> = (0..97).map(|i| end - (96 - i) * 1800).collect();
            let html = time_axis(&buckets, 1800, &zone);
            let (hours, dates) = (axis(&html, "hours"), axis(&html, "dates"));
            assert!((6..=9).contains(&hours.len()), "few hour labels: {hours:?}");
            assert!((2..=3).contains(&dates.len()), "one line of dates: {dates:?}");
            clear(&hours, 850.0, "hours");
            clear(&dates, 850.0, "dates");
            let phone: Vec<_> = hours.into_iter().filter(|(_, _, phone)| *phone).collect();
            assert!((3..=5).contains(&phone.len()), "a phone keeps midnight and noon: {phone:?}");
            clear(&phone, 310.0, "hours");
            let phone_dates: Vec<_> = dates.into_iter().filter(|(_, _, phone)| *phone).collect();
            assert!((1..=3).contains(&phone_dates.len()), "a phone keeps one to three dates: {phone_dates:?}");
            clear(&phone_dates, 310.0, "dates");
        }
    }

    fn line(values: Vec<Option<f64>>) -> Layer {
        Layer { label: "used".into(), said: "1".into(), color: "var(--fg)", ink: Ink::Line, values }
    }

    #[test]
    fn a_track_draws_an_unread_bucket_as_a_gap_and_a_read_zero_at_the_foot() {
        let draw = |values| track(&Track { name: "Cores", top: 10.0, from: 0.0, to: 4.0, layers: &[line(values)], bands: &[] });
        let gap = draw(vec![Some(5.0), None, None, Some(5.0)]);
        assert!(gap.contains("d=\"M0 50H1M3 50H4\"") && gap.contains("data-v=\"5,,,5\""), "{gap}");
        let zero = draw(vec![Some(5.0), Some(0.0), Some(0.0), Some(5.0)]);
        assert!(zero.contains("d=\"M0 50H1V100H3V50H4\"") && zero.contains("data-v=\"5,0,0,5\""), "{zero}");
        let unread = draw(vec![None; 4]);
        assert!(!unread.contains("<path"), "{unread}");
        assert_eq!((nice(-0.0), nice(9.96), nice(3.0), nice(0.25)), ("0".into(), "10".into(), "3".into(), "0.2".into()));
        assert!(!gap.contains("<text"), "words are HTML, never stretched with the drawing: {gap}");
    }

    /// Fills stack on each other, lines do not, and the scale holds the tallest of either.
    #[test]
    fn a_track_stacks_its_fills_under_its_lines() {
        let fill = |v| Layer { label: "a<b".into(), said: String::new(), color: "var(--c-build)", ink: Ink::Fill, values: vec![Some(v)] };
        let html = spark(&Track { name: "Cores", top: 1.0, from: 0.0, to: 1.0, layers: &[fill(5.0), fill(15.0), line(vec![Some(10.0)])], bands: &[Band { from: 0.25, to: 0.5, idle: true, why: "\"rest\"".into() }] });
        for part in ["d=\"M0 100V0H1V100z\"/><path class=\"fill\" style=\"fill:var(--c-build)\" d=\"M0 100V75H1V100z\"/><path class=\"line\"", "d=\"M0 50H1\"", "left:25.00%;width:25.00%", "&quot;rest&quot;"] {
            assert!(html.contains(part), "{part}: {html}");
        }
    }

    /// The shared axis of the tracks keeps its labels apart at both widths, whatever the range.
    #[test]
    fn the_track_axis_labels_do_not_overlap_at_any_range() {
        for hours in [1.0, 6.0, 24.0, 72.0, 168.0] {
            for shift in 0..24 {
                let to = 1_797_919_200.0 + f64::from(shift) * 3700.0;
                let html = span_axis(to - hours * 3600.0, to, &Zone::local());
                let labels = axis(&html, "hours");
                assert!((2..=9).contains(&labels.len()), "{hours} h: {labels:?}");
                for (plot, all) in [(700.0, true), (300.0, false)] {
                    let shown: Vec<_> = labels.iter().filter(|l| all || l.2).collect();
                    for two in shown.windows(2) {
                        let half = |w: &str| w.chars().count() as f64 * 7.2 / 2.0;
                        let (a, b) = (two[0], two[1]);
                        assert!(a.0 / 100.0 * plot + half(&a.1) + 4.0 <= b.0 / 100.0 * plot - half(&b.1), "{hours} h at {plot} px: {a:?} meets {b:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_bar_hover_names_the_zone_its_times_are_in() {
        let buckets = [1_797_919_200, 1_797_921_000];
        let series = [Series { label: "a".into(), color: "var(--c-build)", values: vec![1.0, 2.0], href: String::new() }];
        let html = stacked_bars(&Bars::of(&buckets, &series, "zone", &Zone::local()));
        let zone = Zone::local();
        let abbr = zone.abbr_at(buckets[0]);
        if abbr.is_empty() {
            fleetd_infra::not_run_here!("needs a time zone that has a name");
            return;
        }
        let wall = Wall::at(&zone, buckets[0]);
        let head = format!("{} {} {}", wall.date_word(), wall.compact_clock(), abbr);
        assert!(html.contains(&format!("<title>{head}")), "the hover names its zone: {html}");
    }

    #[test]
    fn stacked_bars_handles_large_values_and_thin_segments_without_overflow() {
        let buckets = [1_797_919_200, 1_797_921_000];
        let huge = [
            Series { label: "a".into(), color: "var(--c-build)", values: vec![i64::MAX as f64, i64::MAX as f64 / 2.0], href: String::new() },
            Series { label: "b".into(), color: "var(--c-land)", values: vec![i64::MAX as f64, i64::MAX as f64 / 2.0 + 2.0], href: String::new() },
        ];
        let html = stacked_bars(&Bars::of(&buckets, &huge, "huge values", &Zone::local()));
        assert!(html.contains("<svg") && !html.contains("NaN") && !html.contains("inf"), "{html}");

        let thin = [
            Series { label: "a".into(), color: "var(--c-build)", values: vec![1.0, 240.0], href: String::new() },
        ];
        let thin_html = stacked_bars(&Bars::of(&buckets, &thin, "thin bar", &Zone::local()));
        assert!(
            !thin_html.contains(" 100V100") && !thin_html.contains(" 100v0"),
            "non-zero bar segment must not collapse to zero height: {thin_html}"
        );
    }
}
