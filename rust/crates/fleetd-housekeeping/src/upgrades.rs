//! Dependency upgrade registry reader, release-watch pass (decoupled from `seats.do_not_track`),
//! and overdue old-Orca-daemon notifier.
//!
//! Reads `upgrades.dependencies` (`<name>=<json>` keyed rows) so any site or operator can list its own
//! dependencies with `owner`, `new_version`, optional `release_source`, `what_to_read`, `rehearsal`,
//! `act`, `check`, and `way_back`.
//! Release detection checks local override tags (`<global>/.state/upgrades/releases/<dep>`), structured
//! `release_source` probes (`github:<owner>/<repo>`, `npm:<pkg>`, `file:<path>`, `versions_dir:<path>`
//! over credential-free bounded HTTP), and legacy `orca` / `claude-code` signals, decoupled from
//! `seats.do_not_track`, filing one deduplicated row per new release with its owner.

use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::settings::Settings;
use crate::upstream_watch::{day_at, parse_vkey, ReportRow};

/// Setting key holding the per-dependency upgrade registry (`<dep>=<json>` rows).
pub const DEPENDENCIES_KEY: &str = "upgrades.dependencies";
/// Incident lead fallback when a dependency's `owner` is `"lead"`.
pub const LEAD_SEAT_KEY: &str = "incidents.lead_seat";
/// Orca release feed tag file written by `orca-release-check`.
pub const ORCA_TAG_KEY: &str = "seats.orca_release_tag_file";
/// Days before an old Orca daemon holding live seats is overdue.
pub const LAG_DAYS_KEY: &str = "seats.version_lag_days";

const STATE_MAX_BYTES: u64 = 1024 * 1024;
const TAG_MAX_BYTES: u64 = 4096;

/// One parsed entry from `upgrades.dependencies`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencySpec {
    pub name: String,
    pub owner: String,
    pub new_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_source: Option<String>,
    pub what_to_read: String,
    pub rehearsal: String,
    pub act: String,
    pub check: String,
    pub way_back: String,
    /// `auto` (the engine installs it), `tell` (a row is filed) or `off`. A row without it, or with another word, is `tell`.
    pub mode: String,
    /// The word an agent types. A row that names one is silent on a machine without that program.
    #[serde(default)]
    pub command: Option<String>,
    /// Where the program behind it lives, when a wrapper hides it: a file, or a folder whose newest version is started.
    #[serde(default)]
    pub program: Option<String>,
    /// The words that make it print its version (`--version`); empty: it is never asked.
    #[serde(default)]
    pub version_args: Option<String>,
    /// `command`: the installed version is what the command itself prints — a wrapper that execs the real program
    /// for `--version`. Absent: the resolved `program` is asked.
    #[serde(default)]
    pub version_via: Option<String>,
    /// The Electron `app.asar` (or anything inside its install) whose `package.json` names the installed version,
    /// for a program that must not be run to ask: starting it has side effects. Read as package metadata, never run.
    /// The word `running` instead reads the release of the program that runs — the board's own versionlag reader —
    /// with the install `program` names only a second reading.
    #[serde(default)]
    pub version_asar: Option<String>,
    /// A word its version answer holds: another program of the same name is not this one.
    #[serde(default)]
    pub says: Option<String>,
    /// The https address of the file to fetch and of its sha256; `#/json/pointer` picks one word of a JSON page.
    #[serde(default)]
    pub asset: Option<String>,
    #[serde(default)]
    pub checksum: Option<String>,
    /// The program inside that file; `.` is the whole package.
    #[serde(default)]
    pub member: Option<String>,
    /// How a release is tagged (`v{version}`).
    #[serde(default)]
    pub tag: Option<String>,
    /// The words of the program's own check, run on the copy aside and again after the swap.
    #[serde(default, rename = "try")]
    pub try_args: Option<String>,
    /// How to get the program where it is not installed; `fleet upgrades run NAME` says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub get: Option<String>,
    /// Why it stays at its version.
    #[serde(default)]
    pub pin: Option<String>,
    /// Whether a change of the first number may go in by itself.
    #[serde(default)]
    pub major: bool,
    /// The address of the publisher's changelog the reading cuts between the standing and the new version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<String>,
    /// The words that mark a changelog entry as one that touches us.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touches: Vec<String>,
    /// The aside trial the row asks for (`claude`); a row without it is only read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<String>,
}

/// Summary returned by [`notify_overdue_old_daemons`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifySummary {
    pub filed: usize,
    pub deduped: usize,
}

