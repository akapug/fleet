//! Inline bundles and versioned browser files.
use crate::render::{shipped_css, shipped_js};
use std::sync::LazyLock;

static CHAT_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_chat.css")]));
const LOOK_HOME_CSS: &str = include_str!("../../assets/console_look_home.css");
/// What an agent said to him, in its row on Home (crate::look_home): only on a page that has one.
static HOME_SAID_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_home_said.css")]));
static PROJECT_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_project.css")]));
static HOME_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, LOOK_HOME_CSS, include_str!("../../assets/console_homegrid.css")]));
static ON_YOU_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_on_you.css")]));
static SEATS_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_look.css"), include_str!("../../assets/console_seats.css")]));
/// The rules only one view of /seats draws, after the shared sheet: the By place tab's, Team tab's and one agent's page's.
static BY_PLACE_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_by_place.css")]));
static TEAM_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_team.css")]));
static SHARED_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_shared.css")]));
static AGENT_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_agent.css")]));
const LOOK_CSS: &str = concat!(include_str!("../../assets/console_look.css"), include_str!("../../assets/console_charts.css"));
static PRESS_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[crate::press::CSS]));
static NODES_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_nodes.css")]));
pub(super) static NODES_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../../assets/console.js"), include_str!("../../assets/console_nodes.js")]));
static SUPPLY_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_supply.css")]));
/// Capacity draws the choices about its pools as the Choices page draws its own.
static CAPACITY_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_supply.css"), include_str!("../../assets/console_guards.css")]));
static ACTIVITY_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_activity.css")]));
static SIGNING_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_signing.css")]));
static GUARDS_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_guards.css")]));
static HEALTH_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[LOOK_CSS, include_str!("../../assets/console_health.css")]));
static DRIVES_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[
    ".drive-list{display:flex;flex-direction:column;gap:8px;margin:10px 0}\ndetails.drive-box{margin:0;padding:8px 12px}\n.drive-head{overflow-wrap:anywhere}\n.drive-badges{display:inline-flex;flex-wrap:wrap;gap:4px;margin-left:6px;vertical-align:middle}",
]));
const HOMEGRID_CSS: &[u8] = include_bytes!("../../assets/console_homegrid.css");
const HOMEGRID_JS: &[u8] = include_bytes!("../../assets/console_homegrid.js");
const VOICE_CSS: &[u8] = include_bytes!("../../assets/console_voice.css");
/// The voice page: the rules that another product of ours runs too, in front of the page that uses them. One answer at the one address, for
/// the program of a phone call asks for this file by name and may be older than the console that answers it.
pub static VOICE_JS: LazyLock<String> = LazyLock::new(|| include_str!("../../assets/console_voice_rules.js").replacen("export const", "const", 1) + include_str!("../../assets/console_voice.js"));
/// On Home and On you, the pages whose first line says who is signed in.
pub(super) static SHELL_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../../assets/console.js")]));
/// The script every console page asks for by address, so it weighs the page nothing: the press is busy at once and its
/// script comes when the page is there (console_hold.js), the card for the home screen (console_install.js), then the line
/// that sends this device messages.
static PUSH_SCRIPT: LazyLock<String> = LazyLock::new(|| HOLD_SCRIPT.clone() + &shipped_js(&[include_str!("../../assets/console_install.js"), include_str!("../../assets/console_push.js")]));
/// The first of these by itself, for a page of somebody else than the owner: Chat draws anew only with it (`off`).
static HOLD_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../../assets/console_hold.js")]));
/// The Agents page, and Home where an agent said something: a press on a row's act or its Send has console_seats.js, so the
/// page's own script stays in budget.
pub(super) static SEATS_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../../assets/console.js"), SEATS_PRESS, BOX_PRESS]));
/// In braces: a click handler that returns false stops the click, so a bare `matches(..)&&` made every link and fold dead.
const SEATS_PRESS: &str = r#"onclick=({target:b})=>{b.matches("[data-act]")&&hold(b,"/console_seats.js")};document.querySelector("form[data-seat]")&&import("/console_box.js");"#;
/// Quoting the words he marked and adding a picture, in the box on Chat and on an agent's page: console_box.js, asked for
/// when he first marks a word or steps into the box, as an agent's page is drawn (SEATS_PRESS: his first tap on a sentence
/// quotes it), and by the press on Picture itself (crate::look_seats::PICTURE).
const BOX_PRESS: &str = r#"document.onselectionchange=()=>import("/console_box.js");"#;
/// Every table sorts and folds the same way; what does it is one file any page with a table asks for, lazily, so the
/// widget's own bytes stay out of the page's inline script.
const TABLE_LOAD: &str = "import(\"/console_table.js\")\n";
/// The lines of "This device" (crate::places) are written by one file only Settings asks for.
const PLACES_LOAD: &str = "import(\"/console_places.js\")\n";
static PLACES_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_places.css")]));
// chat::once_of ignores expired keys. Ship the renewal with each sender, not the page shell: an older tab
// may fetch the current module on its next press. Both inline and imported decisions use the same script.
const SEND_KEY: &str = r#"function sendKey(k){const n=Date.now();return n-k?.slice?.(0,13)<=3600000?k:n+""+Math.random()}"#;
static SEATS_MODULE: LazyLock<String> = LazyLock::new(|| shipped_js(&[SEND_KEY, include_str!("../../assets/console_seats.js")]));
static DECIDE_MODULE: LazyLock<String> = LazyLock::new(|| shipped_js(&[SEND_KEY, include_str!("../../assets/console_decide.js")]));
pub(super) static CHAT_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../../assets/console.js"), include_str!("../../assets/console_renew.js"), SEND_KEY, include_str!("../../assets/console_chat.js"), BOX_PRESS]));
/// Chat for somebody the owner let in: his page has no other script (`person_shell`).
pub(super) static PERSON_SCRIPT: LazyLock<String> = LazyLock::new(|| CHAT_SCRIPT.clone() + &shipped_js(&[include_str!("../../assets/console_person.js")]));
pub(super) static PERSON_STYLE: LazyLock<String> = LazyLock::new(|| shipped_css(&[include_str!("../../assets/console_person.css")]));
pub(super) static DECIDE_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../../assets/console.js"), &DECIDE_MODULE]));
pub(super) static HOME_SCRIPT: LazyLock<String> = LazyLock::new(|| shipped_js(&[include_str!("../../assets/console.js"), include_str!("../../assets/console_renew.js"), include_str!("../../assets/console_homegrid.js")]));
/// What tells a Home on which an agent said something.
const HOME_SAID: &str = "<details class=\"saying";
/// What loads a page's parts, and an agent's opened row, is one file such a page asks for.
const PARTS_LOAD: &str = "import(\"/console_parts.js\")\n";

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const KEPT_A_YEAR: &str = "Cache-Control: public, max-age=31536000, immutable\r\n";
/// A file's address, its kind, its own word on being kept, and its bytes.
type Asset = (&'static str, &'static str, &'static str, &'static [u8]);
/// Every file a page or the browser itself asks for, the same bytes for every reader.
static ASSETS: LazyLock<[Asset; 28]> = LazyLock::new(|| [
    ("/console_nodes.css", CSS, "", NODES_STYLE.as_bytes()),
    ("/console_homegrid.css", CSS, "", HOMEGRID_CSS),
    ("/console_voice.css", CSS, "", VOICE_CSS),
    ("/console_homegrid.js", JS, "", HOMEGRID_JS),
    ("/console_windows.js", JS, "", include_bytes!("../../assets/console_windows.js")),
    ("/console_decide.js", JS, "", DECIDE_MODULE.as_bytes()),
    ("/console_seats.js", JS, "", SEATS_MODULE.as_bytes()),
    ("/console_shared.js", JS, "", include_bytes!("../../assets/console_shared.js")),
    ("/console_box.js", JS, "", include_bytes!("../../assets/console_box.js")),
    ("/console_window.js", JS, "", include_bytes!("../../assets/console_window.js")),
    ("/console_agent_page.js", JS, "", include_bytes!("../../assets/console_agent_page.js")),
    ("/console_agent_page.css", CSS, "", include_bytes!("../../assets/console_agent_page.css")),
    ("/console_find.js", JS, "", include_bytes!("../../assets/console_find.js")),
    ("/console_press.js", JS, "", include_bytes!("../../assets/console_press.js")),
    ("/console_words.js", JS, "", include_bytes!("../../assets/console_words.js")),
    ("/console_parts.js", JS, "", include_bytes!("../../assets/console_parts.js")),
    ("/console_places.js", JS, "", include_bytes!("../../assets/console_places.js")),
    ("/console_table.js", JS, "", include_bytes!("../../assets/console_table.js")),
    ("/console_voice.js", JS, "", VOICE_JS.as_bytes()),
    ("/console_call.js", JS, "", include_bytes!("../../assets/console_call.js")),
    ("/console_voice_silero.js", JS, "", include_bytes!("../../assets/console_voice_silero.js")),
    // The speech net's weights: the page asks for them by their version (?v=), so a phone keeps them.
    ("/console_voice_silero.bin", "application/octet-stream", "Cache-Control: private, max-age=31536000, immutable\r\n", include_bytes!("../../assets/console_voice_silero.bin")),
    ("/console_push.js", JS, "", PUSH_SCRIPT.as_bytes()),
    ("/console_hold.js", JS, "", HOLD_SCRIPT.as_bytes()),
    ("/sw.js", JS, "Cache-Control: no-cache\r\n", include_bytes!("../../assets/console_sw.js")),
    ("/manifest.webmanifest", "application/manifest+json", "", include_bytes!("../../assets/manifest.webmanifest")),
    ("/icon-192.png", "image/png", "", include_bytes!("../../assets/icon-192.png")),
    ("/icon-512.png", "image/png", "", include_bytes!("../../assets/icon-512.png")),
]);
/// Where a page finds these files: `/v/` and a name made of their bytes, so an address never answers other bytes than it
/// did, a release that changes none of them leaves the browser what it has, and the page tells a visitor no release.
pub(crate) static ASSETS_AT: LazyLock<String> = LazyLock::new(|| assets_at(&*ASSETS));

