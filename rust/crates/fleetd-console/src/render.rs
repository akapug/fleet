//! Single-model HTML, fragment, and JSON rendering.
//!
//! Every view (full HTML, `?part=<name>` HTML fragment, and `?format=json`) is drawn from the
//! exact same `PageData` value so no parallel model can drift. Rendered HTML carries an inline
//! `data:` SVG icon (0 external requests), 0 linked resources, and 0 `setInterval` pollers.

use crate::backing::PageData;
use crate::registry::{Page, PAGES};
use crate::settings::ConsoleSettings;
use fleetd_infra::time::{civil_from_days, UtcTimestamp, Zone};
use serde_json::{Map, Value};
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
    /// Why there is no `hub_https`, in a few words after "HTTPS is off:" on the plaintext tailnet page.
    pub https_off: &'a str,
    pub stamp: Option<Stamp>,
    pub beacon: Option<&'a str>,
    pub mentions: usize,
    pub badges: &'a [(&'a str, &'a str)],
    /// The theme chosen in this browser; empty: `console.theme`.
    pub theme: &'a str,
    /// Why a signed-in owner's buttons are not all here, and what to do.
    pub missing: Option<&'a str>,
    /// Present only on a console with an approving device lookup.
    pub window_ttl: Option<u64>,
    /// Approving device name and the window's original expiry; no expiry: until he signs out.
    pub approved_window: Option<(&'a str, Option<u64>)>,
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
    pub card: Option<&'a str>,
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

fn hub_on_you(base: &str, card: Option<&str>) -> String {
    match card {
        Some(card) => format!("{base}/on-you?card={card}"),
        None => format!("{base}/on-you"),
    }
}

/// What a reader on a device nobody added can do next.
const ANSWER_FROM: &str = "To answer, open this page on a phone or laptop that is already added, in its own browser. To answer from this device, ask an agent to add it as yours.";

/// The card above a page for a reader who is not signed in: what signing in allows, and the one way to do it from here.
pub(crate) fn sign_in_card(entry: Entry<'_>, card: Option<&str>) -> String {
    let body = match entry {
        Entry::Device => "<h2>Fleet runs the AI agents that work for you. Sign in to answer what they ask.</h2>\
            <button type=\"button\" data-win id=\"owner-device-sign-in\">Sign in on this device</button><noscript><p class=\"sub\">The button needs JavaScript, which is off in this browser.</p></noscript>".to_owned(),
        Entry::Viewer => return format!(r#"<section class="signin compact" id="sign-in"><p><strong>You can look around here, but not answer.</strong> {ANSWER_FROM}</p></section>"#),
        Entry::Unidentified(why) => return format!(r#"<section class="signin compact" id="sign-in"><p><strong>You can look around here, but not answer.</strong> {ANSWER_FROM}</p><details><summary>Why</summary><p>Fleet could not identify this device on the tailnet: {}.</p></details></section>"#, esc(why)),
        Entry::Unproven(worker) => return format!(r#"<section class="signin compact" id="sign-in"><p><strong>You can look around here, but not answer.</strong></p><details><summary>How to fix it</summary><p>Fleet cannot yet tell this device from one of its worker machines. Reading only: Fleet can’t rule out that this device is the Fab worker <code>{}</code>. Reload after its Tailscale ID is verified and listed in <code>console.worker_devices</code>.</p></details></section>"#, esc(worker)),
        Entry::Hub(base, None) => {
            let url = hub_on_you(base, card);
            let (href, text) = (esc(&url), break_url(&url));
            format!(r#"<h2>Fleet runs the AI agents that work for you. Sign in to answer what they ask.</h2><p>This window is drawn on the computer fleet runs on, so it only reads. Open <a href="{href}" rel="noreferrer">{text}</a> in your laptop’s or phone’s own browser, not in an Orca tab, and press <strong>Sign in on this device</strong> there.</p>"#)
        }
        Entry::Hub(base, Some(ttl)) => {
            let url = hub_on_you(base, card);
            let (href, text) = (esc(&url), break_url(&url));
            let span = match ttl { 0 => window_span(0), n => format!("for {}", window_span(n)) };
            return format!(r#"<section class="signin window" id="sign-in"><div class="windows" id="hub-window"><p role="status">Reading only.</p>
                <button type="button" data-win id="ask-window">Sign in</button><button type="button" data-win id="use-window" hidden>Use my approved window here</button><button type="button" data-win id="check-window" hidden>Check approval</button><span class="remaining"></span>
                <details><summary>How</summary><p>Press <strong>Sign in</strong>, then approve this window from your phone or laptop. It lasts {span}. This window is drawn on the computer fleet runs on, so it only reads until you approve it. On your phone or laptop, open <a href="{href}" rel="noreferrer">{text}</a> in its own browser, not in an Orca tab, and press <strong>Sign in on this device</strong> there. Open <strong>Windows</strong> at the foot of the page and approve only if the code and address match. Then come back here and press <strong>Check approval</strong>.</p></details></div></section>"#);
        }
        Entry::Here => r#"<h2>Fleet runs the AI agents that work for you. Sign in to answer what they ask.</h2><p>Run <code>fleet door</code> <button type="button" data-win id="copy-door">Copy command</button> in a terminal on this computer and open the private link it prints in this browser. Anyone with that link can sign in, so don’t share it.</p>"#.to_owned(),
    };
    format!("<section class=\"signin\" id=\"sign-in\">{body}</section>")
}

/// How long an approved window may write, in words; 0 is no time at all.
pub(crate) fn window_span(ttl: u64) -> String {
    match ttl {
        0 => "until you sign out".to_owned(),
        3600 => "1 hour".to_owned(),
        n if n > 86_400 && n % 86_400 == 0 => format!("{} days", n / 86_400),
        n if n % 3600 == 0 => format!("{} hours", n / 3600),
        60 => "1 minute".to_owned(),
        n if n % 60 == 0 => format!("{} minutes", n / 60),
        1 => "1 second".to_owned(),
        n => format!("{n} seconds"),
    }
}

/// Said to the owner's own device alone: the workers whose device nobody stated, which it was admitted beside.
pub(crate) fn unmapped_note(workers: &[String]) -> String {
    if workers.is_empty() { return String::new(); }
    let names: Vec<String> = workers.iter().map(|w| format!("<code>{}</code>", esc(w))).collect();
    format!("<details class=\"sub\"><summary>A worker machine is not identified</summary><p>Fleet does not know which device is the Fab worker {}, so it refuses only a device of that name. List its Tailscale ID in <code>console.worker_devices</code>.</p></details>", names.join(", "))
}

/// Whether the agents take him for away, and the press that says otherwise; on his own device also the windows that wait for
/// his approval. Who is signed in, and the way out, stand on Settings (crate::places).
pub(crate) fn away_line(device: bool, away: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(state) = away.filter(|s| matches!(*s, "away" | "present")) {
        let (says, to, word) = if state == "away" {
            ("You are here. The record still says you are away.", "back", "Tell them I’m back")
        } else {
            ("You are here, and agents know it.", "away", "I’m going away")
        };
        let _ = write!(
            out,
            r#"{}<span>{says}</span> <button name="action" value="{to}" data-busy="Saving…">{word}</button>{}"#,
            crate::press::form("/api/owner/posture", "posture", &serde_json::json!({})), crate::press::END,
        );
    }
    if device {
        out.push_str(r#"<details class="windows" id="device-windows"><summary data-win>Windows</summary>
            <p>Compare the code and address with the window that asks. Decline if either differs or you didn’t ask.</p>
            <p><strong>Other programs on the computer fleet runs on could read data in this tab and drive this window.</strong> Chat and everyday answers only. No grants.</p>
            <div role="status"></div><button type="button" data-win id="refresh-windows">Refresh windows</button></details>"#);
    }
    out
}

/// A page without a bar: no way to any other page stands on it.
pub(crate) fn bare_shell(title: &str, style: &str, script: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <link rel=\"icon\" href=\"{ICON}\"><title>{}</title><style>{}{style}</style></head><body>{body}<script>{script}</script></body></html>",
        esc(title), CSS.as_str(),
    )
}

/// Chat for somebody of the owner's list of people: the frame of [`render_html_with_meta`] with who he is in the place of the
/// menu, for no other page is his. `key` is his own and goes back with each press; empty where nobody presses.
pub(crate) fn person_shell(settings: &ConsoleSettings, page: &crate::registry::Page, style: &str, script: &str, key: &str, bar: &str, main: &str) -> String {
    let imports = serde_json::json!({"imports": {"/": format!("{}/", *crate::http::ASSETS_AT)}});
    let name = esc(&settings.name);
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,interactive-widget=resizes-content\">\
         <link rel=\"icon\" href=\"{ICON}\"><title>{} - {name}</title><script type=\"importmap\">{imports}</script><style>{}{}{style}.bar small{{flex:1;min-width:0;color:var(--mut)}}</style></head>\
         <body class=\"basic\"{} data-rel=\"{}-0\"><header class=\"bar\">{bar}</header><main data-page=\"{}\">{}</main><script>{script}</script><script src=\"{}/console_hold.js\"></script></body></html>",
        esc(page.title), CSS.as_str(), column_css(settings), if key.is_empty() { String::new() } else { format!(" data-key=\"{}\"", esc(key)) }, esc(&RELEASE), page.key, label_cells(main), *crate::http::ASSETS_AT,
    )
}

pub(crate) fn door_shell(title: &str, console: &str, name: &str, main: &str) -> String {
    let mut html = String::new();
    let app_title = if name == crate::settings::DEFAULT_CONSOLE_NAME {
        String::new()
    } else {
        format!("<meta name=\"apple-mobile-web-app-title\" content=\"{}\">", esc(name))
    };
    let _ = write!(
        html,
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <base href=\"{}\"><link rel=\"icon\" href=\"{ICON}\"><title>{} - {}</title>{}<style>{}{}{}</style></head><body class=\"basic\">\
         <header class=\"bar\"><a class=\"brand\" href=\"{}\">{}</a><input type=\"checkbox\" id=\"menu\" aria-label=\"Menu\"><label for=\"menu\">Menu</label><nav>",
        esc(if console.is_empty() { "/" } else { console }), esc(title), esc(name), app_title, CSS.as_str(), column_css(&ConsoleSettings::default()), DOOR_CSS.as_str(),
        crate::navplan::ROWS[0].path(false), esc(name),
    );
    nav_into(&crate::due_truth::PAGE, &[], false, None, &mut html);
    let _ = write!(html, "</nav></header><main data-page=\"door\"><div class=\"sheet\">{main}</div></main></body></html>");
    html
}

fn window_line(device: &str, until: Option<u64>, zone: &Zone) -> String {
    let (end, time_html, ends) = match until {
        None => ("sign-out".to_owned(), "you sign out".to_owned(), "It has no end of its own: sign out here, end it under Windows on your phone or laptop, or sign out on the device that approved it. It also ends if that device is taken off your list."),
        Some(at) => (at.to_string(), UtcTimestamp::from_unix_parts(at as i64, 0)
            .map_or_else(|| "<time class=\"unknown\">UNKNOWN</time>".to_owned(), |ts| local_time_tag(ts, zone)),
            "When the time is up this window only reads again, until you approve it once more. Sign out ends it sooner."),
    };
    let name = esc(device.split('.').next().unwrap_or(device));
    format!(r#"<div class="me windows" id="approved-window" data-until="{end}"><p>You can write here until {time_html}.</p>
        <button type="button" data-win id="end-window">Sign out</button> <span role="status"></span>
        <details><summary>How it works</summary><p>Approved from <b>{name}</b>, for chat and everyday answers only, no grants. {ends} Closing the tab does not end it: open a new one here and press Use my approved window here.</p></details></div>"#)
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

/// Page bodies without live HTTP dependencies. `write` and the owner door grant different controls.
pub(crate) fn draw_page(
    page: &Page, data: &PageData, query: &Map<String, Value>, write: bool, door: Option<&str>, settings: &ConsoleSettings, signed_in: bool,
) -> Option<String> {
    let panel = |body: String| format!(r#"<section class="panel" data-view="{}">{body}</section>"#, esc(page.key));
    Some(match page.key {
        "actuators" | "burndown" | "configs" | "drives" | "experts" | "features" | "fire" | "landed" | "lanes" | "models" | "morning-trend" => {
            crate::pages_b1::draw(page, data, query, write, door)
        }
        // The "Who can take it" and "Unify" tabs read their own sources, so they stand when the task list does not.
        "work" if data.state != "unknown" || data.facts.contains_key("plan") || data.facts.contains_key("unify") || crate::pages_b2::qv(query, "tab") == "unify" => {
            crate::work_page::draw(data, door, query, settings, signed_in)
        }
        // The list of changes to take out reads by itself, so tab Now draws it when the task list does not.
        "work" => {
            let list = if matches!(crate::pages_b2::qv(query, "tab"), "" | "now") { crate::veto::draw_section(&data.facts, door) } else { String::new() };
            crate::look_supply::unread_page(page.key, "/work", &list, data, query)
        }
        "capacity" if data.state == "unknown" => crate::look_supply::unread_page(page.key, "/capacity", "", data, query),
        "capacity" => crate::capacity_page::draw(data, door, query, settings, signed_in),
        "projects" | "settings" if data.state == "unknown" => {
            let mut out = crate::pages_b2::unknown_panel(page.key, page.title, data);
            // A list that does not read (no settings file yet) takes away none of the keys he may set.
            let asked = crate::pages_b2::qv(query, "setting");
            if page.key == "settings" && door.is_some() && !asked.is_empty() { out.push_str(&crate::pages_tail::unlisted_setting(door, asked)); }
            out
        }
        "projects" => panel(crate::pages_ops_supply::draw_projects(data, query)),
        "settings" => panel(crate::pages_tail::draw_settings(data, door, query)),
        _ => return None,
    })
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
    let theme = [meta.theme, settings.theme.as_str()].into_iter().find_map(|name| THEMES.iter().find(|t| t.key == name)).unwrap_or(&THEMES[0]);
    let worn = if theme.css.is_empty() { String::new() } else { format!(" data-theme=\"{}\"", esc(&theme.key)) };
    let name = esc(&settings.name);
    // With the name at its default the head stays byte for byte what it was, the same law the manifest stands by: no
    // page grows bytes it does not need (the chat weight bar).
    let app_title = if settings.name == crate::settings::DEFAULT_CONSOLE_NAME { String::new() } else { format!("<meta name=\"apple-mobile-web-app-title\" content=\"{name}\">") };
    let _ = write!(html, "<!doctype html><html lang=\"en\"{worn}><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1{}\"><link rel=\"icon\" href=\"{icon}\">\
         <link rel=\"manifest\" href=\"/manifest.webmanifest\"><link rel=\"apple-touch-icon\" href=\"/icon-192.png\">\
         <meta name=\"theme-color\" content=\"#0a0a0f\">{app_title}<title>",
        // Chat fills the window: an open keyboard makes it shorter, so the newest words and the box both stay above it.
        if page.key == "chat" { ",interactive-widget=resizes-content" } else { "" });
    if mentions > 0 { let _ = write!(html, "({} in chat) ", capped(mentions)); }
    let home_css = if page.key == "home" && opts.style.is_empty() { HOME_CSS } else { "" };
    // A sheet too long to carry inside the page is asked for as a file (crate::http::assets::sheet); the shell's own sheet
    // and palette stay inline, being small and needed before any other file arrives.
    let asked = crate::http::sheet(page);
    let inline: &str = if asked.is_empty() { opts.style } else { "" };
    let mode = if opts.advanced { "advanced" } else { "basic" };
    let hub_https = meta.hub_https.filter(|s| s.starts_with("https://") && s.len() > "https://".len());
    // Every import on the page, and in what it imports, is asked for where the browser keeps it (crate::http::ASSETS_AT).
    // Non-village pages carry only `/` -> `ASSETS_AT/` (keeping `/on-you` under its 8,192-byte script bar while still
    // letting `console_voice.js` and dynamic `/console_*.js` imports resolve). Only the Village tab adds `/v/` -> `/v/`
    // (longest-prefix wins over `/` so village modules under `VILLAGE_AT` and their `./` imports stay under `/v/`) and
    // `"three"`, so pages with `console.village` off carry zero extra importmap bytes and zero mention of three.js.
    let mut imports = Map::new();
    imports.insert("/".into(), Value::String(format!("{}/", *crate::http::ASSETS_AT)));
    if opts.main.is_some_and(|m| m.contains(r#"<div class="vl" data-view="village">"#)) {
        imports.insert("/v/".into(), Value::String("/v/".into()));
        imports.insert(
            "three".into(),
            Value::String(format!("{}/village/vendor/three.module.js", *crate::http::assets::VILLAGE_AT)),
        );
    }
    let _ = write!(html, "{} - {name}</title><script type=\"importmap\">{}</script><style>{}{}{}{}{home_css}{}</style>{}</head><body class=\"{mode}\" data-mentions=\"{mentions}\" data-unread=\"{unread}\"",
        esc(page.title), serde_json::json!({"imports": imports}), CSS.as_str(), column_css(settings), PALETTE_CSS.as_str(), inline, theme.css, asked);
    let carries = if page.key == "chat" { 0 } else { opts.style.len() + opts.script.len() };
    if let Some(token) = opts.write_token { let _ = write!(html, " data-key=\"{}\" data-rel=\"{}-{carries}\"", esc(token), esc(&RELEASE)); }
    if opts.read_only { html.push_str(" data-readonly=\"1\""); }
    if let (true, Some(base)) = (meta.tailnet_http, hub_https) { let _ = write!(html, " data-secure=\"{}\"", esc(base)); }
    html.push_str("><header class=\"bar\">");
    let brand = &crate::navplan::ROWS[0];
    let _ = write!(html, "<a class=\"brand{}\" href=\"{}\">{name}</a>", if brand.holds(page.key) { " on" } else { "" }, brand.path(false));
    html.push_str("<input type=\"checkbox\" id=\"menu\" aria-label=\"Menu\"><label for=\"menu\">Menu</label><nav>");
    let board = !opts.extras.is_empty();
    nav_into(page, meta.badges, board, Some(opts.advanced), &mut html);
    html.push_str(
        "</nav>\
         <button type=\"button\" id=\"palette-open\" aria-haspopup=\"dialog\" aria-controls=\"palette\" \
         aria-keyshortcuts=\"Control+k Meta+k\">Find</button><span class=\"asof\">",
    );
    // The themes stand between the menu and Find.
    let mut themes = String::new();
    themes_into(theme, &mut themes);
    html.insert_str(html.rfind("<button type=\"button\" id=\"palette-open\"").unwrap_or(html.len()), &themes);
    let stamp = meta.stamp.unwrap_or_else(|| Stamp::from_page_data(data, None, UtcTimestamp::now()));
    let zone = display_zone(settings);
    stamp_into(&stamp, &zone, &mut html);
    // What is not loaded is named where the header counts it: a phone shows no title.
    let missing: Vec<String> = data.sources.iter().filter(|s| s.state != "ok").map(|s| s.name.replace('_', " ")).collect();
    if let (true, [first, rest @ ..], Some(at)) = (stamp.unknown > 0, missing.as_slice(), html.rfind(" not loaded")) {
        let more = if rest.is_empty() { String::new() } else { format!(" and {} more", rest.len()) };
        html.insert_str(at + " not loaded".len(), &format!(": {}{more}", esc(first)));
    }
    html.push_str("</span></header>");
    // How the page got here is for whoever wonders about the browser's warning: folded, last on Settings.
    let mut foot = String::new();
    if meta.tailnet_http && page.key == "settings" {
        foot.push_str(r#"<details class="sub"><summary>About this connection</summary><p>Tailscale encrypts this connection, but this page uses HTTP, not HTTPS."#);
        if let Some(base) = hub_https {
            let url = format!("{base}{}", page.path);
            let _ = write!(foot, r#" With HTTPS: <a href="{}" rel="noreferrer">{}</a>"#, esc(&url), break_url(&url));
        } else if !meta.https_off.is_empty() {
            let _ = write!(foot, " HTTPS is off: {}.", esc(meta.https_off));
        }
        foot.push_str("</p></details>");
    }
    if opts.reading_only_notice {
        let door = crate::listen::validate_tailnet_door(&settings.tailnet_bind, &settings.tailnet_peers).ok().flatten();
        let plain = door.map(|d| format!("http://{}", std::net::SocketAddr::new(d.bind_ip, settings.port)));
        let base = hub_https.map(str::to_owned).or(plain);
        html.push_str(&sign_in_card(base.as_deref().map_or(Entry::Here, |b| Entry::Hub(b, meta.window_ttl)), opts.card));
    }
    if let Some(why) = meta.missing { let _ = write!(html, "<aside class=\"notice warn\">{}</aside>", esc(why)); }
    if !settings.notice.is_empty() { let _ = write!(html, "<aside class=\"notice\">{}</aside>", esc(&settings.notice)); }
    let _ = write!(html, "<main data-page=\"{}\">", esc(page.key));
    // A page that draws its own strip but was given nothing to draw still has the way out of it.
    let mut tabs = String::new();
    if opts.main.is_none() || !crate::navplan::draws_own_strip(page.key) {
        tabs = crate::navplan::strip(page.key, page.path, &serde_json::Map::new(), board);
        html.push_str(&tabs);
    }
    if let Some((device, until)) = meta.approved_window { html.push_str(&window_line(device, until, &zone)); }
    if let Some(main) = opts.main {
        // A page that draws its own strip draws its own frame (crate::look::sheet); every other page but Chat gets the same one.
        let framed = page.key != "chat" && !crate::navplan::draws_own_strip(page.key);
        if framed { html.push_str(if said_twice(main, &tabs) { "<div class=\"sheet again\">" } else { "<div class=\"sheet\">" }); }
        html.push_str(&label_cells(main));
        if framed { html.push_str("</div>"); }
        close_page(page, opts, &foot, &mut html);
        return html;
    }
    let _ = write!(html, "<h1>{}</h1><p class=\"sub\">{}</p>", esc(page.title), esc(page.cli));
    sources_into(data, &mut html);
    for &part in page.parts {
        let p = esc(part);
        let _ = write!(html, "<section id=\"part-{p}\" class=\"part\" data-part=\"{p}\"><h2>{p}</h2><p class=\"sub\">Loaded on demand via ?part={p}</p></section>");
    }
    facts_into(data, settings.compact_fact_chars, &mut html);
    close_page(page, opts, &foot, &mut html);
    html
}

/// Whether a page's heading only repeats the tab it stands under. It stays the page's h1, and its name is not shown twice.
fn said_twice(main: &str, tabs: &str) -> bool {
    let on = tabs.split_once("aria-current=\"page\"").and_then(|(_, rest)| rest.split_once('>')).and_then(|(_, rest)| rest.split_once("</a>"));
    on.is_some_and(|(name, _)| [" <", "</h1>"].iter().any(|after| main.contains(&format!("<h1>{name}{after}"))))
}

/// Every cell after a row's first carries its column's name (`data-l`), which the sheet draws where a table is folded into
/// blocks and its headings are gone. Done once here for every page's body: a page that wrote its own names keeps them, and
/// a table with no row of headings, or one that stays a table on a phone (`.act`, `.boxes`), is left as it is.
pub(crate) fn label_cells(main: &str) -> String {
    let mut out = String::with_capacity(main.len() + main.len() / 8);
    let mut rest = main;
    while let Some(at) = rest.find("<table") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find("</table>") else { break };
        let (table, after) = rest.split_at(end);
        rest = after;
        let tag = &table[..table.find('>').unwrap_or(0)];
        if table[1..].contains("<table") || tag.contains("class=\"act") || tag.contains("class=\"boxes") { out.push_str(table); } else { label_table(table, &mut out); }
    }
    out.push_str(rest);
    out
}

fn label_table(table: &str, out: &mut String) {
    let mut heads: Vec<String> = Vec::new();
    for (i, row) in table.split("<tr").enumerate() {
        if i == 0 { out.push_str(row); continue; }
        out.push_str("<tr");
        let ths = row.split("<th").skip(1).filter(|c| c.starts_with(['>', ' ']));
        if heads.is_empty() && !row.contains("<td") {
            heads = ths.map(|c| plain_words(c.split_once('>').map_or("", |(_, t)| t.split("</th>").next().unwrap_or("")))).collect();
            out.push_str(row);
            continue;
        }
        let mut col = ths.count();
        for (k, cell) in row.split("<td").enumerate() {
            if k == 0 { out.push_str(cell); continue; }
            out.push_str("<td");
            let tag = cell.split('>').next().unwrap_or("");
            if let Some(name) = heads.get(col).filter(|h| col > 0 && !h.is_empty() && !tag.contains("data-l=")) {
                let _ = write!(out, " data-l=\"{name}\"");
            }
            col += tag.split_once("colspan=\"").and_then(|(_, n)| n.split('"').next()).and_then(|n| n.parse().ok()).unwrap_or(1);
            out.push_str(cell);
        }
    }
}

/// A heading's words without its marks and without the arrow that says how the table is sorted. The text stays escaped.
fn plain_words(html: &str) -> String {
    let mut out = String::new();
    for (i, part) in html.split('<').enumerate() { out.push_str(if i == 0 { part } else { part.split_once('>').map_or("", |(_, t)| t) }); }
    out.replace("&#9662;", "").replace('"', "&quot;").trim().to_owned()
}

/// Render an HTML fragment for `?part=<name>` (e.g. `/signing?part=receipts`, `/climbs?part=curve&id=NAME`).
pub fn render_part_html(page: &Page, part: &str, data: &PageData, settings: &ConsoleSettings, query: &Map<String, Value>) -> String {
    let p = esc(part);
    // No `data-part`: the script asks for each of those again, and this part is asked for when its fold is opened.
    if page.key == "guards" {
        let press = !crate::signed::withheld(data) && data.facts.get("write") != Some(&Value::Bool(false)) && !settings.write_routes.is_empty();
        return format!("<section id=\"part-{p}\">{}</section>", crate::guards_page::rest_part(data, press));
    }
    // A climb's curve: the holder the page left stands under the climb's own id, and this answers under that same id.
    if page.key == "climbs" && part == crate::climbs_page::CURVE {
        let id = query.get("id").and_then(Value::as_str).unwrap_or_default();
        return crate::climbs_page::curve_for(data, id, &settings.budgets, settings);
    }
    let mut html = format!("<section id=\"part-{p}\" class=\"part-body\" data-page=\"{}\" data-part=\"{p}\" data-state=\"{}\">",
        esc(page.key), esc(&data.state));
    if page.key == "signing" {
        html.push_str(&crate::pages_tail::receipts_part(data));
    } else {
        sources_into(data, &mut html);
        facts_into(data, settings.compact_fact_chars, &mut html);
    }
    html.push_str("</section>");
    html
}

fn column_css(settings: &ConsoleSettings) -> String {
    format!(":root{{--col-id:{}ch;--col-seat:{}ch;--col-project:{}ch;--table-stack:{}px}}",
        settings.column_id_ch, settings.column_seat_ch, settings.column_project_ch, settings.table_stack_px)
}

fn link_into(path: &str, label: &str, on: bool, badge: &str, out: &mut String) {
    let cls = if on { " class=\"on\"" } else { "" };
    let _ = write!(out, "<a href=\"{}\"{cls}>{}", esc(path), esc(label));
    if !badge.is_empty() {
        let _ = write!(out, " <span class=\"pill warn\">{}</span>", esc(badge));
    }
    out.push_str("</a>");
}

/// One theme of console_themes.css: its key, its name, and its part of the sheet.
struct Theme { key: String, name: String, css: String }

/// The themes, first the one console.css itself holds.
static THEMES: std::sync::LazyLock<Vec<Theme>> = std::sync::LazyLock::new(|| {
    const START: &str = "html[data-theme=";
    let sheet = shipped_css(&[include_str!("../assets/console_themes.css")]);
    let mut all = vec![Theme { key: "cream".into(), name: "Cream and green".into(), css: String::new() }];
    let starts: Vec<usize> = sheet.match_indices(START).map(|(at, _)| at).filter(|&at| sheet[at..].split('{').nth(1).is_some_and(|b| b.starts_with("--name:"))).collect();
    for (i, &at) in starts.iter().enumerate() {
        let css = &sheet[at..starts.get(i + 1).copied().unwrap_or(sheet.len())];
        let (key, name) = (css[START.len()..].split(']').next().unwrap_or(""), css.split('"').nth(1).unwrap_or(""));
        all.push(Theme { key: key.into(), name: name.into(), css: css.into() });
    }
    all
});

/// The key of the theme called `name`, if there is one.
pub(crate) fn theme_key(name: &str) -> Option<&'static str> {
    THEMES.iter().find(|t| t.key == name).map(|t| t.key.as_str())
}

/// The themes in the menu, each a link the server answers with a cookie (crate::http), as it does for Advanced: no script,
/// and the page is drawn in its theme from the first frame.
fn themes_into(now: &Theme, out: &mut String) {
    out.push_str("<details class=\"group themes\"><summary>Theme</summary><div class=\"drop\">");
    for t in THEMES.iter() {
        let _ = write!(out, "<a{} href=\"?theme={}\">{}</a>", if t.key == now.key { " class=\"on\"" } else { "" }, esc(&t.key), esc(&t.name));
    }
    out.push_str("</div></details>");
}

fn nav_into(current: &Page, badges: &[(&str, &str)], board: bool, advanced: Option<bool>, out: &mut String) {
    let badge = |key: &str| badges.iter().find(|(k, _)| *k == key).map_or("", |(_, v)| *v);
    for row in &crate::navplan::ROWS[1..] {
        let on = row.holds(current.key);
        if row.label != crate::navplan::EXPERIMENTAL {
            link_into(row.path(board), row.label, on, badge(row.page), out);
            continue;
        }
        let _ = write!(out, "<details class=\"group experimental\"{}><summary>{}</summary><div class=\"drop\">", if on { " open" } else { "" }, esc(row.label));
        for page in row.pages() {
            link_into(page.path, page.title, page.key == current.key, badge(page.key), out);
        }
        if let Some(adv) = advanced {
            let _ = write!(out, "<a class=\"adv-toggle{}\" href=\"?advanced={}\" aria-pressed=\"{adv}\">Advanced: {}</a>", if adv { " on" } else { "" }, u8::from(!adv), if adv { "on" } else { "off" });
        }
        out.push_str("</div></details>");
    }
}

fn palette_into(advanced: bool, extras: &[&Page], out: &mut String) {
    out.push_str("<dialog id=\"palette\" aria-labelledby=\"palette-title\" aria-describedby=\"palette-help\"><h2 id=\"palette-title\">Find a view, a switch or an address</h2><form method=\"get\" action=\"/map\"><label for=\"palette-query\">Search views and map addresses</label><input id=\"palette-query\" name=\"q\" type=\"text\" role=\"searchbox\" inputmode=\"search\" maxlength=\"200\" autocomplete=\"off\" autofocus><div class=\"palette-views\" role=\"navigation\" aria-label=\"Matching views\">");
    for page in PAGES.iter().chain(extras.iter().copied()).filter(|p| advanced || p.state != "experimental") {
        let mut label = vec![page.group()];
        if label[0] == page.title { label.clear(); }
        if page.state != "stable" { label.push(page.state); }
        label.push(page.path);
        if advanced { label.push(page.cli); }
        let label = label.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
        let title = esc(page.title);
        let _ = write!(out, "<a href=\"{}\" aria-label=\"{title}\">{title} <small>{}</small><i hidden>{}</i></a>", esc(page.path), esc(&label), esc(page.words));
    }
    out.push_str("<p class=\"palette-empty sub\">No view has that name. Go searches the Map for it.</p></div><p id=\"palette-help\" class=\"sub\">Say in your own words what you look for or want switched; Enter opens the best match. An address searches the Map. Use arrow keys and Enter for views. Escape closes. Ctrl/Meta-K opens from any page.</p><div class=\"palette-actions\"><button id=\"palette-go\" type=\"submit\">Go</button><button id=\"palette-close\" type=\"submit\" formmethod=\"dialog\">Close</button></div></form></dialog>");
}

fn close_page(page: &Page, opts: RenderOptions<'_>, foot: &str, html: &mut String) {
    html.push_str("</main>");
    html.push_str(foot);
    palette_into(opts.advanced, opts.extras, html);
    let home = if page.key == "home" && opts.script.is_empty() { HOME_JS.as_str() } else { "" };
    let _ = write!(html, "<script>{}{home}{}</script><script src=\"{}/console_push.js\"></script></body></html>", opts.script, PALETTE_JS.as_str(), *crate::http::ASSETS_AT);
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
    let clock = zone.clock_12h(t);
    let abbr = zone.abbr_at(t);
    if abbr.is_empty() || abbr == "UTC" {
        format!("{clock:0>8}")
    } else {
        format!("{clock} {abbr}")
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
        out.push_str("as of ");
        time_tag_into(stamp.built.or_else(UtcTimestamp::now), zone, out);
        return;
    }
    let unread = if stamp.unknown > 0 { format!("{} part{} not loaded", stamp.unknown, if stamp.unknown == 1 { "" } else { "s" }) } else { String::new() };
    if stamp.known == 0 {
        out.push_str(&unread);
        return;
    }
    out.push_str("as of ");
    time_tag_into(stamp.oldest.or(stamp.built).or_else(UtcTimestamp::now), zone, out);
    if !unread.is_empty() { let _ = write!(out, ", {unread}"); }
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

pub(crate) fn pill(cls: &str, t: &str) -> String { format!(r#"<span class="pill {cls}">{}</span>"#, esc(t)) }

pub(crate) fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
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
static HOME_JS: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../assets/console.js"), include_str!("../assets/console_renew.js"), include_str!("../assets/console_homegrid.js")]));

static DOOR_CSS: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../assets/console_look.css"), crate::press::CSS, include_str!("../assets/console_door.css")]));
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

/// The release this front runs, by the name of its directory: an open page whose own differs loads itself again (console_renew.js).
static RELEASE: LazyLock<String> = LazyLock::new(|| {
    std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.parent()?.file_name()?.to_string_lossy().into_owned())).unwrap_or_default()
});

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
    /// values (`margin:18px 0 8px`), around `+` in `calc()`, in grid track lists, before a descendant selector (`main
    /// .say`, `table.cols :is(th,td)`) and inside quoted strings. The seats page hovered at 81,920 B on the live
    /// estate; 193 B is the headroom this returns. The folded rows of a phone read "15, 5h ago, 284, 16, not checked":
    /// numbers with no names.
    #[test]
    fn every_cell_after_the_first_names_its_column_once() {
        let html = r##"<p>a</p><table class="cols"><thead><tr><th>Seat</th><th class="num">Turns</th><th><a href="?s=x">Fired &#9662;</a></th><th></th></tr></thead><tbody><tr><td>one</td><td class="n">15</td><td data-l="Own">4</td><td>x</td></tr><tr><td colspan="2">wide</td><td>9</td></tr></tbody></table><table><tr><th>Key</th><td>v</td></tr></table>"##;
        let got = label_cells(html);
        assert!(got.contains(r#"<td>one</td><td data-l="Turns" class="n">15</td><td data-l="Own">4</td><td>x</td>"#), "{got}");
        assert!(got.contains(r#"<td colspan="2">wide</td><td data-l="Fired">9</td>"#), "a wide cell counts the columns it covers: {got}");
        assert!(got.ends_with("<table><tr><th>Key</th><td>v</td></tr></table>"), "a table with no row of headings stays: {got}");
        assert_eq!(label_cells(&got), got, "a second pass adds nothing");
        assert_eq!(label_cells("<table class=\"act\"><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>").matches("data-l").count(), 0);
        assert_eq!(label_cells("no table, <b>bold</b>"), "no table, <b>bold</b>");
    }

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
            sign_in_card(Entry::Hub("https://hub.example.com:7443", None), None),
            sign_in_card(Entry::Hub("https://hub.example.com:7443", Some(3600)), None),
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

#[cfg(test)]
mod stamp_load {
    use super::*;

    /// Where no part of the page gave a time, the header names what is not loaded and no "as of UNKNOWN".
    #[test]
    fn a_page_whose_only_part_is_not_loaded_says_no_unknown_time() {
        let stamp = |known, unknown| Stamp { oldest: None, newest: None, known, unknown, untimed: 0, built: None };
        let mut said = String::new();
        stamp_into(&stamp(0, 1), &Zone::utc(), &mut said);
        assert!(!said.contains("UNKNOWN") && said.contains("1 part not loaded") && !said.starts_with(','), "{said}");
        let mut timed = String::new();
        stamp_into(&stamp(1, 1), &Zone::utc(), &mut timed);
        assert!(timed.contains("as of ") && timed.contains(", 1 part not loaded"), "{timed}");
    }
}