/// A dependency name is a file name under the engine's own folders: `[A-Za-z0-9._-]`, never starting with `.`. One rule for the
/// parser, the engine's look and the aside trial (which deletes `trial/<name>`).
pub fn valid_dep_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Parse `<name>=<json>` rows from `upgrades.dependencies`, skipping empty/malformed entries cleanly.
pub fn parse_dependencies(words: &[String]) -> Vec<DependencySpec> {
    let mut out = Vec::new();
    for raw in words {
        let Some((name, body)) = raw.split_once('=') else { continue };
        let name = name.trim();
        if !valid_dep_name(name) {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(body.trim()) else { continue };
        let field = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let owner = field("owner");
        let new_version = field("new_version");
        let release_source = {
            let raw = field("release_source");
            (!raw.is_empty()).then_some(raw)
        };
        let what_to_read = field("what_to_read");
        let rehearsal = field("rehearsal");
        let act = field("act");
        let check = field("check");
        let way_back = field("way_back");
        if new_version.is_empty()
            || what_to_read.is_empty()
            || rehearsal.is_empty()
            || act.is_empty()
            || check.is_empty()
            || way_back.is_empty()
        {
            continue;
        }
        let word = |k: &str| Some(field(k)).filter(|v| !v.is_empty());
        out.push(DependencySpec {
            name: name.to_owned(),
            owner: if owner.is_empty() { "lead".to_owned() } else { owner },
            new_version,
            release_source,
            what_to_read,
            rehearsal,
            act,
            check,
            way_back,
            mode: word("mode").filter(|m| matches!(m.as_str(), "auto" | "off")).unwrap_or_else(|| "tell".into()),
            command: word("command"),
            program: word("program"),
            version_args: obj.get("version_args").and_then(Value::as_str).map(|v| v.trim().to_owned()),
            version_via: word("version_via"),
            version_asar: word("version_asar"),
            says: word("says"),
            asset: word("asset"),
            checksum: word("checksum"),
            member: word("member"),
            tag: word("tag"),
            try_args: word("try"),
            get: word("get"),
            pin: word("pin"),
            major: obj.get("major").and_then(Value::as_bool).unwrap_or(false),
            changes: word("changes"),
            touches: touches_of(&obj),
            trial: word("trial"),
        });
    }
    out
}

/// The rows with the site's own words over them (`upgrades.site`): `cv=auto` sets one row's mode, `cv={...}` sets the fields
/// it names. Every other field and every other row stands. A word that does not read pins its row, and says so there.
pub fn dependencies(settings: &Settings) -> Vec<DependencySpec> {
    let site = settings.words(crate::upgrade_engine::SITE_KEY);
    let rows: Vec<String> = settings.words_raw(DEPENDENCIES_KEY).iter().map(|raw| {
        let Some((name, body)) = raw.split_once('=') else { return raw.clone() };
        let Ok(Value::Object(mut row)) = serde_json::from_str::<Value>(body.trim()) else { return raw.clone() };
        for (_, over) in site.iter().filter_map(|w| w.split_once('=')).filter(|(n, _)| n.trim() == name.trim()) {
            match (over.trim(), serde_json::from_str::<Value>(over.trim())) {
                (mode @ ("auto" | "tell" | "off"), _) => drop(row.insert("mode".into(), json!(mode))),
                (_, Ok(Value::Object(fields))) => row.extend(fields),
                _ => drop(row.insert("pin".into(), json!(format!("its word in {} does not read", crate::upgrade_engine::SITE_KEY)))),
            }
        }
        format!("{name}={}", Value::Object(row))
    }).collect();
    parse_dependencies(&rows)
}

/// The row's `touches`: a list of words, or one string of words.
fn touches_of(obj: &Value) -> Vec<String> {
    match obj.get("touches") {
        Some(Value::Array(words)) => words
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(words)) => words
            .split([',', ' ', '\t'])
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether any agent's record is kept. A folder that does not list for another reason than absence counts as yes.
fn has_agent(fleet_global: &Path) -> bool {
    match fs::read_dir(fleet_global.join("fleetd-front").join("seats")) {
        Ok(dir) => dir.flatten().any(|e| e.path().extension().is_some_and(|x| x == "json")),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Who hears of a dependency no seat is named for: the keeper of the upgrades, else `incidents.lead_seat`.
pub fn lead_seat(fleet_global: &Path, settings: &Settings) -> String {
    fleetd_seats::realms::keeper_of(fleet_global, None, &[crate::upstream_watch::SENDER, fleetd_seats::here!()]).unwrap_or_else(|| settings.text(LEAD_SEAT_KEY))
}

/// Resolve a dependency's owner: `"lead"` resolves to [`lead_seat`] when there is one.
pub fn resolve_owner(dep_owner: &str, lead_seat: &str) -> String {
    let trimmed = dep_owner.trim();
    if trimmed.is_empty() || trimmed == "lead" {
        let lead = lead_seat.trim();
        if !lead.is_empty() {
            return lead.to_owned();
        }
        return "lead".to_owned();
    }
    trimmed.to_owned()
}

pub fn state_path_under(fleet_global: &Path) -> PathBuf {
    fleet_global.join(".state").join("upgrades").join("state.json")
}

fn strip_version_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']).trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn read_tag_file(path: &Path) -> Option<String> {
    let (bytes, _) = read_no_follow(path, TAG_MAX_BYTES, false).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text.lines().next()?;
    strip_version_prefix(line)
}

pub(crate) fn newest_semver_in_dir(dir: &Path) -> Option<String> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(Vec<u64>, String)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(vkey) = parse_vkey(&name) else { continue };
        let better = best.as_ref().is_none_or(|(b, _)| vkey > *b);
        if better {
            best = Some((vkey, name));
        }
    }
    best.map(|(_, v)| v)
}

pub(crate) fn valid_github_repo(repo: &str) -> Option<(&str, &str)> {
    let (owner, name) = repo.split_once('/')?;
    if name.contains('/') {
        return None;
    }
    let ok = |s: &str| {
        !s.is_empty()
            && !s.contains("..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (ok(owner) && ok(name)).then_some((owner, name))
}

pub(crate) fn valid_npm_pkg(pkg: &str) -> bool {
    if pkg.is_empty() || pkg.contains("..") || pkg.starts_with('/') || pkg.ends_with('/') {
        return false;
    }
    let slash_count = pkg.bytes().filter(|b| *b == b'/').count();
    if slash_count > 1 || (slash_count == 1 && !pkg.starts_with('@')) {
        return false;
    }
    pkg.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'/' | b'-' | b'_' | b'.'))
}

/// `npm:PKG@TAG` splits at the last `@` that is not the scope's own leading one: `@scope/pkg@stable` is package
/// `@scope/pkg` on channel `stable`, `@scope/pkg` alone is package `@scope/pkg` on `latest`.
pub(crate) fn split_npm(rest: &str) -> (&str, Option<&str>) {
    match rest.rfind('@') {
        Some(at) if at > 0 => (&rest[..at], Some(&rest[at + 1..])),
        _ => (rest, None),
    }
}

/// The channel an `npm:` source asks, `latest` when it names none; None for every other source.
pub(crate) fn npm_channel(source: &str) -> Option<String> {
    let (pkg, tag) = split_npm(source.trim().strip_prefix("npm:")?.trim());
    valid_npm_pkg(pkg).then(|| tag.unwrap_or("latest").to_owned())
}

fn valid_npm_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 128
        && !tag.contains("..")
        && tag.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'~'))
}

/// The text of an https page, or the one word a `#/json/pointer` after its address names.
pub(crate) fn word_at(at: &str, get: impl Fn(&str) -> Result<String, String>) -> Result<String, String> {
    let Some((url, pointer)) = at.split_once('#') else { return get(at) };
    let doc: Value = serde_json::from_str(&get(url)?).map_err(|e| format!("{url} is no JSON ({e})"))?;
    doc.pointer(pointer).and_then(Value::as_str).map(str::to_owned).ok_or_else(|| format!("{url} holds no {pointer}"))
}

/// The tag GitHub's own release page is about. The page needs no API call, whose anonymous limit (60 an hour for one
/// address) a busy machine uses up.
fn tag_on_page(page: &str) -> Option<String> {
    page.split("/releases/tag/").skip(1).find_map(|rest| {
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+')))?;
        strip_version_prefix(&rest[..end])
    })
}