static VILLAGE: LazyLock<[Asset; 30]> = LazyLock::new(|| [
    ("/village/style.css", CSS, "", include_bytes!("../../assets/village/style.css")),
    ("/village/village.js", JS, "", include_bytes!("../../assets/village/village.js")),
    ("/village/auth.js", JS, "", include_bytes!("../../assets/village/auth.js")),
    ("/village/boxmap.js", JS, "", include_bytes!("../../assets/village/boxmap.js")),
    ("/village/book-export.js", JS, "", include_bytes!("../../assets/village/book-export.js")),
    ("/village/chat.js", JS, "", include_bytes!("../../assets/village/chat.js")),
    ("/village/house.js", JS, "", include_bytes!("../../assets/village/house.js")),
    ("/village/land.js", JS, "", include_bytes!("../../assets/village/land.js")),
    ("/village/minimap.js", JS, "", include_bytes!("../../assets/village/minimap.js")),
    ("/village/office.js", JS, "", include_bytes!("../../assets/village/office.js")),
    ("/village/residents.js", JS, "", include_bytes!("../../assets/village/residents.js")),
    ("/village/screen.js", JS, "", include_bytes!("../../assets/village/screen.js")),
    ("/village/session-mobility.js", JS, "", include_bytes!("../../assets/village/session-mobility.js")),
    ("/village/stream.js", JS, "", include_bytes!("../../assets/village/stream.js")),
    ("/village/townlayout.js", JS, "", include_bytes!("../../assets/village/townlayout.js")),
    ("/village/voice.js", JS, "", include_bytes!("../../assets/village/voice.js")),
    ("/village/avatars/index.js", JS, "", include_bytes!("../../assets/village/avatars/index.js")),
    ("/village/avatars/cat.js", JS, "", include_bytes!("../../assets/village/avatars/cat.js")),
    ("/village/avatars/dog.js", JS, "", include_bytes!("../../assets/village/avatars/dog.js")),
    ("/village/avatars/fox.js", JS, "", include_bytes!("../../assets/village/avatars/fox.js")),
    ("/village/avatars/human.js", JS, "", include_bytes!("../../assets/village/avatars/human.js")),
    ("/village/avatars/owl.js", JS, "", include_bytes!("../../assets/village/avatars/owl.js")),
    ("/village/avatars/robot.js", JS, "", include_bytes!("../../assets/village/avatars/robot.js")),
    ("/village/backends/ember.js", JS, "", include_bytes!("../../assets/village/backends/ember.js")),
    ("/village/chassis/corsair-4000d-am5.js", JS, "", include_bytes!("../../assets/village/chassis/corsair-4000d-am5.js")),
    ("/village/chassis/hp-z8.js", JS, "", include_bytes!("../../assets/village/chassis/hp-z8.js")),
    ("/village/chassis/hp-z840.js", JS, "", include_bytes!("../../assets/village/chassis/hp-z840.js")),
    ("/village/chassis/lenovo-chassisA-p14s.js", JS, "", include_bytes!("../../assets/village/chassis/lenovo-chassisA-p14s.js")),
    // The village's own vendored three.js r160: its OFFLINE LAW asks for no runtime external request, so it ships here.
    ("/village/vendor/three.module.js", JS, "", include_bytes!("../../assets/village/vendor/three.module.js")),
    ("/village/vendor/OrbitControls.js", JS, "", include_bytes!("../../assets/village/vendor/OrbitControls.js")),
]);
/// Where the village's files are found, by their own bytes, the same way as [`ASSETS_AT`].
pub(crate) static VILLAGE_AT: LazyLock<String> = LazyLock::new(|| assets_at(&*VILLAGE));

