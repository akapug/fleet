//! Single-model HTML, fragment, and JSON rendering.
//!
//! Every view (full HTML, `?part=<name>` HTML fragment, and `?format=json`) is drawn from the
//! exact same `PageData` value so no parallel model can drift. Rendered HTML carries an inline
//! `data:` SVG icon (0 external requests), 0 linked resources, and 0 `setInterval` pollers.

use crate::backing::PageData;
use crate::registry::{Page, PAGES};
use crate::settings::ConsoleSettings;
use fleetd_infra::time::{civil_from_days, UtcTimestamp};
use serde_json::Value;
use std::fmt::Write as _;
use std::sync::LazyLock;

/// Data freshness metadata for the header `as of` stamp (gen3 `Console._stamp`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stamp {
    pub oldest: Option<UtcTimestamp>,
    pub newest: Option<UtcTimestamp>,
    pub known: usize,
    pub unknown: usize,
    pub untimed: usize,
    pub built: Option<UtcTimestamp>,
}

impl Stamp {
    /// Derive a gen3-compatible header stamp from a page's `PageData` and optional cache read time.
    pub fn from_page_data(data: &PageData, read_at: Option<UtcTimestamp>, built: Option<UtcTimestamp>) -> Self {
        let ok = data.sources.iter().filter(|s| s.state == "ok").count();
        let bad = data.sources.len().saturating_sub(ok);
        let (at, known, unknown) = if data.sources.is_empty() {
            if data.state == "unknown" { (None, 0, 1) } else { (read_at, usize::from(read_at.is_some()), 0) }
        } else if ok > 0 {
            (read_at.or(built), ok, bad)
        } else {
            (None, 0, bad)
        };
        Self { oldest: at, newest: at, known, unknown, untimed: 0, built }
    }
}

/// Shell chrome metadata (gen3 `_shell`: header stamp, `<title>` unread beacon, mentions dot, nav badges).
#[derive(Clone, Copy, Debug, Default)]
pub struct ShellMeta<'a> {
    pub stamp: Option<Stamp>,
    pub beacon: Option<&'a str>,
    pub mentions: usize,
    pub badges: &'a [(&'a str, &'a str)],
}

/// Options controlling one HTML page render.
#[derive(Clone, Copy, Debug)]
pub struct RenderOptions<'a> {
    pub write_token: Option<&'a str>,
    pub advanced: bool,
    pub read_only: bool,
    /// The page's own draw (gen3 `page.draw`), drawn in place of the generic source and fact listing.
    pub main: Option<&'a str>,
    /// The page's own style and script (gen3 sends a chat room's only with a chat room).
    pub style: &'a str,
    pub script: &'a str,
    /// gen3 `_shell`: a loopback page drawn for no owner session says once that it only reads.
    pub reading_only_notice: bool,
    /// Unread and @mention totals for the `<title>(n) ` beacon and mention favicon dot.
    pub beacon: (u64, u64),
}

/// Strip write affordances from `PageData` for tailnet or unauthenticated draws
/// (`fleetd/console.py:1514-1519`).
pub fn make_read_only(data: &mut PageData) {
    data.facts.insert("write".into(), Value::Bool(false));
    data.facts.remove("reacts");
    data.facts.remove("names");
    if data.facts.contains_key("answers") {
        data.facts.insert("answers".into(), Value::Array(Vec::new()));
    }
}

/// Render the canonical `?format=json` envelope from `PageData`.
pub fn render_json_envelope(page: &Page, data: &PageData) -> Vec<u8> {
    serde_json::to_vec_pretty(&serde_json::json!({"page": page.key, "cli": page.cli, "state": page.state, "data": data}))
        .unwrap_or_else(|_| b"{}".to_vec())
}

/// Draw the Batch 2 page body for `page_key`, when a dedicated gen3 view exists.
pub fn draw_view(
    page_key: &str,
    data: &PageData,
    door: Option<&str>,
    query: &serde_json::Map<String, Value>,
) -> Option<String> {
    crate::pages_b2::draw(page_key, data, door, query)
}

/// Render a full HTML document from `PageData`.
pub fn render_html(
    page: &Page,
    data: &PageData,
    settings: &ConsoleSettings,
    opts: RenderOptions<'_>,
) -> String {
    render_html_with_meta(page, data, settings, opts, ShellMeta::default())
}