/// Probe a structured `release_source` (`github:<owner>/<repo>`, `npm:<pkg>`, `file:<path>`, `versions_dir:<path>`
/// or an `https:` page) using the injected bounded credential-free HTTP fetcher. An Err says why the answer is UNKNOWN.
pub fn probe_release_source<F>(
    source: &str,
    timeout_s: i64,
    max_bytes: usize,
    http_get: &F,
) -> Result<String, String>
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
{
    let source = source.trim();
    let get = |url: &str| http_get(url, timeout_s, max_bytes);
    let json = |url: &str| get(url).and_then(|body| serde_json::from_str::<Value>(&body).map_err(|e| format!("{url} is no JSON ({e})")));
    let none = || format!("{source} gave no version");
    if let Some(repo) = source.strip_prefix("github:") {
        let (owner, name) = valid_github_repo(repo.trim()).ok_or_else(|| format!("{repo} is no repository name"))?;
        let word = |v: Option<&Value>| v.and_then(Value::as_str).and_then(strip_version_prefix);
        let refused = match json(&format!("https://api.github.com/repos/{owner}/{name}/releases/latest")) {
            Ok(doc) => match word(doc.get("tag_name")) {
                Some(tag) => return Ok(tag),
                None => none(),
            },
            Err(why) => why,
        };
        if let Ok(doc) = json(&format!("https://api.github.com/repos/{owner}/{name}/tags?per_page=1")) {
            if let Some(tag) = word(doc.get(0).and_then(|t| t.get("name"))) {
                return Ok(tag);
            }
        }
        let page = get(&format!("https://github.com/{owner}/{name}/releases/latest"));
        return page.ok().and_then(|p| tag_on_page(&p)).ok_or(refused);
    }
    if let Some(rest) = source.strip_prefix("npm:") {
        let (pkg, tag) = split_npm(rest.trim());
        if !valid_npm_pkg(pkg) {
            return Err(format!("{pkg} is no npm name"));
        }
        let tag = tag.unwrap_or("latest");
        if !valid_npm_tag(tag) {
            return Err(format!("{tag} is no npm channel"));
        }
        // A scoped name's `/` is `%2f` on the wire: registry.npmjs.org reads `@scope/pkg` as a path, not a package.
        let doc = json(&format!("https://registry.npmjs.org/{}/{tag}", pkg.replace('/', "%2f")))?;
        return doc.get("version").and_then(Value::as_str).and_then(strip_version_prefix).ok_or_else(none);
    }
    if source.starts_with("https://") {
        return word_at(source, get).and_then(|text| text.lines().next().and_then(strip_version_prefix).ok_or_else(none));
    }
    let path = |prefix: &str| source.strip_prefix(prefix).map(str::trim).filter(|p| !p.is_empty()).map(|p| expand_path(p, None));
    if let Some(path) = path("file:") {
        return read_tag_file(&path).ok_or_else(none);
    }
    path("versions_dir:").and_then(|dir| newest_semver_in_dir(&dir)).ok_or_else(none)
}

/// The newest release of one row: Ok(None) when the row has nothing to ask, Err with the reason when what it asks did
/// not answer.
pub(crate) fn observed_release<F>(
    fleet_global: &Path,
    settings: &Settings,
    dep: &DependencySpec,
    http_get: &F,
) -> Result<Option<String>, String>
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
{
    let local_file = fleet_global.join(".state").join("upgrades").join("releases").join(&dep.name);
    if let Some(tag) = read_tag_file(&local_file) {
        return Ok(Some(tag));
    }
    let mut refused = None;
    if let Some(src) = dep.release_source.as_deref() {
        let timeout_s = settings.int("upstream_watch.fetch_timeout_s").clamp(1, 600);
        let max_bytes = settings
            .int("upstream_watch.fetch_max_bytes")
            .clamp(4096, 16_777_216) as usize;
        match probe_release_source(&crate::upgrade_engine::filled(src, ""), timeout_s, max_bytes, http_get) {
            Ok(tag) => return Ok(Some(tag)),
            Err(why) => refused = Some(why),
        }
    }
    let set = |key: &str| Some(settings.text(key)).filter(|raw| !raw.trim().is_empty()).map(|raw| expand_path(raw.trim(), None));
    let local = match dep.name.as_str() {
        "orca" => set(ORCA_TAG_KEY).and_then(|path| read_tag_file(&path)),
        "claude-code" => set("upstream_watch.versions_dir").and_then(|dir| newest_semver_in_dir(&dir)),
        _ => None,
    };
    match (local, refused) {
        (Some(tag), _) => Ok(Some(tag)),
        (None, Some(why)) => Err(why),
        (None, None) => Ok(None),
    }
}

fn load_state(state_path: &Path) -> Result<Map<String, Value>, String> {
    match read_no_follow(state_path, STATE_MAX_BYTES, false) {
        Ok((bytes, _)) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err("upgrades state is not a JSON object".into()),
            Err(e) => Err(format!("upgrades state did not parse ({e})")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("upgrades state did not read ({e})")),
    }
}

// writes: fleet's own
fn save_state(state_path: &Path, state: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create upgrades state dir ({e})"))?;
    }
    let body = serde_json::to_string_pretty(&Value::Object(state.clone()))
        .map_err(|e| format!("encode upgrades state ({e})"))?;
    replace_atomic(state_path, format!("{body}\n").as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("write upgrades state ({e})"))
}

fn row_of(stage: &str, now_s: i64, outcome: &str, said: String) -> ReportRow {
    ReportRow {
        watch: Some("upgrades".into()),
        day: Some(day_at(now_s)),
        stage: stage.into(),
        outcome: outcome.into(),
        posted: false,
        deduped: false,
        row: None,
        key: None,
        text: Some(said.clone()),
        why: Some(said),
    }
}

/// A release that a person installs, with what its row's reading and trial found when the row has `changes`.
type Left<'d> = (&'d DependencySpec, String, Option<crate::changes::ReleaseNote>);

/// Active store rules citing `dep_name` at a different version than `version`.
pub(crate) fn stale_rules_for_dep(
    fleet_global: &Path,
    dep_name: &str,
    version: &str,
    now_s: i64,
) -> Vec<fleetd_store::store_verbs::ProgramVersionRule> {
    fleetd_store::store_verbs::rules_for_program_version_change(
        fleet_global,
        None,
        dep_name,
        version,
        now_s as f64,
    )
}

