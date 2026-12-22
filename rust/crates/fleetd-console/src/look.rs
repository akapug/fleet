
use crate::render::esc;
use fleetd_infra::time::Zone;
use serde_json::{Map, Value};
use std::fmt::Write as _;

/// The tab the address asks for (`?tab=<key>`). An absent or unknown word is the first tab: never an empty screen.
pub(crate) fn tab_on(tabs: &[(&'static str, &'static str)], query: &Map<String, Value>) -> &'static str {
    let asked = query.get("tab").and_then(Value::as_str).unwrap_or("");
    tabs.iter().map(|(key, _)| *key).find(|key| *key == asked).or_else(|| tabs.first().map(|(key, _)| *key)).unwrap_or("")
}

/// The page's name and its tabs on one line. A tab is a plain link with its own address, so it needs no script, can be
/// kept or sent, and answers the Back button; the first tab is the page's bare address.
pub(crate) fn tabs(title: &str, route: &str, tabs: &[(&'static str, &'static str)], on: &str) -> String {
    let mut links = String::new();
    for (i, (key, label)) in tabs.iter().enumerate() {
        let href = if i == 0 { route.to_owned() } else { format!("{route}?tab={key}") };
        let mark = if *key == on { " ok\" aria-current=\"page" } else { "" };
        let _ = write!(links, "<a class=\"pill{mark}\" href=\"{}\">{}</a>", esc(&href), esc(label));
    }
    format!("<div class=\"tabhead\"><h1>{}</h1><div class=\"chips tabs\">{links}</div></div>", esc(title))
}

/// One screen's frame.
pub(crate) fn sheet(id: &str, body: &str) -> String {
    format!("<section class=\"sheet\" id=\"{}\">{body}</section>", esc(id))
}

/// The coloured square beside a series' name; `color` is a token, `var(--c-land)`.
pub(crate) fn swatch(color: &str) -> String {
    format!("<i style=\"background:{color}\"></i>")
}

/// One series of a stacked chart: a value per bucket, drawn in `color` (a token of console_look.css).
pub(crate) struct Series {
    pub label: String,
    pub color: &'static str,
    pub values: Vec<i64>,
}

/// The plot's own units. The SVG stretches to the width it is given; every word of the chart is HTML placed over it by
/// percent, so text stays its own size at 390 px and at 1900 px.
const PLOT_W: f64 = 1200.0;
const PLOT_H: f64 = 300.0;

/// Stacked bars over time: one bar per bucket (its start, epoch seconds), the first series at the bottom. Hovering a bar
/// says what it holds. No script.
pub(crate) fn stacked_bars(buckets: &[i64], series: &[Series], what: &str) -> String {
    let n = buckets.len().max(1);
    let value = |s: &Series, i: usize| u128::try_from(s.values.get(i).copied().unwrap_or(0)).unwrap_or(0);
    // The scale is the tallest stacked bar (one bucket's total), not one series' sum.
    let tallest = (0..n)
        .map(|i| series.iter().fold(0u128, |acc, s| acc.saturating_add(value(s, i))))
        .max()
        .unwrap_or(1)
        .max(1);
    let step: u128 = if tallest > 30 { (tallest / 4).next_multiple_of(10).max(10) } else if tallest > 12 { 5 } else { 2 };
    let ticks = tallest.div_ceil(step);
    let ymax = ticks.saturating_mul(step).max(1);
    let y = |v: u128| PLOT_H - v as f64 / ymax as f64 * PLOT_H;
    let (mut grid, mut scale) = (String::new(), String::new());
    for k in 0..=ticks {
        let g = k.saturating_mul(step);
        let _ = write!(grid, "M0 {:.0}h{PLOT_W}", y(g));
        let _ = write!(scale, "<b style=\"top:{:.1}%\">{g}</b>", y(g) / PLOT_H * 100.0);
    }

    let zone = Zone::local();
    let bw = PLOT_W / n as f64;
    let rw = (bw - if bw > 6.0 { 1.5 } else { 0.5 }).max(0.5);
    let mut paths = vec![String::new(); series.len()];
    let mut hits = String::new();
    for (i, at) in buckets.iter().enumerate() {
        // Each segment is a vertical stroke as wide as the bar, 1 unit short of its neighbour above.
        let x = (i as f64 + 0.5) * bw;
        let (mut acc, mut said) = (0u128, String::new());
        for (s, d) in series.iter().zip(paths.iter_mut()) {
            let v = value(s, i);
            if v == 0 {
                continue;
            }
            let next = acc.saturating_add(v);
            let y0 = y(acc).round().max(1.0);
            let y1 = (y(next) + 1.0).round().min(y0 - 1.0).max(0.0);
            let _ = write!(d, "M{x:.1} {y0:.0}V{y1:.0}");
            let _ = write!(said, "\n{v} {}", s.label);
            acc = next;
        }
        let wall = Wall::at(&zone, *at);
        let _ = write!(hits, "<rect x=\"{:.1}\"><title>{}, {}{}</title></rect>", i as f64 * bw, wall.day(), wall.clock(), esc(&said));
    }
    let mut bars = String::new();
    for (s, d) in series.iter().zip(&paths) {
        if !d.is_empty() {
            let _ = write!(bars, "<path style=\"stroke:{}\" d=\"{d}\"/>", s.color);
        }
    }
    format!(
        "<div class=\"stack-chart\"><div class=\"scale\">{scale}</div><svg viewBox=\"0 0 {PLOT_W} {PLOT_H}\" preserveAspectRatio=\"none\" role=\"img\" aria-label=\"{}\"><path class=\"grid\" d=\"{grid}\"/><g stroke-width=\"{rw:.1}\">{bars}</g><g class=\"hit\" style=\"--w:{bw:.1}px\">{hits}</g></svg>{}</div>",
        esc(what),
        time_axis(buckets, &zone)
    )
}