pub(super) fn manifest(name: &str) -> Vec<u8> {
    let shipped: &[u8] = include_bytes!("../../assets/manifest.webmanifest");
    if name == crate::settings::DEFAULT_CONSOLE_NAME {
        return shipped.to_vec();
    }
    let mut doc: serde_json::Value = serde_json::from_slice(shipped).unwrap_or_else(|_| serde_json::json!({}));
    doc["name"] = serde_json::Value::String(name.to_owned());
    doc["short_name"] = serde_json::Value::String(name.to_owned());
    serde_json::to_vec(&doc).unwrap_or_else(|_| shipped.to_vec())
}

fn assets_at(files: &[Asset]) -> String {
    let bytes: Vec<&[u8]> = files.iter().flat_map(|(path, .., bytes)| [path.as_bytes(), bytes]).collect();
    fleetd_infra::crypto::sha256(&bytes)[..6].iter().fold("/v/".to_owned(), |at, b| format!("{at}{b:02x}"))
}

/// The file at `path`: its kind, the header on keeping it, its bytes. Under [`ASSETS_AT`] or [`VILLAGE_AT`] a browser
/// keeps it. Under the name of other bytes (a page left open over a release) or under none it is the file as it is now,
/// and no browser keeps it.
pub(crate) fn asset(path: &str) -> Option<(&'static str, &'static str, &'static [u8])> {
    let slash = path.strip_prefix("/v/").and_then(|rest| rest.find('/')).map_or(0, |at| at + "/v/".len());
    let (at, name) = path.split_at(slash);
    let kept = at == *ASSETS_AT || at == *VILLAGE_AT;
    let &(_, kind, keep, bytes) = ASSETS.iter().chain(VILLAGE.iter()).find(|(path, ..)| *path == name)?;
    Some((kind, if keep.is_empty() && kept { KEPT_A_YEAR } else { keep }, bytes))
}