fn post_outcome_row(
    day: &str,
    stage: String,
    key: String,
    text: String,
    posted: Result<Option<String>, String>,
) -> (Option<String>, ReportRow) {
    match posted {
        Ok(Some(row_id)) if !row_id.is_empty() => (
            Some(row_id.clone()),
            ReportRow {
                watch: Some("upgrades".into()),
                day: Some(day.to_owned()),
                stage,
                outcome: "updated".into(),
                posted: true,
                deduped: false,
                row: Some(row_id),
                key: Some(key),
                text: Some(text),
                why: None,
            },
        ),
        other => {
            let why = other
                .err()
                .unwrap_or_else(|| "the machine row returned no id; no cursor advanced".into());
            (
                None,
                ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day.to_owned()),
                    stage,
                    outcome: "post_failed".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: Some(key),
                    text: Some(text),
                    why: Some(why),
                },
            )
        }
    }
}

fn rules_recheck_lines(
    dep_name: &str,
    version: &str,
    rules: &[fleetd_store::store_verbs::ProgramVersionRule],
) -> String {
    if rules.is_empty() {
        return String::new();
    }
    const LIMIT: usize = 12;
    let shown = rules.len().min(LIMIT);
    let rest = rules.len().saturating_sub(shown);
    let mut out = format!(
        "\nRules to re-check ({} seen on older {dep_name}{}):",
        rules.len(),
        if rest > 0 { format!(", {rest} more not shown") } else { String::new() }
    );
    for r in &rules[..shown] {
        out.push_str(&format!(
            "\n- {} (seen on {}) — re-check on {version} and run `fleet store revise {} --seen-on {dep_name}@{version}`",
            r.id, r.seen_version, r.id
        ));
    }
    out
}

/// The one row a new version files. A row with a reading names the standing and the new version, the channel, the
/// changelog entries that touch us (at most 12, the count of the rest), the trial's result and what happens next.
fn release_text(
    owner: &str,
    dep: &DependencySpec,
    version: &str,
    note: Option<&crate::changes::ReleaseNote>,
    stale_rules: &[fleetd_store::store_verbs::ProgramVersionRule],
) -> String {
    let rules_block = rules_recheck_lines(&dep.name, version, stale_rules);
    let Some(note) = note else {
        return format!(
            "@{owner} UPGRADE {} {version} (cause: upgrade/{}/{version}). Follow fleet-maintenance Upgrades — read: {} | rehearsal: {} | act: {} | check: {} | way back: {}.{}",
            dep.name, dep.name, dep.what_to_read, dep.rehearsal, dep.act, dep.check, dep.way_back, rules_block
        );
    };
    let channel = note.channel.as_deref().map(|c| format!("channel {c}; ")).unwrap_or_default();
    let mut text = format!("@{owner} UPGRADE {} {} → {} ({channel}cause: upgrade/{}/{version}).", dep.name, note.from, note.to, dep.name);
    match note.reading.status.as_str() {
        "read" => {
            let (shown, rest) = crate::changes::shown(&note.reading.entries, 12);
            if shown.is_empty() {
                text.push_str("\nChangelog: read — no entry holds a touch word.");
            } else {
                text.push_str(&format!(
                    "\nChangelog: {} entr{} touch the watch words{}:",
                    note.reading.entries.len(),
                    if note.reading.entries.len() == 1 { "y" } else { "ies" },
                    if rest > 0 { format!(", {rest} more not shown") } else { String::new() }
                ));
                for entry in shown {
                    let words = if entry.words.is_empty() { String::new() } else { format!(" [{}]", entry.words.join(", ")) };
                    let said = crate::changes::inert(&entry.text.chars().take(240).collect::<String>());
                    text.push_str(&format!("\n- {}{words}: {said}", entry.version));
                }
            }
        }
        _ => {
            text.push_str(&format!("\nChangelog: not read — {}.", crate::changes::inert(note.reading.why.as_deref().unwrap_or("no reason given"))));
        }
    }
    let trial = match note.trial.as_ref() {
        Some(t) if t.result == "pass" => format!("passed: {}", crate::changes::inert(&t.why)),
        Some(t) if t.result == "fail" => format!("failed: {}", crate::changes::inert(&t.why)),
        Some(t) => format!("not tried: {}", crate::changes::inert(&t.why)),
        None => "not tried: the row names no trial".to_owned(),
    };
    text.push_str(&format!("\nTrial: {trial}."));
    if !note.next.is_empty() {
        text.push_str(&format!("\nNext: {}.", crate::changes::inert(&note.next)));
    }
    text.push_str(&format!(
        " Follow fleet-maintenance Upgrades — read: {} | rehearsal: {} | act: {} | check: {} | way back: {}.",
        dep.what_to_read, dep.rehearsal, dep.act, dep.check, dep.way_back
    ));
    text.push_str(&rules_block);
    text
}

/// Whether this release's row stands filed, and the trial result that files it once more: it differs from the one the
/// filed row said. -> (stands, the new result when this is that second filing).
fn filed_as(prior: Option<&Value>, version: &str, note: Option<&crate::changes::ReleaseNote>) -> (bool, Option<String>) {
    let Some(prior) = prior.filter(|p| p["version"].as_str() == Some(version)) else { return (false, None) };
    let now = note.and_then(|n| n.trial.as_ref()).map(|t| t.result.as_str());
    match (prior["trial"].as_str(), now) {
        (Some(was), Some(now)) if was != now && prior["again"] != true => (false, Some(now.to_owned())),
        _ => (true, None),
    }
}