/// Render a full HTML document from `PageData` with gen3 shell metadata (header `as of` stamp,
/// `<title>` unread beacon `(n)`, mention favicon dot, and per-page nav badges).
pub fn render_html_with_meta(
    page: &Page,
    data: &PageData,
    settings: &ConsoleSettings,
    opts: RenderOptions<'_>,
    meta: ShellMeta<'_>,
) -> String {
    let mut html = String::new();
    let mentions = meta.mentions.max(opts.beacon.1 as usize);
    let icon = if mentions > 0 { ICON_MENTION } else { ICON };
    let _ = write!(html, "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><link rel=\"icon\" href=\"{icon}\"><title>");
    // The beacon is the unread chat count, so the title says what it counts: on /on-you a bare "(21512)" read as
    // questions waiting on the owner (lead, 12-16). One place, every page.
    if let Some(count) = meta.beacon.filter(|s| !s.is_empty()) {
        let _ = write!(html, "({}) unread chat ", esc(count));
    } else if opts.beacon.0 > 0 {
        let _ = write!(html, "({}) unread chat ", opts.beacon.0);
    }
    let home_css = if page.key == "home" && opts.style.is_empty() { HOME_CSS } else { "" };
    let mode = if opts.advanced { "advanced" } else { "basic" };
    let _ = write!(html, "{} - fleet</title><style>{}{}{}{}{home_css}</style></head><body class=\"{mode}\" data-mentions=\"{mentions}\"",
        esc(page.title), CSS.as_str(), column_css(settings), PALETTE_CSS.as_str(), opts.style);
    if let Some(token) = opts.write_token { let _ = write!(html, " data-key=\"{}\"", esc(token)); }
    if opts.read_only { html.push_str(" data-readonly=\"1\""); }
    html.push_str("><header class=\"bar\"><a class=\"brand\" href=\"/\">fleet</a><span class=\"basic\">basic</span>\
         <input type=\"checkbox\" id=\"menu\" aria-label=\"Menu\"><label for=\"menu\">Menu</label><nav>");
    nav_into(page, opts.advanced, meta.badges, &mut html);
    html.push_str("</nav><button type=\"button\" id=\"palette-open\" aria-haspopup=\"dialog\" aria-controls=\"palette\" \
         aria-keyshortcuts=\"Control+k Meta+k\">Find</button><span class=\"asof\">as of ");
    let stamp = meta.stamp.unwrap_or_else(|| Stamp::from_page_data(data, None, UtcTimestamp::now()));
    stamp_into(&stamp, &mut html);
    html.push_str("</span></header>");
    if opts.reading_only_notice { html.push_str("<p class=\"notice\">Reading only: sign in with <code>fleet door</code> to write.</p>"); }
    if !settings.notice.is_empty() { let _ = write!(html, "<aside class=\"notice\">{}</aside>", esc(&settings.notice)); }
    let _ = write!(html, "<main data-page=\"{}\">", esc(page.key));
    if let Some(main) = opts.main {
        html.push_str(main);
        close_page(page, opts, &mut html);
        return html;
    }
    let _ = write!(html, "<h1>{}</h1><p class=\"sub\">{}</p>", esc(page.title), esc(page.cli));
    sources_into(data, &mut html);
    for &part in page.parts {
        let p = esc(part);
        let _ = write!(html, "<section id=\"part-{p}\" class=\"part\" data-part=\"{p}\"><h2>{p}</h2><p class=\"sub\">Loaded on demand via ?part={p}</p></section>");
    }
    facts_into(data, settings.compact_fact_chars, &mut html);
    close_page(page, opts, &mut html);
    html
}

/// Render an HTML fragment for `?part=<name>` (e.g. `/signing?part=receipts`).
pub fn render_part_html(page: &Page, part: &str, data: &PageData, settings: &ConsoleSettings) -> String {
    let p = esc(part);
    let mut html = format!("<section id=\"part-{p}\" class=\"part-body\" data-page=\"{}\" data-part=\"{p}\" data-state=\"{}\">",
        esc(page.key), esc(&data.state));
    sources_into(data, &mut html);
    facts_into(data, settings.compact_fact_chars, &mut html);
    html.push_str("</section>");
    html
}

