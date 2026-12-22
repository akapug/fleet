//! Single-model HTML, fragment, and JSON rendering.
//!
//! Every view (full HTML, `?part=<name>` HTML fragment, and `?format=json`) is drawn from the
//! exact same `PageData` value so no parallel model can drift. Rendered HTML carries an inline
//! `data:` SVG icon (0 external requests), 0 linked resources, and 0 `setInterval` pollers.

use crate::backing::PageData;
use crate::registry::{Page, PAGES};
use crate::settings::ConsoleSettings;
use fleetd_infra::time::{civil_from_days, UtcTimestamp, Zone};
use serde_json::Value;
use std::fmt::Write as _;
use std::sync::LazyLock;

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

#[derive(Clone, Copy, Debug, Default)]
pub struct ShellMeta<'a> {
    /// Only for pages served directly over HTTP on the tailnet listener.
    pub tailnet_http: bool,
    pub hub_https: Option<&'a str>,
    pub stamp: Option<Stamp>,
    pub beacon: Option<&'a str>,
    pub mentions: usize,
    pub badges: &'a [(&'a str, &'a str)],
    /// Present only on a console with an approving device lookup.
    pub window_ttl: Option<u64>,
    /// Approving device name and the window's original expiry.
    pub approved_window: Option<(&'a str, u64)>,
}

/// Options controlling one HTML page render.
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderOptions<'a> {
    pub write_token: Option<&'a str>,
    pub advanced: bool,
    pub read_only: bool,
    pub main: Option<&'a str>,
    pub style: &'a str,
    pub script: &'a str,
    pub reading_only_notice: bool,
    /// Unread and @mention totals: `data-unread`, the `<title>(n in chat) ` beacon and the mention favicon dot.
    pub beacon: (u64, u64),
    pub extras: &'a [&'a Page],
}

/// A count as people read it: past 99 it is only "many".
pub fn capped(n: usize) -> String { if n > 99 { "99+".to_owned() } else { n.to_string() } }