/// Ask for every row's newest release and give each installed program to the engine. -> the releases left to a person,
/// and a line for each swap, failure and source that did not answer. A program that is not installed is asked nothing about.
#[allow(clippy::too_many_arguments)]
fn engine_pass<'d>(
    global: &Path,
    settings: &Settings,
    deps: &'d [DependencySpec],
    look_only: bool,
    now_s: i64,
    ask: crate::upgrade_engine::Get<'_>,
    download: crate::upgrade_engine::Download<'_>,
    poster: crate::upgrade_engine::Post<'_>,
) -> (Vec<Left<'d>>, Vec<ReportRow>) {
    use crate::upgrade_engine::{find, newer, End, Engine};
    let (mut left, mut rows) = (Vec::new(), Vec::new());
    let named = deps.iter().any(|d| d.command.is_some());
    let mut engine = if named && !look_only {
        match Engine::open(global, settings, ask, download, now_s) {
            Ok(engine) => Some(engine),
            Err(why) => {
                rows.push(row_of("upgrades", now_s, "unknown", format!("no program was looked at: {why}")));
                return (left, rows);
            }
        }
    } else {
        None
    };
    let mut order: Vec<&DependencySpec> = deps.iter().collect();
    if let Some(engine) = &engine {
        order.sort_by_key(|d| (d.mode == "auto").then(|| engine.last_tried(&d.name)));
    }
    // Every program that is due goes in, one after the other, until one fails or the timer's own time would run out in the
    // middle of the next.
    let mut hold: Option<&str> = None;
    let begun = std::time::Instant::now();
    let room_s = settings.int("upstream_watch.timeout_s") - settings.int(crate::upgrade_engine::DOWNLOAD_S_KEY) - 180;
    let room_s = room_s.max(1);
    for dep in order {
        if let Some(end) = engine.as_mut().and_then(|e| e.mend(dep)) {
            engine.as_mut().and_then(|e| e.say_failures(dep, Some(&end), poster));
            if matches!(end, End::Failed { .. }) {
                hold = Some("recovery of a previous swap reported a failure");
                rows.push(row_of(&dep.name, now_s, "failed", format!("{}: recovery: {end:?}", dep.name)));
                continue;
            }
            rows.push(row_of(&dep.name, now_s, "updated", format!("{}: recovery: {end:?}", dep.name)));
        }
        let found = dep.command.as_ref().and_then(|_| find(dep, settings));
        if dep.command.is_some() && found.is_none() {
            continue;
        }
        let newest = match observed_release(global, settings, dep, &ask) {
            Ok(Some(newest)) => newest,
            Ok(None) => continue,
            Err(why) => {
                if let Some(engine) = engine.as_mut() {
                    engine.unread(dep, Some(&why));
                    rows.push(row_of(&dep.name, now_s, "unknown", format!("the newest release of {} is UNKNOWN: {why}", dep.name)));
                }
                continue;
            }
        };
        let Some(found) = found else {
            left.push((dep, newest, None));
            continue;
        };
        let Some(engine) = engine.as_mut() else {
            if found.have.as_ref().map_or(true, |have| newer(&newest, &have.version)) {
                left.push((dep, newest, None));
            }
            continue;
        };
        engine.unread(dep, None);
        // A row with `changes` reads its changelog and tries its candidate aside before the engine decides; the
        // reading is what the install gate stands on. The trial is the heavy half, so it waits while the pass is out of time.
        let mut note = match found.have.as_ref().ok().filter(|have| newer(&newest, &have.version)) {
            Some(have) => engine.note_release(dep, &have.version, &newest, begun.elapsed().as_secs() as i64 <= room_s),
            None => None,
        };
        if begun.elapsed().as_secs() as i64 > room_s {
            hold.get_or_insert("this pass is out of time");
        }
        let end = engine.look(dep, &found, &newest, None, hold);
        engine.say_failures(dep, Some(&end), poster);
        match end {
            End::Tell(why) => {
                if let Some(note) = note.as_mut() {
                    note.next = if dep.mode == "tell" {
                        format!("a person installs it: fleet upgrades run {} {}", dep.name, newest)
                    } else {
                        format!("a person decides: {why}")
                    };
                }
                left.push((dep, newest, note));
            }
            // A release the engine only waits on is still a new version: its one row says what it waits for.
            End::Rest(why) => {
                if let Some(note) = note.as_mut() {
                    note.next = format!("fleet installs it itself at a later pass: {why}");
                }
                if note.is_some() {
                    left.push((dep, newest, note));
                }
            }
            End::Swapped { from, to, how } => {
                rows.push(row_of(&dep.name, now_s, "updated", format!("{}: {from} to {to}, installed, {how}", dep.name)));
            }
            End::Failed { version, why } => {
                hold = Some("the one before it failed");
                rows.push(row_of(&dep.name, now_s, "put_back", format!("{} {version}: {why}", dep.name)));
            }
        }
    }
    (left, rows)
}

/// Run the dependency-release pass across `upgrades.dependencies` (decoupled from `seats.do_not_track`)
/// with an injectable bounded HTTP fetcher for `release_source` probes.
/// Posts one deterministic keyed row per newly observed release and persists the filed cursor atomically.
/// Performs zero filesystem writes (no state dir or lock file) when no new release or overdue daemon is present.
///
/// A row on `auto` goes to the engine first (upgrade_engine.rs); only what the engine leaves to a person is filed.
pub fn run_dependencies_pass<F, P>(
    fleet_global: &Path,
    dry_run: bool,
    now_s: i64,
    http_get: F,
    poster: P,
) -> Vec<ReportRow>
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
    P: Fn(&str, &str) -> Result<Option<String>, String>,
{
    run_pass(fleet_global, dry_run, now_s, http_get, &crate::upgrade_engine::curl_download, poster)
}