pub(super) fn script(script: &str, page: &crate::registry::Page, main: Option<&str>) -> String {
    // Every table sorts and folds the same way; what does it is one file any page with a table asks for.
    let tables = main.is_some_and(|m| ["<table", "class=\"agh\""].iter().any(|t| m.contains(t)));
    let answers = page.key == "home" && main.is_some_and(|m| m.contains(HOME_SAID));
    // The press on the row of an agent whose program ended (crate::look_home).
    let starts = page.key == "home" && main.is_some_and(|m| m.contains(r#"data-act="resume""#));
    let boxed = page.key == "projects" && main.is_some_and(|m| m.contains(r#"<form id="write""#));
    let opens = if answers || !page.parts.is_empty() || main.is_some_and(|m| m.contains(r#"class="ag-list""#) || m.contains(" data-opens>")) { PARTS_LOAD } else { "" };
    let places = if main.is_some_and(|m| m.contains(r#"<div class="places">"#)) { PLACES_LOAD } else { "" };
    format!("{script}{}{opens}{places}{}", if answers || boxed || starts { SEATS_PRESS } else { "" }, if tables { TABLE_LOAD } else { "" })
}

pub(super) fn style(page: &crate::registry::Page, main: Option<&str>, chat_page: bool, on_you_page: bool, presses: bool) -> String {
    let style = match page.key {
        _ if chat_page => CHAT_STYLE.as_str(),
        _ if on_you_page => ON_YOU_STYLE.as_str(),
        "activity" => ACTIVITY_STYLE.as_str(),
        "home" => HOME_STYLE.as_str(),
        "seats" => SEATS_STYLE.as_str(),
        // Climbs draws the Nodes page's tracks, and asks for that sheet as a file of its own (see `sheet`).
        "nodes" => NODES_STYLE.as_str(),
        "signing" => SIGNING_STYLE.as_str(),
        "health" => HEALTH_STYLE.as_str(),
        "guards" | "choices" => GUARDS_STYLE.as_str(),
        "capacity" => CAPACITY_STYLE.as_str(),
        "work" => SUPPLY_STYLE.as_str(),
        "drives" => DRIVES_STYLE.as_str(),
        "settings" => PLACES_STYLE.as_str(),
        _ => "",
    };
    let view = [("home", HOME_SAID, &HOME_SAID_STYLE), ("chat", " data-shared", &SHARED_STYLE), ("projects", r#"class="panel proj""#, &PROJECT_STYLE), ("seats", r#"<div class="pl""#, &BY_PLACE_STYLE), ("seats", r#"class="tm""#, &TEAM_STYLE), ("seats", r#"class="pane""#, &AGENT_STYLE)].into_iter()
        .find(|(on, mark, _)| page.key == *on && main.is_some_and(|m| m.contains(mark))).map_or("", |(_, _, sheet)| sheet.as_str());
    format!("{style}{view}{}", if presses { PRESS_STYLE.as_str() } else { "" })
}

/// The page's own stylesheet as a `<link>` to the file the console serves, when carrying it inside the page would weigh
/// more than the page holds; empty where the page carries its sheet inline. A page's weight is the bytes it writes, and
/// the sheet is the one part of it that never grows with what the page holds. `shell_asset` keeps a link to a served file
/// out of the page's own links, so this asks for nothing a visitor did not already ask the console for.
pub(crate) fn sheet(page: &crate::registry::Page) -> String {
    match page.key {
        // Climbs draws the Nodes page's tracks; that sheet is asked for as a file, so the climbs of today stay on the page.
        "climbs" => format!("<link rel=\"stylesheet\" href=\"{}/console_nodes.css\">", ASSETS_AT.as_str()),
        _ => String::new(),
    }
}

// danger: release: a browser runs a script it kept from an older release under a newer page
#[cfg(test)]
#[test]
fn a_browser_keeps_a_file_only_under_the_name_of_its_very_bytes() {
    let now = ASSETS_AT.as_str();
    for i in 0..ASSETS.len() {
        let mut next = *ASSETS;
        next[i].3 = b"another release's";
        assert_ne!(assets_at(&next), now, "{} changed and its address did not", ASSETS[i].0);
    }
    for (path, _, own, bytes) in *ASSETS {
        for at in ["", "/v/0123456789ab"] { assert_eq!(asset(&format!("{at}{path}")).map(|a| (a.1, a.2)), Some((own, bytes)), "{at}{path}"); }
        let kept = asset(&format!("{now}{path}")).unwrap();
        assert_eq!((kept.1, kept.2), (if own.is_empty() { KEPT_A_YEAR } else { own }, bytes), "{path}");
    }
}