/// Who reads the page without being signed in, and so what the one card above it says.
pub(crate) enum Entry<'a> {
    /// The owner's own device, one press away.
    Device,
    /// A device nobody added as the owner's.
    Viewer,
    /// A tailnet device whose daemon whois found no owner (unreachable, tagged, or another login).
    Unidentified(&'a str),
    /// The owner's device, while this Fab worker has no verified Tailscale ID that rules the device out.
    Unproven(&'a str),
    /// A window drawn on the computer fleet runs on, whose owner signs in on a device of their own at this base
    /// (`scheme://authority`, e.g. `https://hub.example.com:7443` or `http://100.64.0.1:7433`).
    Hub(&'a str, Option<u64>),
    /// The computer fleet runs on, with no address for other devices.
    Here,
}

/// The door address as link text: a `<wbr>` after each "/" and ":" and before each ".", so the browser may break the address at its separators and never inside a word — the same cure break_identities (pages_ops_supply.rs) gives account names.
fn break_url(s: &str) -> String {
    let e = esc(s);
    let mut out = String::with_capacity(e.len() + 16);
    for ch in e.chars() {
        match ch {
            '/' | ':' => { out.push(ch); out.push_str("<wbr>"); }
            '.' => { out.push_str("<wbr>"); out.push('.'); }
            _ => out.push(ch),
        }
    }
    out
}

/// The card above a page for a reader who is not signed in: what signing in allows, and the one way to do it from here.
pub(crate) fn sign_in_card(entry: Entry<'_>) -> String {
    let body = match entry {
        Entry::Device => "<h2>Sign in to answer</h2><p>You can look around, and nothing here changes until you do. Signing in lets this device answer questions and change settings.</p>\
            <button type=\"button\" data-win id=\"owner-device-sign-in\">Sign in on this device</button><noscript><p class=\"sub\">The button needs JavaScript, which is off in this browser.</p></noscript>".to_owned(),
        Entry::Viewer => return r#"<section class="signin compact"><p><strong>You can look around here, but not answer.</strong> Open this page in an added laptop or phone’s own browser to answer.</p></section>"#.to_owned(),
        Entry::Unidentified(why) => return format!(r#"<section class="signin compact"><p><strong>You can look around here, but not answer.</strong></p><details><summary>Why</summary><p>Fleet could not identify this device on the tailnet: {}.</p></details></section>"#, esc(why)),
        Entry::Unproven(worker) => return format!(r#"<section class="signin compact"><p><strong>You can look around here, but not answer.</strong></p><details><summary>How to fix it</summary><p>Fleet cannot yet tell this device from one of its worker machines. Reading only: Fleet can’t rule out that this device is the Fab worker <code>{}</code>. Reload after its Tailscale ID is verified and listed in <code>console.worker_devices</code>.</p></details></section>"#, esc(worker)),
        Entry::Hub(base, None) => {
            let url = format!("{base}/on-you");
            let (href, text) = (esc(&url), break_url(&url));
            format!(r#"<h2>Sign in to answer</h2><p>This window is drawn on the hub, the computer fleet runs on, so it only reads. Open <a href="{href}" rel="noreferrer">{text}</a> in your laptop’s or phone’s own browser, not in an Orca tab, and press <strong>Sign in on this device</strong> there.</p>"#)
        }
        Entry::Hub(base, Some(ttl)) => {
            let url = format!("{base}/on-you");
            let (href, text) = (esc(&url), break_url(&url));
            let duration = match ttl {
                3600 => "1 hour".to_owned(),
                n if n % 3600 == 0 => format!("{} hours", n / 3600),
                60 => "1 minute".to_owned(),
                n if n % 60 == 0 => format!("{} minutes", n / 60),
                1 => "1 second".to_owned(),
                n => format!("{n} seconds"),
            };
            // One line and its button, above every page: what happens after the press is said after the press.
            return format!(r#"<section class="signin window"><div class="windows" id="hub-window"><p role="status">Approve this window from your phone or laptop to write here for {duration}.</p>
                <button type="button" data-win id="ask-window">Request approval</button><button type="button" data-win id="check-window" hidden>Check approval</button><span class="remaining"></span>
                <details><summary>How it works</summary><p>This window is drawn on the hub, so it only reads until you approve it. On your phone or laptop, open <a href="{href}" rel="noreferrer">{text}</a> in its own browser, not in an Orca tab, and press <strong>Sign in on this device</strong> there. Open <strong>Windows</strong> and approve only if the code and address match. Then come back here and press <strong>Check approval</strong>.</p></details></div></section>"#);
        }
        Entry::Here => r#"<h2>Sign in to answer</h2><p>You can look around, and nothing here changes until you do. Run <code>fleet door</code> <button type="button" data-win id="copy-door">Copy command</button> in a terminal on this computer and open the private link it prints in this browser. Anyone with that link can sign in, so don’t share it.</p>"#.to_owned(),
    };
    format!("<section class=\"signin\">{body}</section>")
}

/// The line that says this browser is signed in, on what, and the way out. `device` is the device's network name; without
/// one the reader is on the computer fleet runs on, and `controls` is the page that signs out.
pub(crate) fn signed_in_line(device: Option<&str>, controls: Option<&str>) -> String {
    let name = device.map_or_else(|| "this computer".to_owned(), |d| esc(d.split('.').next().unwrap_or(d)));
    let mut out = format!("<p class=\"me\">Signed in on <b>{name}</b>. You can answer and change things here.");
    if device.is_some() { out.push_str(" <button type=\"button\" id=\"owner-sign-out\">Sign out</button>"); }
    if let Some(href) = controls {
        let _ = write!(out, " <a href=\"{}\">{}</a>", esc(href), if device.is_some() { "More controls" } else { "Controls and sign out" });
    }
    out.push_str("</p>");
    if device.is_some() {
        out.push_str(r#"<details class="windows" id="device-windows"><summary data-win>Windows</summary>
            <p>Compare the code and address with the window on the hub. Decline if either differs or you didn’t ask.</p>
            <p><strong>Other programs on the hub could read data in this tab and drive this window.</strong> Chat and everyday answers only. No grants.</p>
            <div role="status"></div><button type="button" data-win id="refresh-windows">Refresh windows</button></details>"#);
    }
    out
}

fn window_line(device: &str, until: u64, zone: &Zone) -> String {
    let time_html = UtcTimestamp::from_unix_parts(until as i64, 0)
        .map_or_else(|| "<time class=\"unknown\">UNKNOWN</time>".to_owned(), |ts| local_time_tag(ts, zone));
    let name = esc(device.split('.').next().unwrap_or(device));
    format!(r#"<div class="me windows" id="approved-window" data-until="{until}"><p>You can write here until {time_html}.</p>
        <button type="button" data-win id="end-window">End</button> <span role="status"></span>
        <details><summary>How it works</summary><p>Approved from <b>{name}</b>, for chat and everyday answers only, no grants. When the time is up this window only reads again, until you approve it once more.</p></details></div>"#)
}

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

pub fn draw_view(
    page_key: &str,
    data: &PageData,
    door: Option<&str>,
    query: &serde_json::Map<String, Value>,
) -> Option<String> {
    crate::pages_b2::draw(page_key, data, door, query)
}

pub fn render_html_with_meta(
    page: &Page,
    data: &PageData,
    settings: &ConsoleSettings,
    opts: RenderOptions<'_>,
    meta: ShellMeta<'_>,
) -> String {
    let mut html = String::new();
    let mentions = meta.mentions.max(opts.beacon.1 as usize);
    let unread = meta.beacon.map_or_else(|| opts.beacon.0.to_string(), esc);
    let icon = if mentions > 0 { ICON_MENTION } else { ICON };
    let _ = write!(html, "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><link rel=\"icon\" href=\"{icon}\"><title>");
    if mentions > 0 { let _ = write!(html, "({} in chat) ", capped(mentions)); }
    let home_css = if page.key == "home" && opts.style.is_empty() { HOME_CSS } else { "" };
    let mode = if opts.advanced { "advanced" } else { "basic" };
    let _ = write!(html, "{} - fleet</title><style>{}{}{}{}{home_css}</style></head><body class=\"{mode}\" data-mentions=\"{mentions}\" data-unread=\"{unread}\"",
        esc(page.title), CSS.as_str(), column_css(settings), PALETTE_CSS.as_str(), opts.style);
    if let Some(token) = opts.write_token { let _ = write!(html, " data-key=\"{}\"", esc(token)); }
    if opts.read_only { html.push_str(" data-readonly=\"1\""); }
    html.push_str("><header class=\"bar\"><a class=\"brand\" href=\"/\">fleet</a>");
    html.push_str("<input type=\"checkbox\" id=\"menu\" aria-label=\"Menu\"><label for=\"menu\">Menu</label><nav>");
    nav_into(page, opts.advanced, meta.badges, opts.extras, &mut html);
    let _ = write!(
        html,
        "</nav><a class=\"adv-toggle{}\" href=\"?advanced={}\" aria-pressed=\"{}\">Advanced: {}</a>\
         <button type=\"button\" id=\"palette-open\" aria-haspopup=\"dialog\" aria-controls=\"palette\" \
         aria-keyshortcuts=\"Control+k Meta+k\">Find</button><span class=\"asof\">as of ",
        if opts.advanced { " on" } else { "" },
        u8::from(!opts.advanced),
        if opts.advanced { "true" } else { "false" },
        if opts.advanced { "on" } else { "off" },
    );
    let stamp = meta.stamp.unwrap_or_else(|| Stamp::from_page_data(data, None, UtcTimestamp::now()));
    let zone = display_zone(settings);
    stamp_into(&stamp, &zone, &mut html);
    html.push_str("</span></header>");
    if meta.tailnet_http {
        html.push_str(r#"<p class="sub">Tailscale encrypts this connection, but this page uses HTTP, not HTTPS.</p>"#);
    }
    if opts.reading_only_notice {
        let door = crate::listen::validate_tailnet_door(&settings.tailnet_bind, &settings.tailnet_peers).ok().flatten();
        let plain = door.map(|d| format!("http://{}", std::net::SocketAddr::new(d.bind_ip, settings.port)));
        let hub_https = meta
            .hub_https
            .filter(|s| s.starts_with("https://") && s.len() > "https://".len())
            .map(str::to_owned);
        let base = hub_https.or(plain);
        html.push_str(&sign_in_card(base.as_deref().map_or(Entry::Here, |b| Entry::Hub(b, meta.window_ttl))));
    }
    if !settings.notice.is_empty() { let _ = write!(html, "<aside class=\"notice\">{}</aside>", esc(&settings.notice)); }
    let _ = write!(html, "<main data-page=\"{}\">", esc(page.key));
    if let Some((device, until)) = meta.approved_window { html.push_str(&window_line(device, until, &zone)); }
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

fn nav_into(current: &Page, advanced: bool, badges: &[(&str, &str)], extras: &[&Page], out: &mut String) {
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
        out.push_str("</div></div>");
    }
    let members: Vec<&Page> = PAGES.iter().filter(|p| p.group == "Experimental").collect();
    if !members.is_empty() {
        let _ = write!(out, "<details class=\"group experimental\"{}><summary>Experimental</summary><div class=\"drop\">",
            if experimental_open { " open" } else { "" });
        for row in &members {
            link_into(row, current, badges, out);
        }
        for row in extras {
            link_into(row, current, badges, out);
        }
        out.push_str("</div></details>");
    }
}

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

fn close_page(page: &Page, opts: RenderOptions<'_>, html: &mut String) {
    html.push_str("</main>");
    palette_into(opts.advanced, html);
    let home = if page.key == "home" && opts.script.is_empty() { HOME_JS.as_str() } else { "" };
    let _ = write!(html, "<script>{}{home}{}</script></body></html>", opts.script, PALETTE_JS.as_str());
}

pub(crate) fn display_zone(settings: &ConsoleSettings) -> fleetd_infra::time::Zone {
    let name = settings.timezone.trim();
    if !name.is_empty() {
        if name.eq_ignore_ascii_case("utc") || name == "Etc/UTC" {
            return fleetd_infra::time::Zone::utc();
        }
        if let Ok(z) = fleetd_infra::time::Zone::load(std::path::Path::new("/usr/share/zoneinfo"), name) {
            return z;
        }
    }
    if let Ok(z) = fleetd_infra::time::Zone::load(std::path::Path::new("/usr/share/zoneinfo"), settings.clock_zone.trim()) {
        return z;
    }
    fleetd_infra::time::Zone::local()
}

/// Format a UTC timestamp as a 12-hour wall clock in `zone` (`9:16 PM PST` in a named local zone;
/// `02:28 AM` in UTC so hosts without a local zone never stamp raw `UTC` into human prose).
pub(crate) fn local_clock_12h(ts: UtcTimestamp, zone: &fleetd_infra::time::Zone) -> String {
    let t = ts.unix_parts().0;
    let local = t.saturating_add(zone.offset_at(t));
    let day_s = local.rem_euclid(86_400);
    let (h24, min) = ((day_s / 3600) as u32, ((day_s / 60) % 60) as u32);
    let h12 = if h24 % 12 == 0 { 12 } else { h24 % 12 };
    let ampm = if h24 < 12 { "AM" } else { "PM" };
    let abbr = zone.abbr_at(t);
    if abbr.is_empty() || abbr == "UTC" {
        format!("{h12:02}:{min:02} {ampm}")
    } else {
        format!("{h12}:{min:02} {ampm} {abbr}")
    }
}

/// Format a UTC timestamp as `<time datetime="...Z">9:16 PM PST</time>` in `zone`.
pub(crate) fn local_time_tag(ts: UtcTimestamp, zone: &fleetd_infra::time::Zone) -> String {
    format!("<time datetime=\"{}\">{}</time>", ts.format_utc_seconds(), local_clock_12h(ts, zone))
}

pub use fleetd_infra::time::ago_words;

/// A UTC instant to the minute, `(year, month, day, hour, minute)`, on fleetd_infra's calendar. The console's date
/// formatters spell their own layouts from it; none redoes the calendar math.
pub(crate) fn utc_ymdhm(secs: i64) -> (i64, i64, i64, i64, i64) {
    let ((y, m, d), rem) = (civil_from_days(secs.div_euclid(86_400)), secs.rem_euclid(86_400));
    (y, m, d, rem / 3600, rem / 60 % 60)
}

fn time_tag_into(ts: Option<UtcTimestamp>, zone: &Zone, out: &mut String) {
    match ts {
        Some(t) => out.push_str(&local_time_tag(t, zone)),
        None => out.push_str("<time class=\"unknown\">UNKNOWN</time>"),
    }
}

fn stamp_into(stamp: &Stamp, zone: &Zone, out: &mut String) {
    if stamp.known == 0 && stamp.unknown == 0 && stamp.untimed == 0 {
        time_tag_into(stamp.built.or_else(UtcTimestamp::now), zone, out);
        return;
    }
    let unread = if stamp.unknown > 0 { format!(", {} part{} not loaded", stamp.unknown, if stamp.unknown == 1 { "" } else { "s" }) } else { String::new() };
    if stamp.known == 0 {
        time_tag_into(None, zone, out);
        out.push_str(&unread);
        return;
    }
    time_tag_into(stamp.oldest.or(stamp.built).or_else(UtcTimestamp::now), zone, out);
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

static CSS: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../assets/console.css")]));
static PALETTE_CSS: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../assets/console_palette.css")]));
static PALETTE_JS: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console_palette.js")]));

/// A stylesheet as the page carries it: block comments, leading indentation and the whitespace beside delimiters are for the source's reader, not bytes every load pays for.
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
    trim_css_delimiter_whitespace(&out)
}

/// Drop whitespace beside `{`, `}`, `;`, `,` outside quoted strings; every other run of whitespace collapses to one
/// space. CSS needs the space in `margin: 0 0`, around `+` in `calc()`, between grid tracks, before a descendant
/// selector (`main .say`, `table.cols :is(th,td)`) and inside quoted strings (kept verbatim); the rest is for the
/// source's reader. `:` is deliberately not a delimiter: `main :hover` is not `main:hover`.
fn trim_css_delimiter_whitespace(css: &str) -> String {
    let delim = |c: char| "{};,".contains(c);
    let (mut out, mut quote, mut escaped, mut pending) = (Vec::with_capacity(css.len()), None, false, false);
    for ch in css.chars() {
        if let Some(q) = quote {
            out.push(ch);
            if escaped { escaped = false; }
            else if ch == '\\' { escaped = true; }
            else if ch == q { quote = None; }
            continue;
        }
        if ch.is_whitespace() {
            pending = true;
            continue;
        }
        if pending {
            pending = false;
            if ch != '"' && ch != '\'' {
                if let Some(&last) = out.last() {
                    if !delim(last) && !delim(ch) { out.push(' '); }
                }
            }
        }
        if ch == '"' || ch == '\'' { quote = Some(ch); }
        out.push(ch);
    }
    out.into_iter().collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Gate 8 console pages weight: a stylesheet the page carries drops whitespace that CSS never needs — a line break
    /// or space beside `{`, `}`, `;` or `,` outside a quoted string — while keeping every space CSS needs: between
    /// values (`margin:18px 0 8px`), around `+` in `calc()`, in grid track lists, before a descendant selector
    /// (`main.say`, `table.cols:is(th,td)`) and inside quoted strings. The seats page hovered at 81,920 B on the live
    /// estate; 193 B is the headroom this returns.
    #[test]
    fn shipped_css_drops_only_delimiter_whitespace_and_keeps_every_needed_space() {
        let got = shipped_css(&[
            "/* c */\n.a , .b { margin: 0  0 }\n@media (min-width:11rem){\n  .c{color:red}\n}\n.x{content:\"a, b\";width:calc(15px,0.5vw + 14px,17.5px)}\n",
        ]);
        assert_eq!(
            got,
            ".a,.b{margin: 0 0}@media (min-width:11rem){.c{color:red}}.x{content:\"a, b\";width:calc(15px,0.5vw + 14px,17.5px)}",
        );
        for keep in [
            "margin: 0 0",
            "0.5vw + 14px",
            "main :hover",
            "table.cols :is(th,td) main",
            "grid-template-columns:minmax(11rem,1.7fr) minmax(12.5rem,2fr)",
            "main .say",
            "content:\"a, b\"",
        ] {
            let css = shipped_css(&[keep]);
            assert!(css.contains(keep), "shipped_css dropped a required space from {keep:?}: {css}");
        }
        assert!(!shipped_css(&["a { color: red; }\nb{color:blue}\n"]).contains("}\nb"), "no newline after a closing brace");
        assert!(!shipped_css(&["a { color: red; }\n"]).contains("\n\n"), "no blank lines");
    }

    #[test]
    fn sign_in_door_url_breaks_at_its_separators_and_never_mid_word() {
        for card in [
            sign_in_card(Entry::Hub("https://hub.example.com:7443", None)),
            sign_in_card(Entry::Hub("https://hub.example.com:7443", Some(3600))),
        ] {
            let url = "https://hub.example.com:7443/on-you";
            // The href is the address, whole — no break hint inside the attribute.
            assert!(card.contains(&format!("href=\"{url}\"")), "{card}");
            let text = card
                .split("rel=\"noreferrer\">")
                .nth(1)
                .and_then(|s| s.split("</a>").next())
                .unwrap_or_else(|| panic!("no door link in {card}"));
            assert!(text.contains("<wbr>"), "the door address offers break hints: {text}");
            assert_eq!(text.replace("<wbr>", ""), url, "the hints are zero-width: {text}");
            // Every hint sits at a separator: the text with hints removed has no hint inside a word — check that
            // removing all hints leaves no "<wbr>" glued mid-token by verifying each hint is adjacent to one.
            for (i, _) in text.match_indices("<wbr>") {
                let before = text[..i].chars().last();
                let after = text[i + 5..].chars().next();
                assert!(
                    matches!(before, Some('/') | Some(':')) || matches!(after, Some('.')),
                    "a <wbr> sits inside a word, not at a separator: {text}",
                );
            }
        }
    }
}
