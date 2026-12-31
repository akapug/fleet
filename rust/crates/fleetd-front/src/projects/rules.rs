
use super::*;
use fleetd_actuators::secrets_cli::read_secret;
use fleetd_infra::curlcfg::curl_quote;
use fleetd_line::{Curl, Home, Join};
use fleetd_store::settings::{catalog::Catalog, products::Product};
use std::process::Command;
use std::time::Duration;

const SETTING: &str = "chat.join_rooms";
/// One answer is not longer; one that is ends the connection.
const LONGEST: u64 = 8 << 20;
/// A home that takes longer than this to answer is not waited on.
const WAIT: Duration = Duration::from_secs(30);

/// The lines that stand, each with its word, as `room.rs`'s `lines` reads them.
fn lines(global: &Path) -> Result<Vec<Join>, String> {
    let words = Product::fleet(global, None, Catalog::shipped_fleet_arc())
        .lookup_strict(SETTING, None)
        .map_err(|why| format!("{SETTING} did not read ({why})"))?;
    Ok(words.as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(|word| Join::read(word).ok()).collect())
}

/// The rules of `project`'s room at the home it has joined, one a line, and under each a change that was made to it.
pub(crate) fn rules(state_root: &Path, global: &Path, project: &str, name: Option<&str>) -> Result<Vec<String>, String> {
    let lines: Vec<Join> = lines(global)?;
    let picked = lines.iter().filter(|line| line.project == project).filter(|line| name.map_or(true, |name| line.name == name));
    let line = match picked.collect::<Vec<_>>().as_slice() {
        [one] => *one,
        [] => return Err(format!("is in no room of another home: `fleet room join {project} ...` joins one, `fleet projects list --all` names the projects of this computer")),
        many => return Err(format!("is in rooms at {}: say which one with key=NAME", many.iter().map(|line| format!("{} (key={})", line.url, line.name)).collect::<Vec<_>>().join(", "))),
    };
    // The address and the key are found as `knows` finds them (room.rs: `fn lines`, `fn key`, `struct Curl`): the key
    // stands in the vault alone, and goes to the home by curl's own standard input.
    let key = read_secret(global, state_root, &format!("room-line-{}", line.name)).map_err(|why| format!("the key of that room did not read ({why})"))?;
    let home = Curl { url: line.url.clone(), key };
    // The project's id there: one of the home's projects of this name, else the one it shows when it shows one.
    let (status, view, why) = home.names_said();
    let theirs = match (status, view.as_ref()) {
        (200, Some(view)) if !view.projects.is_empty() => view.projects.iter()
            .find(|p| p.id.eq_ignore_ascii_case(project) || p.name.eq_ignore_ascii_case(project))
            .or((view.projects.len() == 1).then_some(&view.projects[0]))
            .map(|p| p.id.clone())
            .ok_or(format!("the key opens {} projects at {}, and none of them is called {project}", view.projects.len(), home.url))?,
        (200, Some(_)) => return Err(format!("{} knows the key, and it opens no project there: ask whoever gave it to you", home.url)),
        (200, None) => return Err(format!("what answers at {} is no home of a shared room: is the address right?", home.url)),
        (0, _) => return Err(format!("{} does not answer: is the address right, and does it run?", home.url)),
        (401, _) => return Err(format!("{} does not know this key", home.url)),
        (403, _) => return Err(if why.is_empty() { format!("{} refused this key", home.url) } else { format!("{} refused: {why}", home.url) }),
        (404, _) => return Err(format!("{} keeps no shared room for this key: is the address right?", home.url)),
        (status, _) => return Err(format!("{} is not ready now ({status}); say it again later", home.url)),
    };
    let (status, book) = get(&home, &format!("/v1/projects/{}/rules", segment(&theirs)));
    let book = match (status, book) {
        (200, Some(book)) => book,
        (200, None) => return Err(format!("{} answered what is no rule book for {project}", home.url)),
        (404, _) => return Err(format!("{} keeps no rules for {project} there", home.url)),
        (0, None) => return Err(format!("{} does not answer: say it again later", home.url)),
        (status, _) => return Err(format!("{} is not ready now ({status}); say it again later", home.url)),
    };
    // Fields that are missing are left out, never an error.
    let mut said = Vec::new();
    let changes: Vec<&Value> = book.get("changes").and_then(Value::as_array).into_iter().flatten().collect();
    let mut values: Vec<(&String, &Value)> = book.get("values").and_then(Value::as_object).into_iter().flatten().collect();
    values.sort_by_key(|(name, _)| name.as_str());
    let of_rule = |change: &Value, name: &str| change.get("body").and_then(|body| body.get("rule")).and_then(Value::as_str) == Some(name);
    for (name, value) in &values {
        said.push(format!("{name} = {}", value.as_str().unwrap_or_default()));
        for change in changes.iter().filter(|change| of_rule(change, name)) {
            said.push(change_line(change));
        }
    }
    // A change of a rule the book no longer holds is said too, under its own name.
    for change in changes.iter().filter(|change| !values.iter().any(|(name, _)| of_rule(change, name))) {
        let rule = change.get("body").and_then(|body| body.get("rule")).and_then(Value::as_str).unwrap_or("a rule");
        said.push(format!("{rule} was changed:"));
        said.push(change_line(change));
    }
    if said.is_empty() {
        return Ok(vec![format!("{project} has no rules at {}", home.url)]);
    }
    Ok(said)
}