/// [`run_dependencies_pass`] with an injectable download.
pub fn run_pass<F, P>(
    fleet_global: &Path,
    dry_run: bool,
    now_s: i64,
    http_get: F,
    download: crate::upgrade_engine::Download<'_>,
    poster: P,
) -> Vec<ReportRow>
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
    P: Fn(&str, &str) -> Result<Option<String>, String>,
{
    let day = day_at(now_s);
    let settings = Settings::load(fleet_global);
    let deps: Vec<DependencySpec> = dependencies(&settings).into_iter().filter(|d| d.mode != "off").collect();
    let lead_seat = lead_seat(fleet_global, &settings);
    let lag_days = settings.int(LAG_DAYS_KEY).max(0) as u64;

    if !fleetd_infra::parts::watch_releases(Some(&settings.text(fleetd_infra::parts::RELEASE))) {
        return vec![ReportRow {
            watch: Some("upgrades".into()),
            day: Some(day),
            stage: "dependencies".into(),
            outcome: "verified_idle".into(),
            posted: false,
            deduped: false,
            row: None,
            key: None,
            text: None,
            why: Some("release.watch is none: no release is asked for".into()),
        }];
    }

    if deps.is_empty() {
        return vec![ReportRow {
            watch: Some("upgrades".into()),
            day: Some(day),
            stage: "dependencies".into(),
            outcome: "verified_idle".into(),
            posted: false,
            deduped: false,
            row: None,
            key: None,
            text: None,
            why: Some("upgrades.dependencies is empty".into()),
        }];
    }

    let state_path = state_path_under(fleet_global);
    // A release page is asked only where there is somebody to tell: a lead is named, or an agent has been added. A new
    // install has neither, and calls no outside address; local files are still read.
    let told = !lead_seat.trim().is_empty() || has_agent(fleet_global);
    let ask = |url: &str, timeout_s: i64, max_bytes: usize| {
        if told { http_get(url, timeout_s, max_bytes) } else { Err("no agent to tell".into()) }
    };
    let (observed, mut rows) = engine_pass(fleet_global, &settings, &deps, dry_run || !told, now_s, &ask, download, &poster);

    // Read existing state read-only first so an idle pass (no new releases) creates no state dir or lock file.
    let pre_state = match load_state(&state_path) {
        Ok(s) => s,
        Err(why) => {
            return vec![ReportRow {
                watch: Some("upgrades".into()),
                day: Some(day),
                stage: "dependencies".into(),
                outcome: "failed".into(),
                posted: false,
                deduped: false,
                row: None,
                key: None,
                text: None,
                why: Some(why),
            }];
        }
    };
    let pre_filed = pre_state
        .get("filed_releases")
        .and_then(Value::as_object);
    let pre_rule_rechecks = pre_state
        .get("filed_rule_rechecks")
        .and_then(Value::as_object);
    let installed_rule_checks: Vec<(&DependencySpec, String, Vec<fleetd_store::store_verbs::ProgramVersionRule>)> = deps
        .iter()
        .filter_map(|dep| {
            dep.command.as_ref()?;
            let found = crate::upgrade_engine::find(dep, &settings)?;
            let have = found.have.ok()?.version;
            if observed.iter().any(|(d, v, _)| d.name == dep.name && v == &have) {
                return None;
            }
            let stale = stale_rules_for_dep(fleet_global, &dep.name, &have, now_s);
            (!stale.is_empty()).then_some((dep, have, stale))
        })
        .collect();
    let needs_post = observed.iter().any(|(dep, version, note)| !filed_as(pre_filed.and_then(|m| m.get(&dep.name)), version, note.as_ref()).0)
        || installed_rule_checks.iter().any(|(dep, have, _)| {
            pre_rule_rechecks
                .and_then(|m| m.get(&dep.name))
                .and_then(|v| v.get("version"))
                .and_then(Value::as_str)
                != Some(have.as_str())
        });

    if (!observed.is_empty() || !installed_rule_checks.is_empty()) && (dry_run || !needs_post) {
        let mut filed_releases = pre_filed.cloned().unwrap_or_default();
        for (dep, version, note) in &observed {
            let (stands, again) = filed_as(filed_releases.get(&dep.name), version, note.as_ref());
            let mut key = format!("upgrades:release:{}:{version}", dep.name);
            if let Some(result) = &again {
                key = format!("{key}:trial-{result}");
            }
            let tried = note.as_ref().and_then(|n| n.trial.as_ref()).map(|t| t.result.clone());
            if stands {
                let prior_row = filed_releases
                    .get(&dep.name)
                    .and_then(|m| m.get("row").and_then(Value::as_str))
                    .map(str::to_owned);
                rows.push(ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day.clone()),
                    stage: dep.name.clone(),
                    outcome: "verified_idle".into(),
                    posted: false,
                    deduped: true,
                    row: prior_row,
                    key: Some(key),
                    text: None,
                    why: Some(format!("{} {version} already filed", dep.name)),
                });
                continue;
            }
            let owner = resolve_owner(&dep.owner, &lead_seat);
            let stale_rules = stale_rules_for_dep(fleet_global, &dep.name, version, now_s);
            let text = release_text(&owner, dep, version, note.as_ref(), &stale_rules);
            filed_releases.insert(dep.name.clone(), json!({"version": version, "trial": tried}));
            rows.push(ReportRow {
                watch: Some("upgrades".into()),
                day: Some(day.clone()),
                stage: dep.name.clone(),
                outcome: "updated".into(),
                posted: false,
                deduped: false,
                row: None,
                key: Some(key),
                text: Some(text),
                why: Some("dry run: no row or state written".into()),
            });
        }
        for (dep, have, stale) in &installed_rule_checks {
            let key = format!("upgrades:rule-recheck:{}:{have}", dep.name);
            let already = pre_rule_rechecks
                .and_then(|m| m.get(&dep.name))
                .and_then(|v| v.get("version"))
                .and_then(Value::as_str)
                == Some(have.as_str());
            if already {
                continue;
            }
            let owner = resolve_owner(&dep.owner, &lead_seat);
            let text = format!(
                "@{owner} RULE-RECHECK {} {have} (cause: upgrade/{}/{have}).{}",
                dep.name,
                dep.name,
                rules_recheck_lines(&dep.name, have, stale)
            );
            rows.push(ReportRow {
                watch: Some("upgrades".into()),
                day: Some(day.clone()),
                stage: format!("{}:rules", dep.name),
                outcome: "updated".into(),
                posted: false,
                deduped: false,
                row: None,
                key: Some(key),
                text: Some(text),
                why: Some("dry run: no row or state written".into()),
            });
        }
    } else if !observed.is_empty() || !installed_rule_checks.is_empty() {
        let lock_path = PathBuf::from(format!("{}.lock", state_path.display()));
        if let Some(parent) = lock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _guard = match LockGuard::try_exclusive(&lock_path) {
            Ok(g) => g,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return vec![ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day),
                    stage: "dependencies".into(),
                    outcome: "busy".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: None,
                    text: None,
                    why: Some("upgrades lock is held by another pass".into()),
                }];
            }
            Err(e) => {
                return vec![ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day),
                    stage: "dependencies".into(),
                    outcome: "failed".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: None,
                    text: None,
                    why: Some(format!("upgrades lock failed ({e})")),
                }];
            }
        };

        let mut state = match load_state(&state_path) {
            Ok(s) => s,
            Err(why) => {
                return vec![ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day),
                    stage: "dependencies".into(),
                    outcome: "failed".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: None,
                    text: None,
                    why: Some(why),
                }];
            }
        };

        let mut filed_releases = state
            .get("filed_releases")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut filed_rule_rechecks = state
            .get("filed_rule_rechecks")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut changed = false;

        for (dep, version, note) in &observed {
            let (stands, again) = filed_as(filed_releases.get(&dep.name), version, note.as_ref());
            let mut key = format!("upgrades:release:{}:{version}", dep.name);
            if let Some(result) = &again {
                key = format!("{key}:trial-{result}");
            }
            let tried = note.as_ref().and_then(|n| n.trial.as_ref()).map(|t| t.result.clone());
            if stands {
                let prior_row = filed_releases
                    .get(&dep.name)
                    .and_then(|m| m.get("row").and_then(Value::as_str))
                    .map(str::to_owned);
                rows.push(ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day.clone()),
                    stage: dep.name.clone(),
                    outcome: "verified_idle".into(),
                    posted: false,
                    deduped: true,
                    row: prior_row,
                    key: Some(key),
                    text: None,
                    why: Some(format!("{} {version} already filed", dep.name)),
                });
                continue;
            }
            let owner = resolve_owner(&dep.owner, &lead_seat);
            let stale_rules = stale_rules_for_dep(fleet_global, &dep.name, version, now_s);
            let text = release_text(&owner, dep, version, note.as_ref(), &stale_rules);
            let posted = poster(&text, &key);
            let (row_id, report) = post_outcome_row(&day, dep.name.clone(), key.clone(), text, posted);
            if let Some(row_id) = row_id {
                filed_releases.insert(
                    dep.name.clone(),
                    json!({"version": version, "row": row_id, "owner": owner, "at": now_s, "key": key, "trial": tried, "again": again.is_some()}),
                );
                changed = true;
            }
            rows.push(report);
        }

        for (dep, have, stale) in &installed_rule_checks {
            let key = format!("upgrades:rule-recheck:{}:{have}", dep.name);
            let already = filed_rule_rechecks
                .get(&dep.name)
                .and_then(|v| v.get("version"))
                .and_then(Value::as_str)
                == Some(have.as_str());
            if already {
                continue;
            }
            let owner = resolve_owner(&dep.owner, &lead_seat);
            let text = format!(
                "@{owner} RULE-RECHECK {} {have} (cause: upgrade/{}/{have}).{}",
                dep.name,
                dep.name,
                rules_recheck_lines(&dep.name, have, stale)
            );
            let posted = poster(&text, &key);
            let (row_id, report) = post_outcome_row(&day, format!("{}:rules", dep.name), key.clone(), text, posted);
            if let Some(row_id) = row_id {
                filed_rule_rechecks.insert(
                    dep.name.clone(),
                    json!({"version": have, "row": row_id, "owner": owner, "at": now_s, "key": key}),
                );
                changed = true;
            }
            rows.push(report);
        }

        if changed {
            state.insert("schema".into(), json!(1));
            state.insert("filed_releases".into(), Value::Object(filed_releases));
            state.insert("filed_rule_rechecks".into(), Value::Object(filed_rule_rechecks));
            if let Err(e) = save_state(&state_path, &state) {
                rows.push(ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day.clone()),
                    stage: "dependencies".into(),
                    outcome: "state_failed".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: None,
                    text: None,
                    why: Some(e),
                });
            }
        }
    }

    // Check registered seats under `<fleet_global>/fleetd-front/{seats,harness-sessions}` (and legacy `<fleet_global>/seats`)
    // for seats stuck on an old Orca daemon past `seats.version_lag_days`, taking the lock only when overdue seats exist.
    if !dry_run {
        let seat_pids = read_seat_pids_under(fleet_global);
        if !seat_pids.is_empty() {
            let orca_owner = deps
                .iter()
                .find(|d| d.name == "orca")
                .map(|d| resolve_owner(&d.owner, &lead_seat))
                .unwrap_or_else(|| resolve_owner("lead", &lead_seat));
            let tag_raw = settings.text(ORCA_TAG_KEY);
            let tag_path = (!tag_raw.trim().is_empty()).then(|| expand_path(tag_raw.trim(), None));
            let runtime_raw = settings.text(fleetd_seats::versionlag::RUNTIME_KEY);
            let runtime_path = (!runtime_raw.trim().is_empty()).then(|| expand_path(runtime_raw.trim(), None));
            let proc_root = Path::new("/proc");
            let uid = {
                use std::os::unix::fs::MetadataExt as _;
                fs::metadata(proc_root.join("self")).ok().map(|m| m.uid())
            };
            let look = fleetd_seats::versionlag::OrcaLook {
                proc_root,
                uid,
                runtime_file: runtime_path.as_deref(),
                release_tag_file: tag_path.as_deref(),
            };
            let report = fleetd_seats::versionlag::read_old_daemon_seats(&look, &seat_pids, now_s as f64, lag_days);
            let overdue_count = report.get("overdue_count").and_then(Value::as_u64).unwrap_or(0);
            if overdue_count > 0 {
                let mut post_mut = |t: &str, k: &str| poster(t, k);
                if notify_overdue_old_daemons(fleet_global, &report, &orca_owner, now_s, &mut post_mut)
                    .is_ok_and(|summary| summary.filed > 0)
                {
                    rows.push(ReportRow {
                        watch: Some("upgrades".into()),
                        day: Some(day.clone()),
                        stage: "orca-old-daemon".into(),
                        outcome: "updated".into(),
                        posted: true,
                        deduped: false,
                        row: None,
                        key: None,
                        text: report.get("line").and_then(Value::as_str).map(str::to_owned),
                        why: None,
                    });
                }
            }
        }
    }

    if rows.is_empty() {
        rows.push(ReportRow {
            watch: Some("upgrades".into()),
            day: Some(day),
            stage: "dependencies".into(),
            outcome: "verified_idle".into(),
            posted: false,
            deduped: false,
            row: None,
            key: None,
            text: None,
            why: Some("no new dependency releases observed".into()),
        });
    }
    rows
}