fn column_css(settings: &ConsoleSettings) -> String {
    format!(":root{{--col-id:{}ch;--col-seat:{}ch;--col-project:{}ch;--table-stack:{}px}}",
        settings.column_id_ch, settings.column_seat_ch, settings.column_project_ch, settings.table_stack_px)
}

fn link_into(page: &Page, current: &Page, badges: &[(&str, &str)], out: &mut String) {
    let cls = if page.key == current.key { " class=\"on\"" } else { "" };
    let suffix = if page.state == "not moved" { " <small>not moved</small>" } else { "" };
    let _ = write!(out, "<a href=\"{}\"{cls}>{}{suffix}", esc(page.path), esc(page.title));
    if let Some((_, badge)) = badges.iter().find(|(k, v)| *k == page.key && !v.is_empty()) {
        let _ = write!(out, " <span class=\"pill warn\">{}</span>", esc(badge));
    }
    out.push_str("</a>");
}

/// gen3 `_nav`: ungrouped pages as flat links, then each family group as one menu in `navplan::GROUPS` order, its pages
/// in registry order (the order the owner reads the family in), what has not moved last, and the Advanced toggle.
/// Experimental pages sit in their own `Experimental` group (owner 12-12 16:57Z: "anything truly experimental is under
/// experimental"), drawn always and last as a collapsed `details`, each link marked experimental, so nothing is hidden
/// from him while nothing invites a click on unproven pages by default.
fn nav_into(current: &Page, advanced: bool, badges: &[(&str, &str)], out: &mut String) {
    for page in PAGES.iter().filter(|p| p.group.is_empty()) { link_into(page, current, badges, out); }
    let experimental_open = current.group == "Experimental";
    for group in crate::navplan::GROUPS.iter().filter(|g| **g != "Experimental") {
        let members: Vec<&Page> = PAGES.iter().filter(|p| p.group == *group).collect();
        if members.is_empty() { continue; }
        let on = if members.iter().any(|p| p.key == current.key) { " on" } else { "" };
        let _ = write!(out, "<div class=\"group{on}\"><span tabindex=\"0\">{}</span><div class=\"drop\">", esc(group));
        for (state, label) in [("stable", ""), ("experimental", "Experimental"), ("not moved", "Not moved yet")] {
            let rows: Vec<&&Page> = members.iter().filter(|p| p.state == state).collect();
            if rows.is_empty() || (state == "experimental" && !advanced) { continue; }
            if !label.is_empty() { let _ = write!(out, "<hr><small class=\"sect\">{label}</small>"); }
            for row in rows { link_into(row, current, badges, out); }
        }
        let _ = write!(out, "<hr><a href=\"?advanced={}\">Advanced: {}</a></div></div>",
            u8::from(!advanced), if advanced { "on" } else { "off" });
    }
    let members: Vec<&Page> = PAGES.iter().filter(|p| p.group == "Experimental").collect();
    if !members.is_empty() {
        let _ = write!(out, "<details class=\"group experimental\"{}><summary>Experimental <small>({})</small></summary><div class=\"drop\">",
            if experimental_open { " open" } else { "" }, members.len());
        for row in &members {
            link_into(row, current, badges, out);
            out.push_str(" <small class=\"sect\">experimental</small>");
        }
        out.push_str("</div></details>");
    }
}

