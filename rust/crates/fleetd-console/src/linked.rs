//! The site knows this computer by its one machine key (fleetd_chat::machinekey), whose digits the owner and an admin of the
//! project compare on both pages. Whoever then signs in is kept by [people].

use crate::decisions::DecisionStore;
use crate::guards_page::{key_value, presses, press_key, question, read_looks, seen, Put, JOIN_KEY, ROUTE};
use crate::owner_writes::{e400, e503, WriteRes};
use crate::pages_b2::qenc;
use crate::render::esc;
use fleetd_infra::crypto::{ed25519_public_key, ed25519_sign, hex_encode, sha256_hex};
use fleetd_infra::curlcfg::curl_quote;
use fleetd_infra::time::now_epoch;
use fleetd_line::Join;
use serde_json::{json, Map, Value};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

mod people;
pub use people::Linked;
pub(crate) use people::Signed;

/// The setting: one word of [Join::pair] for each project whose people may sign in here.
pub(crate) const KEY: &str = "console.linked_projects";
/// Before the word itself in the id a press sends.
pub(crate) const ID: &str = "sign-in:";
/// Seconds one question may take.
const WAIT_S: u64 = 6;
const BIGGEST: usize = 64 << 10;
/// What the site takes at most, in bytes.
const MOST: usize = 4096;

/// The three addresses here. The project's site holds the second one too, letter for letter, and sends a browser to no other.
pub const START: &str = "/signin/site";
pub(crate) const BACK: &str = "/signin/site/back";
pub(crate) const OUT: &str = "/signin/site/out";
/// What this browser started, held in the browser alone; the way back is refused without it.
pub(crate) const STARTED: &str = "fleet_signin";
/// Seconds a start is good for.
pub(crate) const START_S: u64 = 600;

/// One signed question to a site; 0 for no answer. No other scheme, no redirect, and nothing of it in the list of programs.
fn ask(seed: &[u8; 32], url: &str, path: &str, body: &Value) -> (u16, Option<Value>) {
    let body = body.to_string();
    if body.len() > MOST { return (0, None); }
    let [key, time, signature] = signed(seed, "POST", path, now_epoch() as u64, &body);
    let mut config = Vec::new();
    for (name, value) in [("url", format!("{url}{path}")), ("header", "Content-Type: application/json".into()), ("header", format!("x-hub-key: {key}")), ("header", format!("x-hub-time: {time}")), ("header", format!("x-hub-signature: {signature}")), ("data-binary", body)] {
        config.extend_from_slice(name.as_bytes());
        config.extend_from_slice(b" = ");
        curl_quote(&mut config, value.as_bytes());
        config.push(b'\n');
    }
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-q", "--silent", "--globoff", "--proto", if url.starts_with("https") { "=https" } else { "=http" }, "--max-time", &WAIT_S.to_string(), "--write-out", "\n%{http_code}", "--config", "-"])
        .env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin");
    let got = fleetd_infra::child::capped(&mut cmd, Some(&config), Duration::from_secs(WAIT_S + 2), BIGGEST);
    let Some(text) = got.ok().filter(|got| got.ok()).map(|got| got.out_text()) else { return (0, None) };
    let (body, status) = text.rsplit_once('\n').unwrap_or_default();
    (status.parse().unwrap_or(0), serde_json::from_str(body).ok())
}

/// The three words that go with a question: whose key, when, and the signature over all of it.
fn signed(seed: &[u8; 32], method: &str, path: &str, time: u64, body: &str) -> [String; 3] {
    let words = format!("fleet-hub/1\n{method}\n{path}\n{time}\n{}", sha256_hex(body.as_bytes()));
    [hex_encode(&ed25519_public_key(seed)), time.to_string(), hex_encode(&ed25519_sign(seed, words.as_bytes()))]
}

fn words() -> [(&'static str, &'static str); 3] { [("no", "No"), ("yes", "Yes"), ("link", "Make a new link")] }

fn state_of(row: &Value) -> String { format!("{} {}", row["state"].as_str().unwrap_or(""), row["name"].as_str().unwrap_or("not joined")) }

/// One row for each project at another site that a line here opens, and for each word no line opens any more.
pub(crate) fn rows(global: &Path, joined: Option<&Value>, held: Option<&Value>) -> Vec<Value> { read_looks(global, joined, held) }

