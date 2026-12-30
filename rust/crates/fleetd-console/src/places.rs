//! The two places of what is set up once (the rule: crate::navplan), under the find box of the Settings page. "This device" is the device
//! he reads it on; "Programs Fleet can use" is each program Fleet works with where it finds it. A line is a name and how it
//! stands; a press opens it, and so does its address: `/settings?back=/chat/x#calls` opens Calls with the way back.
//! assets/console_places.js and console_push.js write the lines only his browser can answer.

use crate::pages_b2::sv;
use crate::render::esc;
use serde_json::Value;
use std::fmt::Write as _;

/// Who reads the page, always the owner: a reader who is not signed in is shown neither place.
pub(crate) struct Here<'a> {
    /// The signed-in device; None on the computer fleet runs on.
    pub device: Option<&'a str>,
    /// Where the computer fleet runs on signs out.
    pub door: Option<&'a str>,
    /// The public key of the messages, where this device can have them.
    pub push_key: Option<&'a str>,
    /// Whether the voice speaks through this page.
    pub speaks: bool,
}

/// One line; `body` is drawn already.
fn line(id: &str, name: &str, state: &str, body: &str) -> String {
    line_attr(id, "", name, state, body)
}

fn line_attr(id: &str, attr: &str, name: &str, state: &str, body: &str) -> String {
    format!(r#"<details class="place" id="{}"{attr}><summary>{} <span>{}</span></summary><div>{body}</div></details>"#, esc(id), esc(name), esc(state))
}

pub(crate) fn draw(here: &Here<'_>, programs: Result<&[Value], &str>) -> String {
    let device = here.device.map(|d| d.split('.').next().unwrap_or(d));
    let out = match (device, here.door) {
        (Some(_), _) => r#"<p>You can answer and change things here.</p><button type="button" id="owner-sign-out">Sign out</button>"#.to_owned(),
        (None, door) => format!("<p>You can answer and change things here. Messages and calls are set up on the phone or laptop that gets them.</p>{}",
            door.map_or_else(String::new, |d| format!(r#"<a class="button" href="{}?out=1">Sign out</a>"#, esc(d)))),
    };
    let mut lines = line("signed-in", "Signed in", device.unwrap_or("this computer"), &out);
    if let Some(key) = here.push_key {
        lines += &line("messages", "Messages", "", &format!(r#"<p>What needs you arrives as a notification.</p><div id="push" data-push-key="{}"><button type="button" disabled>Turn on</button> <button type="button" hidden>Send a test message</button> <span role="status"></span></div>"#, esc(key)));
    }
    if device.is_some() { lines += &line("calls", "Calls", "", ""); }
    if here.speaks { lines += &(line("loud", "How loud", "", "") + &line("mic", "Microphone", "", "")); }
    let mut html = format!(r#"<div class="places"><section><h2>This device</h2>{lines}</section>"#);
    match programs {
        Ok(list) if !list.is_empty() => {
            let _ = write!(html, r#"<section id="programs"><h2>Programs Fleet can use</h2>{}</section>"#, by_job(list));
        }
        Ok(_) => {}
        Err(why) => {
            let _ = write!(html, r#"<section id="programs"><h2>Programs Fleet can use</h2><p class="notice warn">Settings were not read, so Fleet cannot show which programs are on or off: {}</p></section>"#, esc(why));
        }
    }
    html + "</div>"
}

/// The programs under the job they do. The list comes in the order of the jobs.
fn by_job(list: &[Value]) -> String {
    list.chunk_by(|a, b| a["job"] == b["job"]).map(|who| format!("<h3>{}</h3>{}", esc(sv(&who[0], "job")), who.iter().map(program).collect::<String>())).collect()
}

/// The version without the program's own name before it: the name, a leading "version ", and
/// everything from the first comma go; a line that begins with another name stays whole.
fn version_shown(name: &str, version: &str) -> String {
    let rest = if version.to_lowercase().starts_with(&name.to_lowercase()) {
        version[name.len()..].trim_start()
    } else {
        return version.to_owned();
    };
    let rest = if rest.to_lowercase().starts_with("version ") { rest["version ".len()..].trim_start() } else { rest };
    match rest.find(',') { Some(i) => rest[..i].to_owned(), None => rest.to_owned() }
}

/// One program: `{key, job, name, does, found, version, missing, link, off, setting}`. `found` is null where nobody could look.
fn program(p: &Value) -> String {
    let (name, version, missing, link, setting) = (sv(p, "name"), sv(p, "version"), sv(p, "missing"), sv(p, "link"), sv(p, "setting"));
    let (off, found) = (p["off"] == true, p["found"].as_bool());
    let shown = version_shown(name, &version);
    let state: &str = match (off, found) {
        (true, _) => "Off",
        _ if !version.is_empty() => &shown,
        (_, Some(true)) => "Found",
        (_, Some(false)) => "Not here",
        _ => "Not known",
    };
    let mut body = format!("<p>{}</p>", esc(sv(p, "does")));
    if !version.is_empty() { let _ = write!(body, "<p>{}</p>", esc(&version)); }
    if !missing.is_empty() { let _ = write!(body, "<p>{}</p>", esc(missing)); }
    if link.starts_with("https://") { let _ = write!(body, r#"<a class="button" href="{}" target="_blank" rel="noopener">{} {}</a>"#, esc(link), if found == Some(true) { "About" } else { "Get" }, esc(name)); }
    if !setting.is_empty() { let _ = write!(body, r#"<a class="button" href="{}">Turn {}</a>"#, esc(&crate::press::setting_href(setting, setting, "")), if off { "on" } else { "off" }); }
    let attr = if setting.is_empty() { String::new() } else { format!(r#" data-optional="{}""#, esc(setting)) };
    line_attr(&format!("program-{}", sv(p, "key")), &attr, name, state, &body)
}

/// Optional programs Fleet can use on this host, read-only and cached across page loads.
/// Fails closed if `settings.json` exists and cannot be read so disabled programs never render as on.
pub(crate) fn programs(store: &crate::backing::BackingStore) -> Result<Vec<Value>, String> {
    let mut settings = match crate::backing::read_json_document(
        &store.global_path("settings.json"),
        store.limits().max_json_document_bytes,
    ) {
        Ok((Value::Object(map), _)) => map,
        Ok((_, _)) => return Err("settings.json is not a JSON object".to_owned()),
        Err(crate::backing::ReadError::NotFound) => serde_json::Map::new(),
        Err(err) => return Err(err.to_string()),
    };
    if let Some(product) = fleetd_store::settings::SettingsDuty::new_at(&store.global_dir(), store.root()).fold().get("fleet") {
        for key in fleetd_seats::optional_programs::SETTINGS_KEYS {
            if !settings.contains_key(*key) {
                if let Some((v, _)) = product.lookup(key, None) {
                    settings.insert((*key).to_owned(), fleetd_store::settings::val::to_serde(&v));
                }
            }
        }
    }
    Ok(fleetd_seats::optional_programs::list_cached(&store.global_dir(), &settings)
        .into_iter()
        .filter_map(|p| serde_json::to_value(p).ok())
        .collect())
}

#[cfg(test)]
mod version_without_name {
    use super::*;

    /// The row's name is not said again before its version.
    #[test]
    fn a_program_says_its_version_without_its_own_name() {
        for (name, version, shown) in [("Docker", "Docker version 29.10.2, build 57d3eb", "29.10.2"), ("tmux", "tmux 3.4", "3.4"), ("sccache", "sccache 0.15.0", "0.15.0")] {
            let row = program(&serde_json::json!({"key": "k", "name": name, "found": true, "version": version, "does": "d"}));
            assert!(row.contains(&format!(">{shown}<")), "{shown}: {row}");
            assert!(row.contains(&esc(version)), "the whole line stands in the opened row: {row}");
        }
        let other = program(&serde_json::json!({"key": "k", "name": "Browser without a window", "found": true, "version": "Google Chrome for Testing 159.0", "does": "d"}));
        assert!(other.contains(">Google Chrome for Testing 159.0<"), "{other}");
    }
}