/// gen3 `_palette`: the registry's own views as links, filtered locally; words or an address go to the Map's GET search.
fn palette_into(advanced: bool, out: &mut String) {
    out.push_str("<dialog id=\"palette\" aria-labelledby=\"palette-title\" aria-describedby=\"palette-help\"><h2 id=\"palette-title\">Find a view or address</h2><form method=\"get\" action=\"/map\"><label for=\"palette-query\">Search views and map addresses</label><input id=\"palette-query\" name=\"q\" type=\"text\" role=\"searchbox\" inputmode=\"search\" maxlength=\"200\" autocomplete=\"off\" autofocus><div class=\"palette-views\" role=\"navigation\" aria-label=\"Matching views\">");
    for page in PAGES.iter().filter(|p| advanced || p.state != "experimental") {
        let mut label = vec![page.group];
        if page.state != "stable" { label.push(page.state); }
        label.push(page.path);
        if advanced { label.push(page.cli); }
        let label = label.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
        let title = esc(page.title);
        let _ = write!(out, "<a href=\"{}\" aria-label=\"{title}\">{title} <small>{}</small></a>", esc(page.path), esc(&label));
    }
    out.push_str("<p class=\"palette-empty sub\">No matching views.</p></div><p id=\"palette-help\" class=\"sub\">Choose a view, or submit words or an address to search the Map. Use arrow keys and Enter for views. Escape closes. Ctrl/Meta-K opens from any page.</p><div class=\"palette-actions\"><button id=\"palette-go\" type=\"submit\">Go</button><button id=\"palette-close\" type=\"submit\" formmethod=\"dialog\">Close</button></div></form></dialog>");
}

/// Close `<main>`, then the palette and the page's scripts, as gen3 `_shell` does on every page.
fn close_page(page: &Page, opts: RenderOptions<'_>, html: &mut String) {
    html.push_str("</main>");
    palette_into(opts.advanced, html);
    let home = if page.key == "home" && opts.script.is_empty() { HOME_JS.as_str() } else { "" };
    let _ = write!(html, "<script>{}{home}{}</script></body></html>", opts.script, PALETTE_JS.as_str());
}

fn clock_12h(ts: UtcTimestamp) -> String {
    let day_s = ts.unix_parts().0.rem_euclid(86_400);
    let (h24, min) = ((day_s / 3600) as u32, ((day_s / 60) % 60) as u32);
    format!("{:02}:{min:02} {}", if h24 % 12 == 0 { 12 } else { h24 % 12 }, if h24 < 12 { "AM" } else { "PM" })
}

/// An age in the console's words (gen3 `console.py ago_words`): the largest whole unit, a negative age as `0s`. Every page
/// calls it, whether its ages are signed or not; its one copy is fleetd_infra's.
pub use fleetd_infra::time::ago_words;

/// A UTC instant to the minute, `(year, month, day, hour, minute)`, on fleetd_infra's calendar. The console's date
/// formatters spell their own layouts from it; none redoes the calendar math.
pub(crate) fn utc_ymdhm(secs: i64) -> (i64, i64, i64, i64, i64) {
    let ((y, m, d), rem) = (civil_from_days(secs.div_euclid(86_400)), secs.rem_euclid(86_400));
    (y, m, d, rem / 3600, rem / 60 % 60)
}

fn time_tag_into(ts: Option<UtcTimestamp>, out: &mut String) {
    match ts {
        Some(t) => { let _ = write!(out, "<time datetime=\"{}\">{}</time>", t.format_utc_seconds(), clock_12h(t)); }
        None => out.push_str("<time class=\"unknown\">UNKNOWN</time>"),
    }
}

/// Port of gen3 `Console._stamp` (`fleetd/console.py:1717-1751`).
fn stamp_into(stamp: &Stamp, out: &mut String) {
    if stamp.known == 0 && stamp.unknown == 0 && stamp.untimed == 0 {
        time_tag_into(stamp.built.or_else(UtcTimestamp::now), out);
        return;
    }
    let unread = if stamp.unknown > 0 { format!(", {} unread", stamp.unknown) } else { String::new() };
    if stamp.known == 0 {
        time_tag_into(None, out);
        out.push_str(&unread);
        return;
    }
    time_tag_into(stamp.oldest.or(stamp.built).or_else(UtcTimestamp::now), out);
    out.push_str(&unread);
    if stamp.untimed > 0 { let _ = write!(out, ", {} of unknown age", stamp.untimed); }
    if let (Some(oldest), Some(newest)) = (stamp.oldest, stamp.newest) {
        let delta = newest.unix_parts().0 - oldest.unix_parts().0;
        if delta >= 60 { let _ = write!(out, " (data read over {})", ago_words(delta)); }
    }
}

