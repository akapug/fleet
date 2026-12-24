//! `fab release daily`, one unit's pass a day: the newest commit that may go out ([`source`]) is made the candidate of the next
//! public release, by `scripts/public-release candidate` as that commit has it, and the room is told what is new in it. It never
//! publishes: the checks, the words of the page and the press stay with a seat (scripts/public-release status TAG).

use crate::export::follow::{load_fleet_settings, resolve_follower_estate, resolve_home_repo};
use crate::release_follower::LIVE_LINK;
use crate::{source, ReleaseSettings};
use fleetd_infra::duty::CliAnswer;
use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// The releases in preparation and the published ones, one folder a tag (scripts/public-release --state).
const STATE: &str = "public-releases";
/// The record of the last published copy (scripts/public-release --cut).
const CUT: &str = "artifacts/fleet/public-cut.json";
const NO_DAY: &str = "prepared by the day's own pass, to be checked and walked before the press. It stood live here, HARM-1 found no wrong \
    allow in it and every test has an answer on it, but whether for a day nobody looked. Whoever presses decides whether it goes out so";
/// Lines of the change list the room gets.
const NEW_LINES: usize = 20;

/// What the room is told, and the key that says it once.
pub struct Said {
    pub key: String,
    pub text: String,
    /// The candidate stands, or is not to be touched, or no commit may go out. False: it should stand and does not.
    pub ok: bool,
}

pub(crate) fn serve(settings: &ReleaseSettings, now_secs: u64) -> CliAnswer {
    let global = settings.global_root.as_deref().unwrap_or(&settings.estate_root);
    let told = pass(settings, now_secs).and_then(|said| {
        let room = load_fleet_settings(global, now_secs)?.get("release.follow.notice_room").and_then(Value::as_str).unwrap_or("release").to_owned();
        ran(Command::new("fleet").args(["chat", "post", "--idempotency-key", &format!("release-daily-{}", said.key), "--room", &room, "--", &said.text]))?;
        Ok(said)
    });
    match told {
        Ok(said) => CliAnswer::out(i32::from(!said.ok), said.text.lines().map(str::to_owned).collect()),
        Err(why) => CliAnswer::refuse(1, format!("fab release daily: {why}")),
    }
}

fn ran(command: &mut Command) -> Result<String, String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let out = command.stdin(std::process::Stdio::null()).output().map_err(|e| format!("{name}: {e}"))?;
    if out.status.success() { return Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned()); }
    Err(format!("{name}: {}", String::from_utf8_lossy(&out.stderr).trim()))
}

/// The whole pass but the post.
pub fn pass(settings: &ReleaseSettings, now_secs: u64) -> Result<Said, String> {
    let global = settings.global_root.as_deref().unwrap_or(&settings.estate_root);
    let cfg = load_fleet_settings(global, now_secs)?;
    let estate = resolve_follower_estate(&cfg, global, &settings.estate_root, &settings.door).ok_or("no release has run live here")?;
    let live = estate.join(LIVE_LINK);
    let repo = resolve_home_repo(&live)?;
    let git = |args: &[&str]| ran(Command::new("git").arg("-C").arg(&repo).args(args));
    let source = source::newest(&source::Ask { global, cfg: &cfg, follower_estate: &estate, repo: &repo, now_secs, only: None, have: None })?;
    let Some(sha) = &source.found else {
        return Ok(Said { key: format!("none-{}", now_secs / 86400), text: format!("No public release is prepared today: {}", source.why()), ok: true });
    };
    let short = &sha[..12];
    let version = git(&["show", &format!("{sha}:rust/Cargo.toml")])?.lines().find_map(|l| l.strip_prefix("version = \"")?.strip_suffix('"').map(str::to_owned))
        .ok_or_else(|| format!("{short}: rust/Cargo.toml names no version"))?;
    let tag = format!("v{version}");
    let said = |key: &str, ok, text| Said { key: format!("{key}-{tag}-{short}"), text, ok };
    let dir = global.join(STATE).join(&tag);
    // Somebody's own work on this release: another commit under it starts every receipt again.
    if ["receipts", "page", "published.json"].iter().any(|kept| dir.join(kept).exists()) {
        let of = read(&dir.join("candidate.json")).and_then(|c| Some(c.get("source")?.as_str()?.to_owned())).unwrap_or_else(|| "a commit it does not name".to_owned());
        if of == *sha { return Ok(said("same", true, format!("Fleet {tag} is prepared from {short} already, the newest commit that may go out."))); }
        let what = if dir.join("published.json").exists() { "is out already: raise the version (rust/Cargo.toml) for the next" } else { "is being checked and stays as it is" };
        return Ok(said("kept", true, format!("{short} may go out, but Fleet {tag}, of {of:.12}, {what}.\n{}", new_since(global, sha, &git))));
    }
    let script = global.join(".state/release-daily/public-release");
    std::fs::create_dir_all(script.parent().unwrap_or(global)).map_err(|e| format!("{}: {e}", script.display()))?;
    let text = git(&["show", &format!("{sha}:scripts/public-release")])? + "\n";
    fleetd_infra::fs::replace_atomic(&script, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", script.display()))?;
    let made = ran(Command::new("python3").arg(&script).arg("--repo").arg(&repo).arg("--state").arg(global.join(STATE)).arg("--cut").arg(global.join(CUT))
        .arg("--settings").arg(global.join("settings.json")).arg("--seats").arg(global.join("fleetd-front/seats")).arg("--live").arg(&live)
        .args(["candidate", &tag, sha, "--no-day", NO_DAY]));
    let news = new_since(global, sha, &git);
    Ok(match made {
        Ok(out) => said("made", true, format!("Fleet {tag} is prepared and not published, from {short}, the newest commit that may go out.\n{out}\n{news}\n\
            Next, by a seat: the docs pass, the change list, the checks and the press. What is missing: scripts/public-release status {tag}")),
        Err(why) => said("refused", false, format!("{short} may go out and Fleet {tag} is not prepared: {why}\n{news}")),
    })
}

fn read(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fleetd_infra::fs::read_regular(path).ok()?).ok()
}

/// The features since the last public release and then the cures, each newest first.
fn new_since(global: &Path, sha: &str, git: &dyn Fn(&[&str]) -> Result<String, String>) -> String {
    let Some(last) = read(&global.join(CUT)).and_then(|c| Some(c.get("source_main")?.as_str()?.to_owned())) else {
        return "What is new is not known: no record of the last public release.".to_owned();
    };
    let said = match git(&["log", "--no-merges", "--format=%s", "--extended-regexp", "--grep=^(feat|fix)[(!:]", &format!("{last}..{sha}")]) {
        Ok(said) => said,
        Err(why) => return format!("What is new is not known: {why}"),
    };
    let mut rows: Vec<&str> = said.lines().filter(|l| l.starts_with("feat") || l.starts_with("fix")).collect();
    rows.sort_by_key(|r| r.starts_with("fix"));
    let more = if rows.len() > NEW_LINES { format!("\n- and {} more: git log {last:.12}..{sha:.12}", rows.len() - NEW_LINES) } else { String::new() };
    format!("What is new since {last:.12}:{}{more}", rows.iter().take(NEW_LINES).map(|r| format!("\n- {r:.160}")).collect::<String>())
}
