
use crate::render::esc;
use fleetd_infra::time::{UtcTimestamp, Zone};
use std::fmt::Write as _;

/// How a page's first line reads: everything asked was answered well, something could not be read, or something is wrong.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mood {
    Good,
    Unsure,
    Bad,
}

/// The page's first line; `html` is already escaped.
pub(crate) fn verdict(mood: Mood, html: &str) -> String {
    let class = match mood { Mood::Good => "good", Mood::Unsure => "unsure", Mood::Bad => "bad" };
    format!("<p class=\"verdict {class}\">{html}</p>")
}

/// Why a signed record was not checked, in words a stranger can read; the notary's own words where this knows none.
pub(crate) fn unchecked(why: &str) -> &str {
    if why.contains("byte budget") { "it is too long to check on every look" } else if why.contains("changed while it was read") { "it was being written to" } else if why.contains("witness") && why.contains("ssh") { "the box that holds it did not answer" } else { why }
}

/// A first line that opens to its reasons: one short line, and behind it each part, already escaped.
pub(crate) fn verdict_fold(line: &str, parts: &[String]) -> String {
    let parts: String = parts.iter().map(|p| format!("<li>{p}</li>")).collect();
    format!("<details class=\"verdict unsure\"><summary>{}</summary><ul>{parts}</ul></details>", esc(line))
}

/// The sentence that carries the page's numbers, each in a <b>; `html` is already escaped.
pub(crate) fn headline(html: &str) -> String { format!("<p class=\"headline\">{html}</p>") }

/// The one line that names what has nothing to show; `html` is already escaped.
pub(crate) fn folded(html: &str) -> String { format!("<p class=\"folded\">{html}</p>") }

/// One thing that happened.
pub(crate) struct Event {
    /// Epoch seconds.
    pub at: f64,
    /// Who did it, drawn bold; empty when the record names nobody.
    pub who: String,
    /// What happened, in plain words.
    pub said: String,
    /// The thing it happened to, as the record words it (a command's first words, a file); empty when `said` names it.
    pub what: String,
    /// How it went, drawn quieter; empty when there is nothing to add.
    pub note: String,
    /// The recorded text itself, shown when the line is opened.
    pub detail: String,
    /// The address of its record.
    pub href: String,
}

/// `show` of the newest events, newest first, taken in turn from each source so that a busy one leaves room for the rest.
/// `links` false for a reader who cannot open the records: the line stays, the press does not.
pub(crate) fn feed(mut sources: Vec<Vec<Event>>, show: usize, now: f64, zone: &Zone, links: bool) -> String {
    for s in &mut sources { s.sort_by(|a, b| a.at.total_cmp(&b.at)); }
    let mut events = Vec::with_capacity(show);
    while events.len() < show {
        let before = events.len();
        for s in &mut sources {
            if events.len() < show { events.extend(s.pop()); }
        }
        if events.len() == before { break; }
    }
    events.sort_by(|a, b| b.at.total_cmp(&a.at));
    let mut out = String::from("<ol class=\"feed\">");
    for e in &events {
        let who = if e.who.is_empty() { String::new() } else { format!("<b>{}</b> ", esc(&e.who)) };
        let what = if e.what.is_empty() { String::new() } else { format!(" <code>{}</code>", esc(&e.what)) };
        let note = if e.note.is_empty() { String::new() } else { format!(" <small>{}</small>", esc(&e.note)) };
        let line = format!("{who}{}{what}{note}", esc(&e.said));
        let line = if e.detail.is_empty() { format!("<span>{line}</span>") } else { format!("<details><summary>{line}</summary><code>{}</code></details>", esc(&e.detail)) };
        let open = if links { format!("<a href=\"{}\">open the record</a>", esc(&e.href)) } else { String::new() };
        let _ = write!(out, "<li>{}{line}{open}</li>", stamp(e.at, now, zone));
    }
    out.push_str("</ol>");
    out
}

/// A row of a list whose rows open: its cells, and under them what the row holds. The first row is the headings.
pub(crate) fn opening_rows(heads: &[&str], rows: &[(String, Vec<String>, String)]) -> String {
    let mut out = String::from("<div class=\"opens\"><div class=\"line heads\">");
    for h in heads { let _ = write!(out, "<span>{}</span>", esc(h)); }
    out.push_str("</div>");
    for (id, cells, body) in rows {
        let cells: String = cells.iter().map(|c| format!("<span>{c}</span>")).collect();
        let _ = write!(out, "<details id=\"{}\"><summary class=\"line\">{cells}</summary><div class=\"inside\">{body}</div></details>", esc(id));
    }
    out.push_str("</div>");
    out
}

/// An instant on the reader's clock: "1:54 AM" today, "Dec 21, 1:54 AM" before that, with the year when it is another.
pub(crate) fn stamp(at: f64, now: f64, zone: &Zone) -> String {
    let Some(utc) = (at.is_finite() && at > 0.0).then(|| UtcTimestamp::from_unix_parts(at.floor() as i64, 0)).flatten() else {
        return "<time class=\"unknown\">time not read</time>".to_owned();
    };
    let said = zone.day_clock(at.floor() as i64, zone.date_at(now.floor() as i64));
    // console.js draws every time again in the browser's own zone, by the same rule.
    format!("<time datetime=\"{}\">{said}</time>", utc.format_utc_seconds())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamp_reads_as_a_clock_today_and_as_a_date_before_and_an_unread_time_says_so() {
        let zone = Zone::utc();
        let now = 1_797_931_922.0;
        assert!(stamp(now, now, &zone).ends_with(">9:32 AM</time>"), "{}", stamp(now, now, &zone));
        assert!(stamp(now - 43_200.0, now, &zone).ends_with(">Dec 21, 9:32 PM</time>"));
        assert!(stamp(now - 400.0 * 86_400.0, now, &zone).contains(" 2025, "));
        for unread in [0.0, f64::NAN, f64::INFINITY] {
            assert!(stamp(unread, now, &zone).contains("time not read"));
        }
    }

    #[test]
    fn the_feed_is_the_newest_first_and_escapes_what_it_was_given() {
        let event = |at: f64| Event { at, who: "<seat>".into(), said: format!("said {at}"), what: "<i>".into(), note: String::new(), detail: "a <b>".into(), href: "/x?a=\"b".into() };
        let html = feed(vec![(1..=12).map(|n| event(f64::from(n) * 100.0)).collect()], 8, 5000.0, &Zone::utc(), true);
        assert_eq!(html.matches("<li>").count(), 8);
        assert!(html.find("said 1200") < html.find("said 500") && !html.contains("said 400"), "{html}");
        assert!(html.contains("&lt;seat&gt;") && html.contains("<code>&lt;i&gt;</code>") && html.contains("a &lt;b&gt;") && !html.contains("a=\"b"), "{html}");
        // A reader who cannot open the records gets the line without its press.
        let shut = feed(vec![(1..=3).map(|n| event(f64::from(n) * 100.0)).collect()], 8, 5000.0, &Zone::utc(), false);
        assert!(shut.contains("said 300") && !shut.contains("open the record"), "{shut}");
    }
}