/// The sites whose people may sign in here, of [rows] the owner may read.
pub(crate) fn open_sites(rows: Option<&Value>) -> Vec<String> {
    let open = rows.and_then(Value::as_array).into_iter().flatten().filter(|row| row["state"] == "yes" && row["joined"] == true);
    let sites: std::collections::BTreeSet<String> = open.filter_map(|row| Join::apart(row["id"].as_str()?).map(|(_, url, _)| url.to_owned())).collect();
    sites.into_iter().collect()
}

/// "Sign in here with a project's site" on the Guards page.
pub(crate) fn section(rows: Option<&Value>, end: Option<f64>, press: bool) -> String {
    let title = "<h2>Members of a project may sign in here</h2>";
    if let Some(n) = rows.and_then(Value::as_u64).filter(|n| *n > 0) {
        return format!(r#"{title}<p class="sub">The owner answers this with No or Yes for {}. Names are for the owner.</p>"#, if n == 1 { "the 1 project here that lives on another site".to_owned() } else { format!("each of the {n} projects here that live on another site") });
    }
    let rows = rows.and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if rows.is_empty() || !press { return String::new(); }
    let mut out = format!(r#"{title}<details class="gd-run"><summary>What a member of a project can do from its own site</summary><p class="sub">With Yes, a member of the project opens this console’s address and signs in with the account they have on that site. This computer learns their name and their role in this project, and asks again every minute, so whoever leaves the project there is out here too. They see no page of yours, no setting and no key, and nothing they press counts as yours. It takes two yeses: yours here, and an owner or admin of the project opens the link you then get.</p></details><div class="gds">"#);
    for row in rows {
        let (id, state, joined) = (row["id"].as_str().unwrap_or(""), row["state"].as_str().unwrap_or(""), row["joined"] == true);
        let (project, url, there) = Join::apart(id).unwrap_or((id, "", ""));
        let (name, home) = (row["name"].as_str().unwrap_or(project), url.split_once("://").map_or(url, |(_, host)| host));
        let _ = write!(out, r#"<article {} class="gd" data-sign-in="{}" data-mode="{state}"><h3>{} on {}</h3><p class="gd-eg">Its id there is {}.{}</p>"#, question(&format!("{ID}{id}"), &format!("People of {name} on {home} may sign in here"), project), esc(id), esc(name), esc(home), esc(there),
            if joined { "" } else { " Nobody signs in by it: no line here opens it any more. No takes the word out." });
        if let Some(at) = end { let _ = write!(out, r#"<p class="gd-eg">This setting ends {}. What stood before comes back then.</p>"#, crate::outward::pacific(at)); }
        let (key, words) = (format!("{ID}{id}"), words());
        let shown = match (joined, state) { (false, _) => &words[..1], (true, "yes") => &words[..], _ => &words[..2] };
        let ask = ("yes", format!("Members of {name} on {home} can then sign in to this console with their account there, once an owner or admin of the project has opened the link too. You can take it back here. Yes?"));
        presses(&mut out, ROUTE, &key, &json!({"id": key, "expected": seen(&state_of(row), end)}), shown, state, Some(ask));
        out.push_str("</article>");
    }
    out + "</div>"
}

/// One press of the owner: a project's word in or out of the list, and the link that an owner or admin of the project opens.
/// `address`: where the site is to send people back to, which this console names and no browser does.
pub(crate) fn press(store: &DecisionStore, payload: &Map<String, Value>, address: &str) -> WriteRes {
    let field = |key: &str| payload.get(key).and_then(Value::as_str).unwrap_or("");
    let (id, mode) = (field("id").strip_prefix(ID).unwrap_or(""), field("mode"));
    if !words().iter().any(|word| word.0 == mode) { return Err(e400("mode is no, yes or link; nothing was set.")); }
    press_key(store, KEY, field("expected"), |product, _| {
        let rows = rows(store.global_dir(), key_value(product, JOIN_KEY).as_ref(), key_value(product, KEY).as_ref());
        let Some(row) = rows.iter().find(|row| row["id"] == id && (mode == "no" || row["joined"] == true) && (mode != "link" || row["state"] == "yes")) else {
            return Err(e400("No line of this Fleet opens that project at that address; nothing was set."));
        };
        let words = if mode == "link" || row["state"] == mode { Vec::new() } else { vec![id.to_owned()] };
        Ok((state_of(row), if mode == "no" { Put::Drop(words) } else { Put::Add(words) }))
    })?;
    let (project, url, there) = Join::apart(id).unwrap_or((id, "", ""));
    if mode == "no" { return Ok(json!({"ok": true, "said": format!("Members of {project} may sign in here: No. Whoever was signed in by it is out.")})); }
    let home = url.split_once("://").map_or(url, |(_, host)| host);
    let seed = fleetd_chat::machinekey::ensure(store.state_root()).map_err(|_| e503("Yes is set, but this computer has no key to show that site. Press Make a new link in a moment."))?;
    let digits = fleetd_infra::roommark::spoken(&hex_encode(&ed25519_public_key(&seed)));
    match record_link(&seed, url, there, address) {
        Ok(link) => Ok(json!({"ok": true, "link": link, "detail": link,
            "said": format!("Members of {project} may sign in here: Yes. One step is left: an owner or admin of the project opens this link within 10 minutes, sees the computer {digits} and the address {address} there, and lets it.")})),
        Err(why) => Ok(json!({"ok": true, "said": format!("Members of {project} may sign in here: Yes. {home} gave no link yet, so nobody can sign in: {why} Press Make a new link later.")})),
    }
}

/// This computer's yes to be recorded for one project at one address, by the site's word of now.
fn record_words(seed: &[u8; 32], project: &str, address: &str, word: &str) -> String {
    hex_encode(&ed25519_sign(seed, format!("fleet-hub-record/1\n{project}\n{address}\n{word}").as_bytes()))
}

/// The address of the site's page where an owner or admin of the project lets this computer sign people in.
fn record_link(seed: &[u8; 32], url: &str, project: &str, address: &str) -> Result<String, String> {
    let (status, answer) = ask(seed, url, "/auth/hub/word", &json!({"project": project, "redirect_uri": address}));
    let word = answer.as_ref().and_then(|answer| answer["word"].as_str()).filter(|word| status == 200 && !word.is_empty() && word.len() <= 200 && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.'));
    let Some(word) = word else {
        return Err(match status { 0 => "it does not answer.".into(), 404 => "it does not offer this.".into(), status => format!("it answered {status}.") });
    };
    let signature = record_words(seed, project, address, word);
    Ok(format!("{url}/auth/hub/record?project={}&key={}&redirect_uri={}&word={}&signature={signature}", qenc(project), hex_encode(&ed25519_public_key(seed)), qenc(address), qenc(word)))
}

/// "Sign in with SITE", by the site's own address, for each site whose people may; empty for none.
pub(crate) fn buttons(homes: &[String]) -> String {
    homes.iter().map(|url| format!(r#"<a class="press" href="{START}?at={}">Sign in with {}</a> "#, qenc(url), esc(url.split_once("://").map_or(url.as_str(), |(_, host)| host)))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: login: words the site signs otherwise are refused there, so nobody who left a project is ever heard to be gone.
    #[test]
    fn the_site_reads_what_this_computer_signs() {
        let body = r#"{"projects":["proj:a/b"],"redirect_uri":"https://hub.example/x","ref":"r"}"#;
        assert_eq!(signed(&[7; 32], "POST", "/auth/hub/who", 1_798_700_000, body), ["ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c", "1798700000", "eb96595dd440f53f7e9b4abb74f7fa07d68a81941fe06d779937f6891c65d115068c1f803df03c62452d2055c2d0edd7ce1907281ecd41c41e5ead88bd5b4b08"]);
        assert_eq!(json!({"ref": "r", "redirect_uri": "https://hub.example/x", "projects": ["proj:a/b"]}).to_string().len(), body.len());
        assert_eq!(record_words(&[7; 32], "proj:a/b", "https://hub.example/x", "1798800000000.ab"), "17bc803f4315976842d7e8b27bce0c3d251d8113815a9b7f8816069cfcb8f486ba6852b071cdabda1705002671b8c36c5f62be363ab4836f5ad2a74eced6ea0f");
    }
}