/// A project's id as one part of a path: a website's holds a slash ("proj:ada/orchard").
fn segment(id: &str) -> String {
    id.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

/// One change of a rule as a person reads it: who, when, what it was, and why. A field that is missing is left out.
fn change_line(change: &Value) -> String {
    let body = change.get("body");
    let from = body.and_then(|body| body.get("from")).and_then(Value::as_str);
    let reason = body.and_then(|body| body.get("reason")).and_then(Value::as_str);
    let who = change.get("actor").and_then(|actor| actor.get("name")).and_then(Value::as_str)
        .or_else(|| change.get("actor").and_then(|actor| actor.get("id")).and_then(Value::as_str))
        .unwrap_or("someone");
    let when = change.get("at").and_then(Value::as_u64).map(day).unwrap_or_default();
    let was = from.map(|from| format!(": was {from}")).unwrap_or_default();
    let why = reason.filter(|reason| !reason.is_empty()).map(|why| format!(". Why: {why}")).unwrap_or_default();
    format!("  changed by {who} on {when}{was}{why}")
}

/// One word of a home, asked with the line's key as `Curl` asks it (fleetd-line wire.rs): the key goes in by curl's own
/// standard input, stands in no argument and no file, and goes to the home the setting names, or nowhere.
/// -> the status, 0 for none, and what it said, when that reads.
fn get(home: &Curl, path: &str) -> (u16, Option<Value>) {
    let mut config = Vec::new();
    let mut line = |name: &str, value: &str| {
        config.extend_from_slice(name.as_bytes());
        config.extend_from_slice(b" = ");
        curl_quote(&mut config, value.as_bytes());
        config.push(b'\n');
    };
    line("url", &format!("{}{path}", home.url));
    line("header", &format!("Authorization: Bearer {}", home.key));
    line("header", "Fleet-Core: 1");
    let mut cmd = Command::new("curl");
    // No address of another scheme and no redirect.
    cmd.args(["-q", "--silent", "--globoff", "--proto", if home.url.starts_with("https") { "=https" } else { "=http" }, "--connect-timeout", "10", "--config", "-"])
        .env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .args(["--max-time", "30", "--write-out", "\n%{http_code}"]);
    let Ok(got) = fleetd_infra::child::capped(&mut cmd, Some(&config), WAIT + Duration::from_secs(5), LONGEST as usize) else { return (0, None) };
    let Some(text) = got.ok().then(|| got.out_text()) else { return (0, None) };
    let (body, status) = text.rsplit_once('\n').unwrap_or_default();
    (status.parse().unwrap_or(0), serde_json::from_str(body).ok())
}

/// A home's stamp of a change (`at`, milliseconds) as a person reads it: `December 30`, and the year when it is another
/// than this one's. A stamp that does not read is left out, never an error.
fn day(millis: u64) -> String {
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let seconds = i64::try_from(millis / 1000).unwrap_or(i64::MAX);
    let (year, month, day) = fleetd_infra::time::civil_from_days(seconds.div_euclid(86_400));
    let month = MONTHS[(month - 1).rem_euclid(12) as usize];
    let this_year = fleetd_infra::time::civil_from_days(fleetd_infra::time::now_epoch().floor() as i64 / 86_400).0;
    if year == this_year { format!("{month} {day}") } else { format!("{month} {day}, {year}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_reads_as_a_person_reads_it() {
        let change = json!({"id": "e9-c", "at": 1798650000000_u64, "kind": "rule", "actor": {"id": "github:mia", "name": "Mia"},
            "body": {"rule": "who_may_call", "from": "members", "to": "owner", "reason": "too many calls at night", "revision": 3}});
        let said = change_line(&change);
        assert!(said.contains("changed by Mia on December 30: was members. Why: too many calls at night"), "{said}");
        // A field that is missing is left out, never an error.
        assert!(change_line(&json!({"actor": {"name": "Mia"}})).contains("changed by Mia on "), "a missing field is left out");
    }
}