/// Emit one deduplicated row to the upgrades owner for every seat still running on an old Orca daemon
/// past the configured overdue threshold (`seats.version_lag_days`, default 1 day).
pub fn notify_overdue_old_daemons<P>(
    fleet_global: &Path,
    report: &Value,
    owner: &str,
    now_s: i64,
    poster: &mut P,
) -> Result<NotifySummary, String>
where
    P: FnMut(&str, &str) -> Result<Option<String>, String>,
{
    let state_path = state_path_under(fleet_global);
    let lock_path = PathBuf::from(format!("{}.lock", state_path.display()));
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create upgrades state dir ({e})"))?;
    }
    let _guard = LockGuard::try_exclusive(&lock_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            "upgrades state lock is held by another pass".to_owned()
        } else {
            format!("lock upgrades state ({e})")
        }
    })?;

    let mut state = load_state(&state_path)?;
    let mut filed = state
        .get("filed_old_daemons")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut summary = NotifySummary::default();
    let mut changed = false;

    for row in report.get("seats").and_then(Value::as_array).into_iter().flatten() {
        if row.get("overdue").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let seat = row.get("seat").and_then(Value::as_str).unwrap_or("unknown");
        let dpid = row
            .get("daemon_pid")
            .and_then(Value::as_u64)
            .or_else(|| row.get("host_pid").and_then(Value::as_u64))
            .unwrap_or(0);
        let dver = row.get("daemon_version").and_then(Value::as_str).unwrap_or("unknown");
        let dexe = row
            .get("daemon_exe")
            .and_then(Value::as_str)
            .or_else(|| row.get("host_exe").and_then(Value::as_str))
            .unwrap_or("unknown");
        let since_iso = row.get("since_iso").and_then(Value::as_str).unwrap_or("unknown");
        let hours = row.get("age_s").and_then(Value::as_f64).unwrap_or(0.0) / 3600.0;
        let key = format!("upgrades:old-daemon:{seat}:{dpid}");

        if filed.contains_key(&key) {
            summary.deduped += 1;
            continue;
        }

        let target = if owner.trim().is_empty() { "lead" } else { owner.trim() };
        let text = format!(
            "@{target} OLD ORCA DAEMON OVERDUE (cause: upgrade/orca-old-daemon/{seat}/{dpid}): seat {seat} still runs on daemon {dver} (pid {dpid}, {dexe}) since {since_iso} ({hours:.1}h ago). Finish Half B of fleet-maintenance Upgrades by rolling {seat} at a quiet pause onto the current daemon."
        );
        let row_id = poster(&text, &key)?
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "the machine row returned no id; no cursor advanced".to_owned())?;
        filed.insert(
            key,
            json!({"seat": seat, "daemon_pid": dpid, "daemon_version": dver, "since_iso": since_iso, "row": row_id, "at": now_s}),
        );
        summary.filed += 1;
        changed = true;
    }

    if changed {
        state.insert("schema".into(), json!(1));
        state.insert("filed_old_daemons".into(), Value::Object(filed));
        save_state(&state_path, &state)?;
    }

    Ok(summary)
}