/// The time axis: an hour word every six hours on the hour (a phone keeps only midnight and noon), and under them one
/// line of dates, each at its own midnight. A label with no room before the chart's right edge, or a first date with
/// no room before the next midnight, is left out rather than drawn over its neighbour; dates that only fit on desktop
/// carry `class="wide"` so a 390 px phone hides them too.
fn time_axis(buckets: &[i64], zone: &Zone) -> String {
    const HOUR_ROOM: f64 = 4.0;
    const DATE_ROOM: f64 = 12.0;
    const PHONE_DATE_ROOM: f64 = 25.0;
    let n = buckets.len().max(1) as f64;
    let (mut hours, mut dates) = (String::new(), Vec::<(f64, String, bool)>::new());
    for (i, at) in buckets.iter().enumerate() {
        let (left, wall) = (i as f64 / n * 100.0, Wall::at(zone, *at));
        let midnight = wall.minute == 0 && wall.hour == 0;
        if i == 0 || midnight {
            if dates.last().is_some_and(|(before, _, _)| left - before < DATE_ROOM) {
                dates.pop();
            }
            if left <= 100.0 - DATE_ROOM {
                let mut wide = left > 100.0 - PHONE_DATE_ROOM;
                if !wide {
                    if let Some((before, _, prev_wide)) = dates.iter_mut().rev().find(|(_, _, w)| !*w) {
                        if left - *before < PHONE_DATE_ROOM {
                            if *before == 0.0 {
                                *prev_wide = true;
                            } else {
                                wide = true;
                            }
                        }
                    }
                }
                dates.push((left, wall.day(), wide));
            }
        }
        if wall.minute == 0 && wall.hour % 6 == 0 && (HOUR_ROOM..=100.0 - HOUR_ROOM).contains(&left) {
            let class = if wall.hour % 12 == 0 { "" } else { " class=\"six\"" };
            let _ = write!(hours, "<b{class} style=\"left:{left:.1}%\">{}</b>", wall.hour_word());
        }
    }
    let dates: String = dates
        .iter()
        .map(|(left, day, wide)| {
            let class = if *wide { " class=\"wide\"" } else { "" };
            format!("<b{class} style=\"left:{left:.1}%\">{day}</b>")
        })
        .collect();
    let abbr = buckets.last().map(|at| zone.abbr_at(*at)).unwrap_or_default();
    format!("<div class=\"hours\">{hours}</div><div class=\"dates\" title=\"times are {}\">{dates}</div>", esc(&abbr))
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
            (left, word, !b.starts_with(" class=\"six\"") && !b.starts_with(" class=\"wide\""))
        }).collect()
    }

    /// The labels of the time axis are thinned so that none touches its neighbour, wherever in the day the window starts.
    /// A 12 px label takes at most 7.2 px a character; the plot is 850 px wide in a 960 px window and 310 px in 390.
    #[test]
    fn the_time_labels_do_not_overlap_at_960_or_at_390_pixels() {
        let clear = |labels: &[(f64, String, bool)], plot: f64, centred: bool, what: &str| {
            let span = |(left, word, _): &(f64, String, bool)| {
                let (x, wide) = (left / 100.0 * plot, word.chars().count() as f64 * 7.2);
                if centred { (x - wide / 2.0, x + wide / 2.0) } else { (x, x + wide) }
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
            let html = time_axis(&buckets, &zone);
            let (hours, dates) = (axis(&html, "hours"), axis(&html, "dates"));
            assert!((6..=9).contains(&hours.len()), "few hour labels: {hours:?}");
            assert!((2..=3).contains(&dates.len()), "one line of dates: {dates:?}");
            clear(&hours, 850.0, true, "hours");
            clear(&dates, 850.0, false, "dates");
            let phone: Vec<_> = hours.into_iter().filter(|(_, _, phone)| *phone).collect();
            assert!((3..=5).contains(&phone.len()), "a phone keeps midnight and noon: {phone:?}");
            clear(&phone, 310.0, true, "hours");
            let phone_dates: Vec<_> = dates.into_iter().filter(|(_, _, phone)| *phone).collect();
            assert!((2..=3).contains(&phone_dates.len()), "a phone keeps two or three dates: {phone_dates:?}");
            clear(&phone_dates, 310.0, false, "dates");
        }
    }

    #[test]
    fn stacked_bars_handles_large_values_and_thin_segments_without_overflow() {
        let buckets = [1_797_919_200, 1_797_921_000];
        let huge = [
            Series { label: "a".into(), color: "var(--c-build)", values: vec![i64::MAX, i64::MAX / 2] },
            Series { label: "b".into(), color: "var(--c-land)", values: vec![i64::MAX, i64::MAX / 2 + 2] },
        ];
        let html = stacked_bars(&buckets, &huge, "huge values");
        assert!(html.contains("<svg") && !html.contains("NaN") && !html.contains("inf"), "{html}");

        let thin = [
            Series { label: "a".into(), color: "var(--c-build)", values: vec![1, 240] },
        ];
        let thin_html = stacked_bars(&buckets, &thin, "thin bar");
        assert!(!thin_html.contains(" 300V300"), "non-zero bar segment must not collapse to zero height: {thin_html}");
    }
}