fn sources_into(data: &PageData, out: &mut String) {
    out.push_str("<section class=\"sources\"><h2>Sources</h2><ul>");
    for source in &data.sources {
        let _ = write!(out, "<li><b>{}</b> {}", esc(&source.name), esc(&source.state));
        if let Some(why) = &source.why { let _ = write!(out, " — {}", esc(why)); }
        let _ = write!(out, " <small>bounded, {} bytes</small></li>", source.bytes_read);
    }
    out.push_str("</ul></section>");
}

const RECORD_KEYS: &[&str] = &["seat", "title", "ask", "id", "from", "text", "name", "state", "status"];

fn facts_into(data: &PageData, compact_chars: usize, out: &mut String) {
    out.push_str("<section class=\"facts\"><h2>Facts</h2>");
    for (key, open, item_open, item_close, close) in [
        ("records", "<div class=\"cards\">", "<article class=\"card\">", "</article>", "</div>"),
        ("rows", "<ol class=\"rows\">", "<li>", "</li>", "</ol>"),
    ] {
        if let Some(items) = data.facts.get(key).and_then(Value::as_array) {
            out.push_str(open);
            for item in items {
                out.push_str(item_open);
                record_text(item, compact_chars, out);
                out.push_str(item_close);
            }
            out.push_str(close);
        }
    }
    let encoded = serde_json::to_string_pretty(&data.facts).unwrap_or_else(|_| "{}".into());
    let _ = write!(out, "<details open><summary>machine-readable model</summary><pre>{}</pre></details></section>", esc(&encoded));
}

fn record_text(value: &Value, compact_chars: usize, out: &mut String) {
    for &key in RECORD_KEYS {
        if let Some(text) = value.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            escape_into(text, out);
            out.push(' ');
        }
    }
    if let Some(object) = value.as_object() {
        let extra: Vec<String> = object.iter().filter(|(k, _)| !RECORD_KEYS.contains(&k.as_str()))
            .map(|(k, v)| format!("{k}: {}", compact(v, compact_chars))).collect();
        if !extra.is_empty() { let _ = write!(out, "<small>{}</small>", esc(&extra.join("; "))); }
    }
}

fn compact(value: &Value, max_chars: usize) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
    let limit = max_chars.max(8);
    if encoded.chars().count() <= limit { encoded }
    else { format!("{}…", encoded.chars().take(limit).collect::<String>()) }
}

/// `input` HTML-escaped, as a new string: the console's one `esc`.
pub fn esc(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    escape_into(input, &mut out);
    out
}

/// Escape HTML special characters including `&`.
pub fn escape_into(input: &str, out: &mut String) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

const ICON: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'%3E%3Ccircle cx='8' cy='8' r='6' fill='%237eb8a2'/%3E%3C/svg%3E";
const ICON_MENTION: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 16 16'%3E%3Ccircle cx='8' cy='8' r='6' fill='%237eb8a2'/%3E%3Ccircle cx='12.5' cy='3.5' r='3.5' fill='%23e8594f'/%3E%3C/svg%3E";
const HOME_CSS: &str = include_str!("../assets/console_homegrid.css");
static HOME_JS: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_homegrid.js")]));

/// gen3's own shell sheet (fleetd/console.css) and palette sheet, stripped of block comments and leading indent
/// just as `shipped_js` strips JS comments, so every page load pays only for live rules.
static CSS: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../assets/console.css")]));
static PALETTE_CSS: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../assets/console_palette.css")]));
static PALETTE_JS: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console_palette.js")]));

/// A stylesheet as the page carries it: block comments and leading indentation are for the source's reader, not bytes every load pays for.
pub(crate) fn shipped_css(parts: &[&str]) -> String {
    let mut out = String::new();
    for raw in parts {
        let mut rest = *raw;
        let mut clean = String::with_capacity(raw.len());
        while let Some(start) = rest.find("/*") {
            clean.push_str(&rest[..start]);
            match rest[start + 2..].find("*/") {
                Some(end) => rest = &rest[start + 2 + end + 2..],
                None => { rest = ""; break; }
            }
        }
        clean.push_str(rest);
        for line in clean.lines().map(str::trim).filter(|l| !l.is_empty()) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// A script as the page carries it: comment lines and indentation are for the source's reader, not bytes every load pays for.
pub(crate) fn shipped_js(parts: &[&str]) -> String {
    let mut out = String::new();
    for raw in parts {
        for line in raw.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("//")) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}