/// Discover live `(seat, pid)` pairs under `<fleet_global>`, preferring `<fleet_global>/fleetd-front/seats`
/// (`session_pid` or `pid`), then `<fleet_global>/fleetd-front/harness-sessions`, then legacy `<fleet_global>/seats`,
/// verifying PID liveness against `/proc`.
pub fn read_seat_pids_under(fleet_global: &Path) -> Vec<(String, u32)> {
    read_seat_pids_under_proc(fleet_global, Path::new("/proc"))
}

/// Discover live `(seat, pid)` pairs under `<fleet_global>` against `proc_root` (`/proc` in production,
/// or a synthetic procfs root in tests). Dead or PID-reused entries are skipped; among multiple live
/// `harness-sessions/*.json` entries for one seat, the highest `at` timestamp wins (tie-broken by highest PID).
pub fn read_seat_pids_under_proc(fleet_global: &Path, proc_root: &Path) -> Vec<(String, u32)> {
    let mut by_seat: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    let front = fleet_global.join("fleetd-front");
    for (seat, pid) in read_seat_pids(&front.join("seats")) {
        if proc_root.join(pid.to_string()).is_dir() {
            by_seat.entry(seat).or_insert(pid);
        }
    }
    for (seat, pid) in fleetd_seats::versionlag::harness_session_pids(proc_root, &front.join("harness-sessions")) {
        by_seat.entry(seat).or_insert(pid);
    }
    by_seat.into_iter().collect()
}

fn read_seat_pids(seats_dir: &Path) -> Vec<(String, u32)> {
    let Ok(entries) = fs::read_dir(seats_dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let file = entry.file_name();
        let Some(stem) = file.to_str().and_then(fleetd_infra::seat_name::record_of) else { continue };
        let Ok((bytes, _)) = read_no_follow(&path, 256 * 1024, false) else { continue };
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else { continue };
        let seat = map.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(stem).to_owned();
        let pid = map
            .get("session_pid")
            .and_then(Value::as_u64)
            .or_else(|| map.get("pid").and_then(Value::as_u64))
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p > 0);
        if let Some(pid) = pid {
            out.push((seat, pid));
        }
    }
    out
}

#[cfg(test)]
mod live_register_tests {
    use super::*;

    #[test]
    fn an_npm_source_names_its_package_and_channel() {
        assert_eq!(split_npm("@anthropic-ai/claude-code@stable"), ("@anthropic-ai/claude-code", Some("stable")));
        assert_eq!(split_npm("@anthropic-ai/claude-code"), ("@anthropic-ai/claude-code", None));
        assert_eq!(split_npm("tool"), ("tool", None));
        assert_eq!(npm_channel("npm:@anthropic-ai/claude-code@stable"), Some("stable".to_owned()));
        assert_eq!(npm_channel("npm:tool"), Some("latest".to_owned()));
        assert_eq!(npm_channel("github:a/b"), None);
        assert_eq!(npm_channel("npm:not a pkg!"), None);
    }

    #[test]
    fn an_npm_channel_probe_asks_the_registry_for_the_tag_not_latest() {
        let asked = std::cell::RefCell::new(Vec::new());
        let get = |url: &str, _: i64, _: usize| {
            asked.borrow_mut().push(url.to_owned());
            Ok(if url.ends_with("/stable") { r#"{"version":"2.1.352"}"#.to_owned() } else { r#"{"version":"9.9.9"}"#.to_owned() })
        };
        assert_eq!(probe_release_source("npm:@scope/pkg@stable", 5, 4096, &get), Ok("2.1.352".to_owned()));
        assert_eq!(asked.borrow().as_slice(), ["https://registry.npmjs.org/@scope%2fpkg/stable"]);
        assert_eq!(probe_release_source("npm:tool", 5, 4096, &get), Ok("9.9.9".to_owned()));
        assert_eq!(asked.borrow()[1], "https://registry.npmjs.org/tool/latest");
        assert!(probe_release_source("npm:bad tag!", 5, 4096, &get).is_err());
    }

    #[test]
    fn a_seat_pid_comes_from_the_live_register_and_no_frozen_record() {
        let global = std::env::temp_dir().join(format!("frozen-records-upgrades-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let (live, old) = (global.join("fleetd-front/seats"), global.join("seats"));
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        let proc_root = global.join("proc");
        for pid in ["11", "22"] { std::fs::create_dir_all(proc_root.join(pid)).unwrap(); }
        std::fs::write(live.join("livealone.json"), r#"{"seat":"livealone","pid":11}"#).unwrap();
        std::fs::write(old.join("frozenalone.json"), r#"{"seat":"frozenalone","pid":22,"session":"other"}"#).unwrap();
        assert_eq!(read_seat_pids_under_proc(&global, &proc_root), [("livealone".to_owned(), 11)]);
        let _ = std::fs::remove_dir_all(&global);
    }
}
