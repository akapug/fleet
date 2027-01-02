
pub(crate) mod account;
pub(crate) mod room;
pub(crate) mod votes;
pub(crate) mod rules;

use crate::verbs::asks_help;
use fleetd_console::said::Led;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_store::registry_read::{authored_entry, merge};
use fleetd_infra::duty::Refusal;
use fleetd_infra::time::now_epoch as now;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: fleet projects [--all] | list | add | account | state | say | credhome | forget | restore | forgotten | repoint | remove-clone | onboard\n  fleet projects [--all] [--json]        the activity board, newest landing first: light, last land, agents, folder; --json: the document `fleet projects list --json` answers\n  fleet projects list [WORD] [--all]      the projects worked on: their name and folder, then one line for the rest; WORD keeps the names holding it\n  fleet projects add PATH [--name NAME] [--reason TEXT] [--apply]       register one owned Git checkout, and find, try and set what `fleet land enter` asks of a change there\n  fleet projects account NAME [--sign-in | --api-key] [--apply]    give a project its own Claude account: its agents run on the account that somebody of the project signs in on, or on the API key you paste, and never on the one this Fleet is signed in on\n  fleet projects state [NAME (green|yellow|orange|red|clear) --reason TEXT [--apply]]   the authored light\n  fleet projects say [NAME] [--json] | NAME SENTENCE [--stuck]          how a project is, one plain sentence of at most 25 words by its lead, read to the owner; --stuck: something is in its way\n  fleet projects credhome                 every merged project and the folder of its own Claude account (*), else -\n  fleet projects forget NAME [--keep-log] [--apply] | restore NAME [--apply] | forgotten             registry membership\n  fleet projects repoint NAME --from PATH (--to PATH | --undo) [--apply]               a folder someone else moved\n  fleet projects remove-clone PATH [--apply [--losing CODE]]                                    delete a second copy of a repository whose commits its remote holds now; the preview names all else it would lose\n  fleet projects onboard NAME [--apply]  the first fab test of a registered project asks this: a member of its team adds it at the build machines\n  fleet projects rename OLD NEW --at-fab [--apply]                      a renamed project's new name at the build machines, asked with your own fab login\nLeaving off --apply is always a preview.";

/// The two registry layers `fleet projects list` reads.
struct Layers {
    projection: PathBuf,
    authored: PathBuf,
}

impl Layers {
    /// The roots a refusal names: the authored layer sits in the fab home the composition chose, the projection in the
    /// fleet home's, so a missing file says which home was read.
    fn named(&self) -> String {
        format!(" (authored {}, projection {})", self.authored.display(), self.projection.display())
    }
}

const SUBVERBS: [&str; 16] = [
    "account", "state", "say", "residency", "credhome", "add", "forget", "restore", "forgotten", "repoint", "remove-clone", "publish", "gate", "list", "move", "onboard",
];

/// `cli.run`'s data for `words` (`projects ...`): the router hands duty 1 every word of the noun, and this answers the
/// built subverbs; known-unbuilt subverbs return `not_implemented`, and unknown subverbs refuse at rc 2 with `did you mean`.
/// `stdin` is read by `account` alone, which takes an API key there.
#[allow(clippy::too_many_arguments)]
pub(crate) fn answer(state_root: &Path, global: &Path, words: &[String], cwd: Option<&str>, by: &str, caller: Option<&Value>, stdin: Option<&str>) -> Result<Value, Refusal> {
    let (projection, authored) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let layers = Layers { projection, authored };
    let args = words.get(1..).unwrap_or_default();
    if asks_help(args) {
        return Ok(json!({"lines": layers.usage(global), "notes": [], "rc": 0}));
    }
    let board = |args: &[String]| board(&layers, state_root, global, args, now());
    let document = |args: &[String]| {
        let mut with = vec!["list".to_owned()];
        with.extend_from_slice(args);
        list(&layers, state_root, global, &with)
    };
    let board_with_json = args.iter().any(|a| a == "--json");
    let answered = match args.first().map(String::as_str) {
        None => Ok(board(args)),
        Some("--all") if board_with_json => Ok(document(args)),
        Some("--json") => Ok(document(args)),
        Some(word) if word.starts_with('-') => Ok(board(args)),
        Some("list") => Ok(list(&layers, state_root, global, args)),
        Some("add") => Ok(set_up(&layers, global, &args[1..], cwd).unwrap_or_else(|| add(&layers, global, &args[1..], cwd, caller).to_value())),
        Some("state") => Ok(state(&layers, global, &args[1..], by, caller)),
        Some("account") => Ok(account::account(&layers, state_root, global, &args[1..], caller, stdin)),
        Some("say") => Ok(say(&layers, state_root, global, &args[1..], by, caller)),
        Some("repoint") => Ok(repoint(&layers, global, args)),
        Some("remove-clone") => Ok(remove_clone(&layers, global, &args[1..], cwd, by)),
        Some("onboard") => Ok(onboard(state_root, global, &args[1..], caller)),
        Some("forget") => Ok(forget(&layers, global, args, by)),
        Some("restore") => Ok(membership_by_name("restore", &layers, global, args, fleetd_store::registry_write::restore)),
        Some("credhome") if args.len() == 1 => Ok(credhomes(&layers)),
        Some("forgotten") => Ok(forgotten(&layers, args)),
        Some("move" | "residency" | "credhome" | "publish" | "gate") => {
            let (verb, owner) = crate::words::Verbs::ledger().owner(words).unwrap_or_else(|| ("projects".to_owned(), 1));
            Err(crate::duty::unbuilt(&verb, owner))
        }
        Some(word) => {
            let hint = fleetd_infra::argv::suggest(word, &SUBVERBS);
            let note = format!(
                "fleet projects: unknown subverb {}{hint} (projects [--all]|list|add|account|state|say|credhome|forget|restore|forgotten|repoint|remove-clone|onboard)",
                crate::settings::py_str(word),
            );
            Ok(json!({"lines": [], "notes": [note], "rc": 2}))
        }
    };
    match answered {
        Err(mut refusal) => {
            if let (Some(today), Some(detail)) = (unbuilt_today(args.first().map(String::as_str).unwrap_or("")), refusal.detail.as_mut()) {
                if let Some(at) = detail.rfind("; nothing ran") {
                    detail.insert_str(at, &format!("; today: {today}"));
                }
            }
            Err(refusal)
        }
        other => other,
    }
}

fn unbuilt_today(word: &str) -> Option<&'static str> {
    match word {
        "move" => Some("move the directory and update its records with `fleet projects repoint`"),
        "publish" => Some("the fleet-registry-publish timer rebuilds the projection automatically"),
        "gate" => Some("no known successor in this release; legacy behavior remains unavailable"),
        "credhome" => Some("`fleet projects credhome` lists each project's binding; `fleet projects account NAME` sets one"),
        _ => None,
    }
}

fn onboard(state_root: &Path, global: &Path, args: &[String], caller: Option<&Value>) -> Value {
    let answer = |rc: i32, lines: &[String], notes: &[String]| json!({"lines": lines, "notes": notes, "rc": rc});
    let (name, apply) = match args {
        [name] if !name.starts_with('-') => (name.as_str(), false),
        [name, flag] if !name.starts_with('-') && flag == "--apply" => (name.as_str(), true),
        _ => return answer(2, &[], &["usage: fleet projects onboard NAME [--apply]".to_owned()]),
    };
    let text = |key: &str| caller.and_then(|c| c.get(key)).and_then(Value::as_str);
    let seat = text("name").unwrap_or("");
    // A key of the fleet's own project and repository is a seat's; every other was issued for one repository.
    let own = crate::identity_scope(state_root).ok().flatten();
    let teams = matches!((&own, text("project_id"), text("repo_id")), (Some((p, r)), Some(project), Some(repo)) if p == project && r == repo)
        && !fleetd_seats::guest::is_guest(global, seat);
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
    let who = fleetd_land::right::Caller { name: seat, own: None, teams };
    let done = fleetd_land::right::member_of(&who, name, global, &fab_home).and_then(|()| {
        let (box_root, prefix) = fleetd_housekeeping::member_rights::member_onboard_root(&fab_home, name).map_err(|why| format!(
            "{why}. Next: ask a fabd admin to verify the box's project mapping and enroll the project by hand if needed"
        ))?;
        if !apply {
            return Ok(format!("{seat} is on the team of {name}, so its first fab test may add it at the build machines; --apply asks for it now"));
        }
        let origin = fleetd_land::right::checkout_at(global, &fab_home, name).ok()
            .map(|root| trunk_git(&root, &["config", "--local", "--get", "remote.origin.url"], false)).filter(|ran| ran.ok()).map(|ran| ran.out.trim().to_owned());
        Ok(if fleetd_fab::fabd_node::onboard_member_project(&fleet_home, &box_root, name, seat, &prefix, origin.as_deref())? {
            format!("{name} is added at the build machines for its first test, asked by {seat}")
        } else {
            format!("{name} stands at the build machines already")
        })
    });
    match done {
        Ok(line) => answer(0, &[line], &[]),
        Err(why) => answer(1, &[], &[format!("fleet projects onboard: {why}")]),
    }
}

fn list(layers: &Layers, state_root: &Path, global: &Path, args: &[String]) -> Value {
    let rest = args.get(1..).unwrap_or_default();
    let known = |w: &str| matches!(w, "--json" | "--all");
    if let Some(flag) = rest.iter().find(|w| w.starts_with("--") && !known(w.as_str())) {
        return json!({"lines": [], "notes": [format!("{flag} is not served here")], "rc": 2, "not_moved": true});
    }
    let words: Vec<&str> = rest.iter().filter(|w| !w.starts_with('-')).map(String::as_str).collect();
    // A WORD is the filter (at most one); an unknown flag is the usage. A `--` word never reaches here: the check above
    // answers it as not served.
    if args.first().map(String::as_str) != Some("list") || words.len() > 1 || rest.iter().any(|w| w.starts_with('-') && !known(w.as_str())) {
        return json!({"lines": [], "notes": layers.usage(global), "rc": 2});
    }
    let as_json = rest.iter().any(|w| w == "--json");
    // The bare list is the one that decides what is worked on, so it is the one that reads the strict merge.
    if !as_json && words.is_empty() && !rest.iter().any(|w| w == "--all") {
        let (reg, auth) = match layers.merged() {
            Ok(read) => read,
            Err(why) => return json!({"lines": [], "notes": [format!("fleet projects list: the registry did not read ({why})")], "rc": 2}),
        };
        let rows = layers.worked_rows(&reg, &auth, state_root, global);
        let (worked, shelf): (Vec<_>, Vec<_>) = rows.iter().partition(|r| worked_on(r.2, r.3));
        let mut lines = listing(&worked.iter().map(|r| (r.0.clone(), r.1.clone())).collect::<Vec<_>>(), false);
        if !shelf.is_empty() {
            lines.push(format!("{} more on the shelf: `fleet projects list --all`", shelf.len()));
        }
        return json!({"lines": lines, "notes": [], "rc": 0});
    }
    match layers.rows() {
        Ok(rows) => {
            let rows: Vec<(String, String)> = match words.first().copied() {
                // A WORD keeps the names holding it, over every row.
                Some(word) => rows.into_iter().filter(|(name, _)| name.contains(word)).collect(),
                None => rows,
            };
            json!({"lines": listing(&rows, as_json), "notes": [], "rc": 0})
        }
        Err(why) => json!({"lines": [], "notes": [format!("fleet projects list: the registry did not read ({why})")], "rc": 2}),
    }
}

/// The one rule of what is worked on: a project the board shows is one not shelved and not retired. The board and the
/// plain list read this one rule, so the two never disagree about what is worked on.
fn worked_on(shelf: bool, retired: bool) -> bool {
    !(shelf || retired)
}

/// Whether a merged record sits on the shelf: its team names no lead, and no seat of this state root works on it.
fn shelved(teams: Option<&serde_json::Map<String, Value>>, policy: &fleetd_seats::team::Policy, named: &Option<BTreeSet<String>>, key: &str, path: &str) -> bool {
    fleetd_seats::team::shelved(
        teams.is_some_and(|doc| fleetd_seats::team::team_in(doc, key, path, policy).map_or(true, |t| t.and_then(|t| t.lead()).is_some())),
        key,
        named,
    )
}

fn board(layers: &Layers, state_root: &Path, global: &Path, args: &[String], now: f64) -> Value {
    let refuse = |rc: i32, note: String| json!({"lines": [], "notes": [note], "rc": rc});
    if let Some(junk) = args.iter().find(|a| a.as_str() != "--all" && a.as_str() != "--json") {
        let hint = fleetd_infra::argv::suggest(junk, &["--all"]);
        return refuse(2, format!("fleet projects: unknown arg {}{hint} (projects [--all])", crate::settings::py_str(junk)));
    }
    let (reg, auth) = match layers.merged() {
        Ok(read) => read,
        Err(why) => return refuse(1, format!("fleet projects: registry UNKNOWN: {why}{}", layers.named())),
    };
    let records = match reg.get("projects") {
        Some(PyJson::Object(records)) => records.as_slice(),
        _ => &[],
    };
    let teams = fleetd_store::settings::val::to_serde(&auth);
    let policy = match fleetd_seats::team::home_policy(global) {
        Ok(policy) => policy,
        Err(why) => return refuse(1, format!("fleet projects: team policy UNKNOWN: {why}")),
    };
    let counts = fleetd_seats::record::seat_project_counts_at(state_root, global);
    let named: Option<BTreeSet<String>> = counts.as_ref().map(|m| m.keys().cloned().collect());
    let lands = fleetd_console::newest_land_by_repo(state_root, global);
    let (mut projects, mut malformed) = (Vec::new(), 0usize);
    for (key, rec) in records {
        if !matches!(rec, PyJson::Object(_)) {
            malformed += 1;
            continue;
        }
        let text = |field: &str| rec.get(field).and_then(PyJson::as_str).filter(|s| !s.is_empty());
        let said = match authored_entry(&auth, key, text("path")) {
            Ok(entry) => entry.and_then(|e| e.get("state")).filter(|s| matches!(s, PyJson::Object(_))),
            Err(why) => return refuse(1, format!("fleet projects: registry UNKNOWN: {why}{}", layers.named())),
        };
        let authored = said.and_then(|s| s.get("colour")).and_then(PyJson::as_str).filter(|c| STATE_COLOURS.contains(c));
        let colour = authored.unwrap_or("-");
        let path = text("path").unwrap_or("").to_owned();
        let repo = Path::new(&path).file_name().and_then(|n| n.to_str()).unwrap_or("");
        projects.push(Row {
            name: text("name").unwrap_or(key).to_owned(),
            light: format!("{colour}{}", if authored.is_some() { "*" } else { "" }),
            last_land: lands.get(repo).or_else(|| lands.get(key.as_str())).copied(),
            agents: counts.as_ref().and_then(|m| m.get(key.as_str()).or_else(|| m.get(repo)).copied()).unwrap_or(0),
            shelf: shelved(teams.as_object(), &policy, &named, key, &path),
            path,
            retired: rec.get("retired").is_some_and(|r| !falsy(r)),
        });
    }
    if projects.is_empty() {
        if malformed > 0 {
            let s = if malformed == 1 { "" } else { "s" };
            return refuse(1, format!("fleet: {malformed} unreadable registry row{s} and no usable project — `fleet sync` rebuilds"));
        }
        return json!({"lines": ["fleet: no project is registered yet. Next: from the project's own folder, `fleet projects add \"$PWD\" --name NAME`"], "notes": [], "rc": 0});
    }
    let show_all = args.iter().any(|a| a == "--all");
    projects.sort_by(|a, b| {
        b.last_land.unwrap_or(i64::MIN).cmp(&a.last_land.unwrap_or(i64::MIN)).then_with(|| b.agents.cmp(&a.agents))
    });
    let shelf = projects.iter().filter(|p| p.shelf && !p.retired).count();
    let rows: Vec<[String; 5]> = projects
        .iter()
        .filter(|p| show_all || !(p.retired || p.shelf))
        .map(|p| {
            let who = match p.agents { 0 => "-".to_owned(), 1 => "1 agent".to_owned(), n => format!("{n} agents") };
            [p.name.clone(), p.light.clone(), land_age(p.last_land, now), who, p.path.clone()]
        })
        .collect();
    if rows.is_empty() {
        return json!({"lines": [format!("fleet: {shelf} shelf repos only — `fleet projects --all`")], "notes": [], "rc": 0});
    }
    let width: Vec<usize> = (0..4).map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0)).collect();
    let mut lines: Vec<String> = rows
        .iter()
        .map(|r| {
            let cols: Vec<String> = (0..4).map(|i| format!("{:<w$}", r[i], w = width[i])).collect();
            format!("{}  {}", cols.join("  "), r[4])
        })
        .collect();
    if rows.iter().any(|r| r[1].ends_with('*')) {
        lines.push("  (* an AUTHORED light — somebody decided it. A project's light outranks any \
                    credential flag: a green cred is capacity, never permission.)".to_owned());
    }
    if shelf > 0 && !show_all {
        lines.push(format!("  (+{shelf} shelf repos on disk with no lead and no agent — `fleet projects --all`)"));
    }
    json!({"lines": lines, "notes": [], "rc": 0})
}

const STATE_COLOURS: [&str; 4] = ["green", "yellow", "orange", "red"];

struct Row {
    name: String,
    light: String,
    last_land: Option<i64>,
    agents: usize,
    path: String,
    shelf: bool,
    retired: bool,
}

fn land_age(epoch: Option<i64>, now: f64) -> String {
    let Some(at) = epoch else { return "-".to_owned() };
    let s = ((now as i64) - at).max(0);
    if s < 60 { format!("{s}s") } else if s < 3600 { format!("{}m", s / 60) } else if s < 86400 { format!("{}h", s / 3600) } else { format!("{}d", s / 86400) }
}


fn listing(rows: &[(String, String)], as_json: bool) -> Vec<String> {
    if as_json {
        let doc = PyJson::Array(
            rows.iter()
                .map(|(name, path)| {
                    PyJson::Object(vec![("name".into(), PyJson::Str(name.clone())), ("path".into(), PyJson::Str(path.clone()))])
                })
                .collect(),
        );
        return vec![pyjson::dumps_indented(&doc, 1)];
    }
    let width = rows.iter().map(|(name, _)| name.chars().count()).max().unwrap_or(0).max(4);
    let mut lines: Vec<String> = rows.iter().map(|(name, path)| format!("{name:<width$}  {path}")).collect();
    lines.push(format!("{} projects; `fleet projects repoint NAME --from PATH --to PATH` previews a moved folder", rows.len()));
    lines
}

impl Layers {
    fn merged(&self) -> Result<(PyJson, PyJson), String> {
        let auth = layer_strict(&self.authored)?;
        let projection = layer_strict(&self.projection)?;
        Ok((merge(&projection, &auth).map_err(|e| format!("ValueError: {e}"))?, auth))
    }

    /// Every record of the merged layers [`Layers::merged`] read, sorted, each with whether it is on the shelf or
    /// retired: the plain list reads this, and the board reads the same records with its own lights.
    fn worked_rows(&self, reg: &PyJson, auth: &PyJson, state_root: &Path, global: &Path) -> Vec<(String, String, bool, bool)> {
        let teams = fleetd_store::settings::val::to_serde(auth).as_object().cloned();
        let policy = fleetd_seats::team::home_policy(global).ok();
        let named = fleetd_seats::record::seat_projects_at(state_root, global);
        let mut rows: Vec<(String, String, bool, bool)> = match reg.get("projects") {
            Some(PyJson::Object(projects)) => projects
                .iter()
                .map(|(key, rec)| {
                    let text = |field| rec.get(field).and_then(PyJson::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
                    let path = text("path").unwrap_or_default();
                    let shelved = policy.as_ref().is_some_and(|policy| shelved(teams.as_ref(), policy, &named, key, &path));
                    (text("name").unwrap_or_else(|| key.clone()), path, shelved, rec.get("retired").is_some_and(|r| !falsy(r)))
                })
                .collect(),
            _ => Vec::new(),
        };
        rows.sort();
        rows
    }

    /// Each merged record's name (its `name`, else its key) and folder (its `path`, else empty), sorted.
    fn rows(&self) -> Result<Vec<(String, String)>, String> {
        let merged = merge(&layer(&self.projection)?, &layer(&self.authored)?).map_err(|e| format!("ValueError: {e}"))?;
        let mut rows: Vec<(String, String)> = match merged.get("projects") {
            Some(PyJson::Object(projects)) => projects
                .iter()
                .map(|(key, rec)| {
                    let text = |field| rec.get(field).and_then(PyJson::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
                    (text("name").unwrap_or_else(|| key.clone()), text("path").unwrap_or_default())
                })
                .collect(),
            _ => Vec::new(),
        };
        rows.sort();
        Ok(rows)
    }

    fn usage(&self, _global: &Path) -> Vec<String> {
        USAGE.lines().map(str::to_owned).collect()
    }

}

fn layer(path: &Path) -> Result<PyJson, String> {
    let empty = || PyJson::Object(vec![("projects".into(), PyJson::Object(Vec::new()))]);
    let Some(bytes) = layer_bytes(path)? else { return Ok(empty()) };
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("UnicodeDecodeError: {e}"))?;
    let doc = pyjson::loads(text).ok_or_else(|| "JSONDecodeError: not one JSON document".to_string())?;
    Ok(if falsy(&doc) { empty() } else { doc })
}

fn layer_strict(path: &Path) -> Result<PyJson, String> {
    let Some(bytes) = layer_bytes(path)? else {
        return Ok(PyJson::Object(vec![("version".into(), PyJson::int(1)), ("projects".into(), PyJson::Object(Vec::new()))]));
    };
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    pyjson::loads_strict(text).ok_or_else(|| format!("{}: not one strict JSON document", path.display()))
}

/// `registry.DEFAULT_MAX_SOURCE_BYTES`: the most of one layer read.
const MAX_LAYER_BYTES: u64 = 4 << 20;

/// One layer's bytes, None when it is not there.
fn layer_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fleetd_infra::fs::shared_target(path).and_then(|p| fleetd_infra::fs::read_no_follow(&p, MAX_LAYER_BYTES, false)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(os_error(&e, path)),
        Ok((bytes, _)) => Ok(Some(bytes)),
    }
}

/// Python's truth of a JSON value.
fn falsy(doc: &PyJson) -> bool {
    match doc {
        PyJson::Null => true,
        PyJson::Bool(b) => !b,
        PyJson::Int(digits) => digits.trim_start_matches('-').bytes().all(|b| b == b'0'),
        PyJson::Float(f) => *f == 0.0,
        PyJson::Str(s) => s.is_empty(),
        PyJson::Array(items) => items.is_empty(),
        PyJson::Object(pairs) => pairs.is_empty(),
    }
}

/// An `OSError`'s words as Python prints them: `<Type>: [Errno N] <strerror>: '<path>'`.
fn os_error(e: &std::io::Error, path: &Path) -> String {
    let text = e.to_string();
    let strerror = text.split(" (os error").next().unwrap_or(&text);
    match e.raw_os_error() {
        Some(n) => format!("{}: [Errno {n}] {strerror}: {}", fleetd_infra::unit_census::io_class(e), crate::settings::py_str(&path.to_string_lossy())),
        None => format!("{}: {strerror}", fleetd_infra::unit_census::io_class(e)),
    }
}


// ---------------------------------------------------------------- the writes

fn lock_wait(_global: &Path) -> std::time::Duration {
    std::time::Duration::from_secs(10)
}

/// The token after `flag` (the guard already refused a flag with no value).
pub(crate) fn opt<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().position(|w| w == flag).and_then(|i| args.get(i + 1)).map(String::as_str)
}

/// `argv.guard_tail` as a `cli.run` answer: Some(the help or the refusal), None to proceed.
fn guarded(prog: &str, args: &[String], flags: &[&str], valued: &[&str], usage: &str) -> Option<fleetd_infra::duty::CliAnswer> {
    let (rc, said) = fleetd_infra::argv::guard_tail(prog, args, flags, valued, usage)?;
    Some(if rc == 0 { fleetd_infra::duty::CliAnswer::out(0, vec![said]) } else { fleetd_infra::duty::CliAnswer::refuse(rc, said) })
}

fn unchanged(line: String) -> Value {
    json!({"lines": [line.clone()], "notes": [], "rc": 0, "unchanged": line})
}

/// Finding, trying and setting what a project's landings ask, by a process at the caller's terminal, once `add` has nothing
/// against this checkout. None: list only or a failed preview. No commit returns a refusal, never a registry write.
fn set_up(layers: &Layers, global: &Path, args: &[String], cwd: Option<&str>) -> Option<Value> {
    if args.is_empty() || args.iter().any(|a| a == "--list-only") {
        return None;
    }
    let only: Vec<String> = args.iter().filter(|a| *a != "--apply").cloned().collect();
    let preview = add_inner(layers, global, &only, cwd, None, true);
    let (path, name) = placed(args, cwd).ok()?; // fail-open-allow: add refuses it in its own words
    if preview.rc != 0 {
        return opt(args, "--main").map(|_| preview.to_value());
    }
    let root = Path::new(&path);
    // Any commit at all, on a branch or a detached HEAD. A git that does not answer proves nothing.
    let any = trunk_git(root, &["rev-list", "-n1", "--all"], false);
    if any.ok() && any.out.trim().is_empty() {
        if opt(args, "--main") == Some("keep") {
            return Some(fleetd_infra::duty::CliAnswer::refuse(1, "fleet projects add: no commit yet. Nothing changed. Have a person create the first commit on main, then repeat this command.".into()).to_value());
        }
        return Some(no_commit_yet(root).to_value());
    }
    let words = ["add".to_owned(), path, name].into_iter().chain(args[1..].iter().cloned()).collect::<Vec<_>>();
    Some(crate::project_setup::exec(global, &words))
}

/// A repository without a commit has nothing to test or to land on: the one line that makes the first, and sends it where
/// there is a remote to send it to.
fn no_commit_yet(root: &Path) -> fleetd_infra::duty::CliAnswer {
    let remotes = trunk_git(root, &["remote"], false).out;
    let remote = remotes.split_whitespace().find(|r| *r == "origin").or_else(|| remotes.split_whitespace().next());
    let push = remote.map_or_else(String::new, |r| format!(" && git push -u {r} HEAD"));
    let root = fleetd_infra::shell::quote(&root.display().to_string());
    fleetd_infra::duty::CliAnswer::refuse(1, format!(
        "fleet projects add: {root} has no commit yet. Nothing changed. Paste this, then run this command again:\n  cd {root} && git commit --allow-empty -m start{push}"
    ))
}

/// The checkout `add` names, as `os.path.expanduser`, then against the caller's folder, then `os.path.normpath`; and its name.
fn placed(args: &[String], cwd: Option<&str>) -> Result<(String, String), String> {
    let first = args.first().map_or("", String::as_str);
    let home = std::env::var("HOME").unwrap_or_default();
    let expanded = match first {
        "~" => home.clone(),
        p => p.strip_prefix("~/").map_or_else(|| p.to_string(), |rest| format!("{}/{rest}", home.trim_end_matches('/'))),
    };
    let raw = if expanded.starts_with('/') {
        expanded
    } else {
        match cwd.filter(|c| c.starts_with('/')) {
            Some(c) => format!("{}/{expanded}", c.trim_end_matches('/')),
            None => return Err("a relative path needs the caller's folder, which this call did not carry; name the checkout whole".into()),
        }
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in raw.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    let name = opt(args, "--name").unwrap_or_else(|| parts.last().copied().unwrap_or(""));
    Ok((format!("/{}", parts.join("/")), name.to_owned()))
}

fn add(layers: &Layers, global: &Path, args: &[String], cwd: Option<&str>, caller: Option<&Value>) -> fleetd_infra::duty::CliAnswer {
    add_inner(layers, global, args, cwd, caller, false)
}

fn add_inner(
    layers: &Layers,
    global: &Path,
    args: &[String],
    cwd: Option<&str>,
    caller: Option<&Value>,
    may_replace_trunk: bool,
) -> fleetd_infra::duty::CliAnswer {
    use fleetd_infra::duty::CliAnswer;
    use fleetd_store::registry_write::{register_git, Refusal as RegRefusal, Request};
    const ADD_USAGE: &str = "projects add <path> [--name NAME] [--reason TEXT] [--remote NAME] [--trunk refs/heads/BRANCH] [--main keep|land] [--test COMMAND|none] [--tests behind|before] [--quick COMMAND|none] [--risky found|none|PATTERN,...] [--public yes|no] [--even-red] [--apply] | <path> --list-only [--apply]";
    if args.first().is_none_or(|s| s.starts_with('-')) {
        return CliAnswer::refuse(2, format!("usage: {ADD_USAGE}"));
    }
    if let Some(answer) = guarded("fleet projects add", &args[1..], &crate::project_setup::ADD_FLAGS, &crate::project_setup::ADD_VALUED, ADD_USAGE) {
        return answer;
    }
    // Only the setup preview may carry --main. Never silently accept it on the registry-only path.
    if !may_replace_trunk && opt(args, "--main").is_some() {
        return CliAnswer::refuse(2, "fleet projects add: --main requires project setup, not --list-only".into());
    }
    let trunk = opt(args, "--trunk");
    if let Some(t) = trunk {
        if !(t.starts_with("refs/heads/") && t.len() > "refs/heads/".len()) {
            return CliAnswer::refuse(2, "fleet projects add: declare a full branch ref (refs/heads/BRANCH); no trunk is inferred".into());
        }
    }
    let (path, name) = match placed(args, cwd) {
        Ok(placed) => placed,
        Err(why) => return CliAnswer::refuse(2, format!("fleet projects add: {why}")),
    };
    let apply = args[1..].iter().any(|w| w == "--apply");
    let reason = opt(args, "--reason").unwrap_or("registered explicitly via `fleet projects add`").to_string();
    let wait = lock_wait(global);
    let refuse = |e: RegRefusal| match e {
        RegRefusal::ValueError(sentence) => CliAnswer::refuse(1, format!("fleet projects add: {sentence}")),
        RegRefusal::Unchanged(line) => CliAnswer::out(0, vec![line]),
    };
    let check_trunk = |root: &Path| -> Result<(), String> {
        let Some(t) = trunk else { return Ok(()) };
        if may_replace_trunk {
            // `project_setup::Setup::write` handles explicit `--trunk`/`--remote` replacement and records the prior
            // values for `forget`; still fail closed on a syntactically invalid branch ref here.
            if !trunk_git(root, &["check-ref-format", t], false).ok() {
                return Err(format!("{t} is not a literal git branch ref"));
            }
            return Ok(());
        }
        declare_trunk_config(root, t, opt(args, "--remote"), false).map(|_| ())
    };
    // One that was forgotten comes back as it was: its team and what else was written about it are kept with it.
    let archived = layer_strict(&layers.authored).ok().and_then(|auth| Some(auth.get("forgotten_projects")?.get(&name)?.get("record")?.get("path")?.as_str()? == path)); // fail-open-allow: the write door reads it again
    let mut restored = false;
    if archived == Some(true) {
        // Validate explicit --trunk fail-closed BEFORE restoring (never un-forget on a bad or conflicting ref).
        if let Err(why) = check_trunk(Path::new(&path)) {
            return CliAnswer::refuse(2, format!("fleet projects add: {why}"));
        }
        if !apply {
            return CliAnswer::out(0, vec![format!("fleet projects: dry-run add {name} ({path}): it was forgotten and comes back as it was"), "  repeat with --apply to register it".into()]);
        }
        if let Err(e) = fleetd_store::registry_write::restore(&layers.projection, &layers.authored, &name, true, wait) {
            return refuse(e);
        }
        restored = true;
    }
    let preview = Request { name: &name, path: &path, reason: &reason, apply: false, expect: None };
    let plan = match register_git(&layers.projection, &layers.authored, &preview, wait) {
        Ok(plan) => plan,
        // git's own two lines on a plain folder say less than what to do there; any other cause keeps its words.
        Err(RegRefusal::ValueError(said)) if said.contains("not a git repository") => {
            return CliAnswer::refuse(1, format!("fleet projects add: {path} is not a git repository. Run `git init` there and commit your files, or name another folder"));
        }
        Err(e) => return refuse(e),
    };
    let rec_path = plan.record.get("path").and_then(PyJson::as_str).unwrap_or("").to_string();
    // Validate explicit --trunk fail-closed BEFORE applying registry changes (never leave half-registered on bad ref).
    if let Err(why) = check_trunk(Path::new(&rec_path)) {
        return CliAnswer::refuse(2, format!("fleet projects add: {why}"));
    }
    let plan = if apply {
        let write = Request { name: &name, path: &path, reason: &reason, apply: true, expect: Some(plan.expect.as_str()) };
        match register_git(&layers.projection, &layers.authored, &write, wait) {
            Ok(written) => written,
            // On the list already (or just restored above): trunk declaration and team summary still run.
            Err(RegRefusal::Unchanged(_)) if trunk.is_some() || restored => plan,
            Err(e) => return refuse(e),
        }
    } else {
        plan
    };
    let field = |k: &str| plan.record.get(k).and_then(PyJson::as_str).unwrap_or("").to_string();
    let rec_path = field("path");
    let trunk_line = match trunk {
        Some(_) if may_replace_trunk => String::new(),
        Some(t) => match declare_trunk_config(Path::new(&rec_path), t, opt(args, "--remote"), apply) {
            Ok(decl) => format!(
                "  trunk: {} {} on {} (git config fab.trunkRef / fab.trunkRemote)",
                if apply { "declared" } else { "--apply declares" },
                decl.reference,
                decl.remote
            ),
            Err(why) => return CliAnswer::refuse(1, format!("fleet projects add: {why}")),
        },
        None => declare_trunk_line(Path::new(&rec_path), &field("name"), apply),
    };
    let project_name = field("name");
    let mut lines = vec![
        format!("fleet projects: {} add {project_name} ({rec_path})", if apply { "applied" } else { "dry-run" }),
        trunk_line,
    ];
    lines.extend(join_team(global, &project_name, caller, apply, wait));
    let engine_log = global.join("land").join(format!("{project_name}.jsonl"));
    let engine_running = engine_log.is_file() && !fleetd_land::log::Rows::lock_free(&engine_log);
    if let Some(line) = fleetd_release::units::user_unit_dir_for(Some(global))
        .and_then(|dir| fleetd_release::units::land_engine_start_hint(&dir, &project_name, engine_running))
    {
        lines.push(format!("  {line}"));
    }
    if !apply {
        lines.push("  repeat with --apply to register it".into());
    }
    CliAnswer::out(0, lines)
}

/// The console's Projects form (`/api/owner/projects/add`): `add` itself, applied, for the folder he typed. An empty name
/// is the folder's last part, as the verb takes it. No caller goes with it, so the press puts nobody on a team, and
/// nothing of the folder is run. Ok names the project added; Err is the verb's own words.
pub(crate) fn page_add(state_root: &Path, global: &Path) -> fleetd_console::LocalOp {
    let (projection, authored) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let global = global.to_path_buf();
    std::sync::Arc::new(move |_, typed| {
        let of = |key: &str| typed.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_owned();
        let (folder, name) = (of("folder"), of("name"));
        let mut args = vec![folder, "--apply".to_owned()];
        if !name.is_empty() {
            args.extend(["--name".to_owned(), name]);
        }
        let layers = Layers { projection: projection.clone(), authored: authored.clone() };
        let answer = add(&layers, &global, &args, None, None).to_value();
        let said: Vec<&str> = ["lines", "notes"].iter().filter_map(|k| answer[*k].as_array()).flatten().filter_map(Value::as_str).collect();
        // A folder already on the list answers rc 0 with one line, and is not "added".
        match said.first().and_then(|line| line.strip_prefix("fleet projects: applied add ")) {
            Some(done) => Ok(json!({"name": done.split(" (").next().unwrap_or(done)})),
            None => Err(said.join("\n")),
        }
    })
}

/// The line under a first agent's offer (`/api/owner/projects/account`): `account` itself, as the owner, who `ask`s for an
/// account of the project's own ("sign-in") or the shared one ("shared"). Without `apply` it only says what would happen.
/// No key passes here: the verb takes one on standard input, at this computer. Ok is the verb's lines; Err its own words.
pub(crate) fn page_account(state_root: &Path, global: &Path, owner: String) -> fleetd_console::LocalOp {
    let (projection, authored) = fleetd_store::registry_bindings::registry_paths(state_root, global);
    let (state_root, global) = (state_root.to_path_buf(), global.to_path_buf());
    std::sync::Arc::new(move |_, typed| {
        let of = |key: &str| typed.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
        let flag = match of("ask").as_str() {
            "sign-in" => "--sign-in",
            "shared" => "--shared",
            _ => return Err("ask is sign-in or shared; nothing was changed".to_owned()),
        };
        let mut args = vec![of("name"), flag.to_owned()];
        if typed.get("apply") == Some(&Value::Bool(true)) { args.push("--apply".to_owned()); }
        let layers = Layers { projection: projection.clone(), authored: authored.clone() };
        let caller = fleetd_infra::duty::owner_press(&owner, &["seats.manage"]);
        let answer = account::account(&layers, &state_root, &global, &args, Some(&caller), None);
        let of = |key: &str| answer[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>();
        if answer["rc"] == json!(0) { Ok(json!({"lines": of("lines")})) } else { Err(of("notes").join("\n")) }
    })
}

/// The first member of a project's new team, through `fleet team set` and by its own rule: only who may set a team is put on
/// one, so adding a project lets nobody into its main who could not go there before. A team that stands is left alone.
fn join_team(global: &Path, key: &str, caller: Option<&Value>, apply: bool, wait: std::time::Duration) -> Option<String> {
    use fleetd_seats::team;
    let name = caller?.get("name")?.as_str().filter(|n| !n.is_empty() && !n.contains(['/', ':']) && !n.starts_with('.'))?;
    if !apply {
        return Some(format!("  team: --apply makes {name} its lead, where nobody is on it yet and {name} may set teams"));
    }
    let read = team::home_policy(global).and_then(|policy| team::team_of(global, key, &policy));
    match read {
        Err(why) => return Some(format!("  team: not read ({why}). Next: fleet team {key}")),
        Ok(Some(stands)) => return Some(format!("  team: stands already, at version {}. Next: fleet team {key} says who is on it", stands.v)),
        Ok(None) => {}
    }
    // fail-open-allow: a person has no seat record, and then no model family is claimed for them
    let record = fleetd_infra::fs::read_no_follow(&global.join("fleetd-front/seats").join(format!("{name}.json")), 1 << 20, false).ok();
    let record = record.and_then(|(raw, _)| serde_json::from_slice::<Value>(&raw).ok()).unwrap_or_default();
    let family = record["family"].as_str().map(str::trim).filter(|f| !f.is_empty() && !f.contains(':')).unwrap_or("unknown");
    let words = ["team", "set", key, "--expect", "0", "--add", &format!("{name}:lead:{family}"), "--reason", "added the project", "--apply"].map(str::to_owned);
    let said = team::serve(global, &words, caller, wait);
    if said["rc"] == 0 {
        return Some(format!("  team: {name} leads it, so {name}'s changes may go in (fleet team {key} shows it and how to add others)"));
    }
    Some(format!("  team: nobody is on it, and {name} may not set teams. Next: a seat holding {} runs: fleet {} --apply",
        team::TEAM_GRANT, format_args!("team set {key} --expect 0 --add {name}:lead:{family} --reason TEXT")))
}

const TRUNK_SELECTION_ENV: [&str; 17] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_NAMESPACE", "GIT_PREFIX", "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS",
    "GIT_ALTERNATE_REFS", "GIT_REPLACE_REF_BASE",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrunkDeclaration {
    reference: String,
    remote: String,
}

fn first_line(s: &str) -> &str {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

pub(crate) fn trunk_git(root: &Path, args: &[&str], raw: bool) -> fleetd_tasks::git::Ran {
    let git = fleetd_tasks::git::Git { timeout: std::time::Duration::from_secs(10) };
    git.call(
        root,
        args,
        fleetd_tasks::git::How { raw, unset: &TRUNK_SELECTION_ENV, ..fleetd_tasks::git::How::default() },
    )
}

fn read_trunk_key<G>(root: &Path, key: &str, git: &mut G) -> Result<Option<String>, String>
where
    G: FnMut(&[&str], bool) -> fleetd_tasks::git::Ran,
{
    let ran = git(&["config", "--local", "--get-all", key], true);
    if ran.code == 1 && ran.out.is_empty() && ran.err.is_empty() {
        return Ok(None);
    }
    if ran.code != 0 || !ran.err.is_empty() {
        let why = first_line(&ran.err);
        let detail = if why.is_empty() { format!("git returned {}", ran.code) } else { why.to_owned() };
        return Err(format!("the trunk declaration in {} does not read ({key}): {detail}", root.display()));
    }
    let lines: Vec<&str> = ran.out.strip_suffix('\n').unwrap_or(&ran.out).split('\n').collect();
    if lines.len() > 1 {
        return Err(format!(
            "{key} holds {} values in {}; fix it by hand: git -C {} config --local --unset-all {key}",
            lines.len(),
            root.display(),
            root.display()
        ));
    }
    Ok(lines.first().map(|l| l.trim().to_owned()).filter(|s| !s.is_empty()))
}

fn declare_trunk_with<G>(
    root: &Path,
    reference: &str,
    remote: Option<&str>,
    apply: bool,
    mut git: G,
) -> Result<TrunkDeclaration, String>
where
    G: FnMut(&[&str], bool) -> fleetd_tasks::git::Ran,
{
    if !(reference.starts_with("refs/heads/") && reference.len() > "refs/heads/".len()) {
        return Err("declare a full branch ref (refs/heads/BRANCH); no trunk is inferred".into());
    }
    if !git(&["check-ref-format", reference], false).ok() {
        return Err(format!("{reference} is not a literal git branch ref"));
    }
    let fab_ref = read_trunk_key(root, "fab.trunkref", &mut git)?;
    let fab_remote = read_trunk_key(root, "fab.trunkremote", &mut git)?;
    let canonical = fab_ref.is_some();
    let (held_ref, held_remote) = if fab_ref.is_some() || fab_remote.is_some() {
        (fab_ref, fab_remote)
    } else {
        (
            read_trunk_key(root, "fleet.trunkref", &mut git)?,
            read_trunk_key(root, "fleet.trunkremote", &mut git)?,
        )
    };
    if let Some(hr) = held_ref.as_deref() {
        if hr != reference {
            return Err(format!(
                "{} already declares its trunk {hr}; trunk declare never replaces a declaration: git -C {} config --local fab.trunkRef {reference}",
                root.display(),
                root.display()
            ));
        }
    }
    if let (Some(want), Some(hr)) = (remote, held_remote.as_deref()) {
        let norm = if hr.is_empty() || hr == "." { "." } else { hr };
        if norm != want {
            return Err(format!(
                "{} already declares its trunk remote {norm}; trunk declare never replaces a declaration: git -C {} config --local fab.trunkRemote {want}",
                root.display(),
                root.display()
            ));
        }
    }
    let resolved_remote = match remote.map(str::to_owned).or_else(|| held_remote.clone()) {
        Some(r) if !r.is_empty() => r,
        _ => {
            let ran = git(&["remote"], false);
            if !ran.ok() {
                let why = first_line(&ran.err);
                let detail = if why.is_empty() { format!("rc {}", ran.code) } else { why.to_owned() };
                return Err(format!("the remotes of {} could not be listed ({detail})", root.display()));
            }
            let names: Vec<&str> = ran.out.split_whitespace().collect();
            if names.contains(&"origin") {
                "origin".to_owned()
            } else if names.len() == 1 {
                names[0].to_owned()
            } else if names.is_empty() {
                ".".to_owned()
            } else {
                return Err(format!(
                    "{} has remotes {} and none is origin, so which one the trunk lives on is a choice: git -C {} config --local fab.trunkRemote <remote>",
                    root.display(),
                    names.join(", "),
                    root.display()
                ));
            }
        }
    };
    let mut write: Vec<(&'static str, &str)> = Vec::new();
    if !(held_ref.is_some() && canonical) {
        write.push(("fab.trunkRef", reference));
    }
    if !(held_remote.is_some() && canonical) {
        write.push(("fab.trunkRemote", resolved_remote.as_str()));
    }
    if apply {
        let mut done: Vec<&'static str> = Vec::new();
        for (key, value) in &write {
            let ran = git(&["config", "--local", key, value], false);
            if !ran.ok() {
                for undo in &done {
                    let _ = git(&["config", "--local", "--unset-all", undo], false);
                }
                let why = first_line(&ran.err);
                let detail = if why.is_empty() { format!("rc {}", ran.code) } else { why.to_owned() };
                return Err(format!(
                    "git config --local {key} {value} did not take in {}: {detail}; nothing this call wrote is kept",
                    root.display()
                ));
            }
            done.push(*key);
        }
    }
    drop(write);
    Ok(TrunkDeclaration {
        reference: reference.to_owned(),
        remote: resolved_remote,
    })
}

fn declare_trunk_config(root: &Path, reference: &str, remote: Option<&str>, apply: bool) -> Result<TrunkDeclaration, String> {
    declare_trunk_with(root, reference, remote, apply, |args, raw| trunk_git(root, args, raw))
}

fn declare_trunk_line(root: &Path, name: &str, apply: bool) -> String {
    let cure = format!("fleet projects add {} --name {name} --trunk refs/heads/<branch> --apply", root.display());
    let mut git = |args: &[&str], raw: bool| trunk_git(root, args, raw);
    let existing = (|| -> Result<Option<(String, Option<String>)>, String> {
        let fab_ref = read_trunk_key(root, "fab.trunkref", &mut git)?;
        let fab_remote = read_trunk_key(root, "fab.trunkremote", &mut git)?;
        let (r_ref, r_rem) = if fab_ref.is_some() || fab_remote.is_some() {
            (fab_ref, fab_remote)
        } else {
            (
                read_trunk_key(root, "fleet.trunkref", &mut git)?,
                read_trunk_key(root, "fleet.trunkremote", &mut git)?,
            )
        };
        if r_ref.is_none() && r_rem.is_none() {
            return Ok(None);
        }
        let branch = r_ref
            .as_deref()
            .and_then(|r| r.strip_prefix("refs/heads/").or(Some(r)))
            .map(str::to_owned);
        let remote = r_rem
            .map(|r| if r.is_empty() || r == "." { ".".to_owned() } else { r })
            .unwrap_or_else(|| "origin".to_owned());
        Ok(Some((remote, branch)))
    })();
    match existing {
        Err(exc) => return format!("  trunk: not declared ({exc}): {cure}"),
        Ok(Some((remote, branch))) => {
            let what = branch.map_or_else(|| "the base branch".to_owned(), |b| format!("refs/heads/{b}"));
            return format!("  trunk: declared ({what} on {remote})");
        }
        Ok(None) => {}
    }
    // Infer the fallback trunk branch from refs/heads/main, origin/HEAD, master, else refuse without guessing.
    let base = if git(&["rev-parse", "--verify", "-q", "refs/heads/main"], false).ok() {
        "main".to_owned()
    } else {
        let head = git(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"], false);
        if let Some(b) = head.ok().then(|| head.out.strip_prefix("refs/remotes/origin/")).flatten().filter(|b| !b.is_empty()) {
            b.to_owned()
        } else if git(&["rev-parse", "--verify", "-q", "refs/heads/master"], false).ok()
            || git(&["rev-parse", "--verify", "-q", "refs/remotes/origin/master"], false).ok()
        {
            "master".to_owned()
        } else {
            "main".to_owned()
        }
    };
    let remote_tracking = format!("refs/remotes/origin/{base}");
    let local_ref = format!("refs/heads/{base}");
    let (ref_name, remote) = if git(&["rev-parse", "--verify", "-q", &format!("{remote_tracking}^{{commit}}")], false).ok() {
        (local_ref, "origin".to_owned())
    } else if git(&["rev-parse", "--verify", "-q", &format!("{local_ref}^{{commit}}")], false).ok() {
        let remotes = git(&["remote"], false);
        if remotes.ok() && remotes.out.trim().is_empty() {
            (local_ref, ".".to_owned())
        } else {
            return format!(
                "  trunk: none declared, and the trunk it would fall back to does not read (fallback {remote_tracking} does not read here): {cure}"
            );
        }
    } else {
        return format!(
            "  trunk: none declared, and the trunk it would fall back to does not read (fallback {local_ref} does not read here): {cure}"
        );
    };
    match declare_trunk_config(root, &ref_name, Some(&remote), apply) {
        Ok(said) => format!(
            "  trunk: {} {} on {} (git config fab.trunkRef / fab.trunkRemote)",
            if apply { "declared" } else { "--apply declares" },
            said.reference,
            said.remote
        ),
        Err(exc) => format!("  trunk: not declared ({exc}): {cure}"),
    }
}

/// The owner's names from `<global>/settings.json` (`chat.owner_names`, login fallback when unset, and always `"owner"`).
/// Fails closed if `settings.json` is present but cannot be read or decoded.
fn owner_names_of(global: &Path) -> Result<Vec<String>, String> {
    let path = global.join("settings.json");
    let map = match fleetd_infra::filecache::read_bounded(&path, MAX_LAYER_BYTES) {
        Ok(bytes) => match fleetd_infra::json::decode_strict(&bytes).map_err(|e| format!("{} does not decode ({e})", path.display()))? {
            Value::Object(map) => map,
            _ => return Err(format!("{} is not a JSON object", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(e) => return Err(format!("{} does not read ({e})", path.display())),
    };
    Ok(fleetd_infra::owner_wait::owner_names(map.get("chat.owner_names")))
}

/// Who `caller` is, when it may change the `what` of project `name`: its lead, a seat holding `seats.manage`, or the owner,
/// whose own door is `door`; and whether it may for more than leading it. Err says why not; nothing was written.
fn may_change<'c>(layers: &Layers, global: &Path, name: &str, what: &str, door: &str, caller: Option<&'c Value>) -> Result<(&'c str, bool), String> {
    let unknown = |why: String| format!("UNKNOWN: {why}; nothing was written");
    let who = caller.and_then(|c| c.get("name")).and_then(Value::as_str).filter(|n| !n.is_empty())
        .ok_or_else(|| format!("no seat identity on this call; a change of a project's {what} records who made it, so nothing was written"))?;
    let by_owner = owner_names_of(global).map_err(unknown)?.iter().any(|o| o.trim().eq_ignore_ascii_case(who));
    let policy = fleetd_seats::team::home_policy(global).map_err(unknown)?;
    let (reg, auth) = layers.merged().map_err(unknown)?;
    let Some(rec) = reg.get("projects").and_then(|p| p.get(name)).filter(|r| matches!(r, PyJson::Object(_))) else {
        return Err(format!("unknown project '{name}'"));
    };
    let rec_path = rec.get("path").and_then(PyJson::as_str).unwrap_or("");
    let auth_val = fleetd_store::settings::val::to_serde(&auth);
    let auth_doc = auth_val.as_object().ok_or_else(|| unknown("the authored layer is malformed".into()))?;
    let any = by_owner || fleetd_seats::team::may_author(caller, None).is_ok();
    let lead = match fleetd_seats::team::team_in(auth_doc, name, rec_path, &policy) {
        Ok(team) => team.and_then(|t| t.lead()),
        Err(_) if any => None,
        Err(why) => return Err(unknown(why)),
    };
    if !any {
        fleetd_seats::team::may_author(caller, lead.as_deref()).map_err(|led| format!(
            "{who} may not change {name}'s {what} ({led}): only the project's lead, {door}, or a seat holding {} may; nothing was written",
            fleetd_seats::team::TEAM_GRANT,
        ))?;
    }
    Ok((who, any))
}

fn state(layers: &Layers, global: &Path, args: &[String], by: &str, caller: Option<&Value>) -> Value {
    use fleetd_store::registry_write::{set_state, Refusal as RegRefusal, StateRequest, STATE_COLOURS};
    const STATE_USAGE: &str = "projects state [<name> (green|yellow|orange|red|clear) [--reason TEXT] [--apply]]";
    let refuse = |rc: i32, note: String| json!({"lines": [], "notes": [note], "rc": rc});
    if args.is_empty() {
        return authored_lights(layers);
    }
    if args.len() < 2 || args[1].starts_with('-') {
        return refuse(2, format!("usage: {STATE_USAGE}"));
    }
    if let Some(answer) = guarded("fleet projects state", &args[2..], &["--apply"], &["--reason"], STATE_USAGE) {
        return answer.to_value();
    }
    let (name, colour) = (args[0].as_str(), args[1].as_str());
    let apply = args[2..].iter().any(|a| a == "--apply");
    let reason = opt(args, "--reason");
    if colour != "clear" && reason.is_none_or(str::is_empty) {
        return refuse(2, "fleet projects state: a colour needs --reason (what decided it, and what would change it back)".into());
    }
    if colour != "clear" && reason.unwrap_or("").trim().is_empty() {
        return refuse(1, "fleet projects state: a colour needs a reason (what decided it, and what would change it back)".into());
    }
    if colour != "clear" && !STATE_COLOURS.contains(&colour) {
        return refuse(1, format!("fleet projects state: colour must be one of {} (or 'clear' to hand the light back to the scan)", STATE_COLOURS.join(", ")));
    }
    let caller_name = if apply {
        match may_change(layers, global, name, "light", "the owner's door (Projects page)", caller) {
            Ok((who, _)) => who,
            Err(why) => return refuse(1, format!("fleet projects state: {why}")),
        }
    } else {
        by
    };
    let req = StateRequest { name, colour, reason: reason.unwrap_or(""), by: caller_name, apply };
    match set_state(&layers.projection, &layers.authored, &req, lock_wait(global)) {
        Ok(change) => {
            let col = |s: &Option<PyJson>| s.as_ref().and_then(|s| s.get("colour")).and_then(PyJson::as_str).unwrap_or("(the scan's)").to_string();
            let mut lines = vec![format!("fleet projects state: {} {name} {} -> {}", if apply { "applied" } else { "dry-run" }, col(&change.was), col(&change.now))];
            if !apply {
                lines.push("  repeat with --apply to author it".into());
            }
            json!({"lines": lines, "notes": [], "rc": 0})
        }
        Err(RegRefusal::Unchanged(line)) => unchanged(line),
        Err(RegRefusal::ValueError(e)) => refuse(1, format!("fleet projects state: {e}")),
    }
}

/// Bare `fleet projects state`: every authored light, by name, with who set it, how long ago and why.
fn authored_lights(layers: &Layers) -> Value {
    let refuse = |why: String| json!({"lines": [], "notes": [format!("fleet projects state: registry UNKNOWN: {why}")], "rc": 1});
    let (reg, auth) = match layers.merged() {
        Ok(read) => read,
        Err(why) => return refuse(why),
    };
    let Some(PyJson::Object(records)) = reg.get("projects") else {
        return refuse("registry project population is malformed".into());
    };
    let mut records: Vec<&(String, PyJson)> = records.iter().collect();
    records.sort_by(|a, b| a.0.cmp(&b.0));
    let now = now();
    let mut rows: Vec<[String; 5]> = Vec::new();
    for (key, rec) in records {
        let path = rec.get("path").and_then(PyJson::as_str);
        let Ok(Some(said)) = authored_entry(&auth, key, path).map(|e| e.and_then(|e| e.get("state"))) else { continue };
        let Some(colour) = said.get("colour").and_then(PyJson::as_str).filter(|c| fleetd_store::registry_write::STATE_COLOURS.contains(c)) else { continue };
        let text = |k: &str| said.get(k).and_then(PyJson::as_str).unwrap_or("").to_string();
        let ts = match said.get("ts") {
            Some(PyJson::Int(d)) => d.parse::<f64>().ok().filter(|t| *t != 0.0),
            Some(PyJson::Float(f)) if *f != 0.0 => Some(*f),
            _ => None,
        };
        let age = match ts {
            None => "never".to_string(),
            Some(t) if (now - t) / 86400.0 < 1.0 => "today".to_string(),
            Some(t) if (now - t) / 86400.0 < 2.0 => "1d".to_string(),
            Some(t) => format!("{}d", ((now - t) / 86400.0) as i64),
        };
        let by = Some(text("by")).filter(|b| !b.is_empty()).unwrap_or_else(|| "-".into());
        rows.push([key.clone(), colour.to_string(), by, age, text("reason")]);
    }
    if rows.is_empty() {
        return json!({"lines": ["fleet projects state: no project light is authored — every one is whatever the scan last saw"], "notes": [], "rc": 0});
    }
    let mut w = [0usize; 4];
    for r in &rows {
        for (i, width) in w.iter_mut().enumerate() {
            *width = (*width).max(r[i].chars().count());
        }
    }
    let lines: Vec<String> = rows
        .iter()
        .map(|r| {
            let head = (0..4).map(|i| format!("{}{}", r[i], " ".repeat(w[i] - r[i].chars().count()))).collect::<Vec<_>>().join("  ");
            if r[4].is_empty() { head } else { format!("{head}  {}", r[4]) }
        })
        .collect();
    json!({"lines": lines, "notes": [], "rc": 0})
}

/// Hours a project lead's status sentence stays fresh.
const PROJECTS_SAID_FRESH_H: f64 = 24.0;

const SAY_USAGE: &str = "projects say [NAME] [--json] | projects say NAME SENTENCE [--stuck] (SENTENCE: at most 25 words)";

fn say(layers: &Layers, state_root: &Path, global: &Path, args: &[String], by: &str, caller: Option<&Value>) -> Value {
    use fleetd_store::registry_write::{set_said, Refusal as RegRefusal};
    let refuse = |rc: i32, note: String| json!({"lines": [], "notes": [format!("fleet projects say: {note}")], "rc": rc});
    let (flags, words): (Vec<&str>, Vec<&str>) = args.iter().map(String::as_str).partition(|w| w.starts_with("--"));
    let (max_words, fresh_h) = (fleetd_console::said::SAID_MAX_WORDS, PROJECTS_SAID_FRESH_H);
    let (name, text) = match words.split_first() {
        None if flags.iter().all(|f| *f == "--json") => return said_list(layers, state_root, global, fresh_h, !flags.is_empty(), None),
        Some((name, [])) if flags.iter().all(|f| *f == "--json") => return said_list(layers, state_root, global, fresh_h, !flags.is_empty(), Some(name)),
        Some((name, rest)) if !rest.is_empty() && flags.iter().all(|f| *f == "--stuck") => (*name, rest.join(" ")),
        _ => return refuse(2, format!("usage: {SAY_USAGE}")),
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let found = led(layers, state_root, global).and_then(|(all, _)| all.into_iter().find(|p| p.name == name && !p.retired).ok_or_else(|| format!("unknown project '{name}'")));
    let lead = match found.and_then(|p| p.lead) {
        Ok(Some(lead)) => lead,
        Ok(None) => return refuse(1, format!("nobody leads {name}, so nobody can speak for it. Next: fleet team {name}")),
        Err(why) => return refuse(1, why),
    };
    if let Err(led) = fleetd_seats::team::may_author(caller, Some(&lead)) {
        return refuse(1, format!("{by} may not say how {name} is ({led}): only its lead or a seat holding {} may; nothing was written", fleetd_seats::team::TEAM_GRANT));
    }
    if let Some(why) = said_fault(&text, max_words, &unspoken_names(state_root, global)) {
        return refuse(1, format!("{why}; nothing was written. One plain sentence for somebody on a walk: what works now that did not, and what is in the way"));
    }
    let stuck = !flags.is_empty();
    let low = text.to_lowercase();
    let waits = !low.contains("nothing is in the way") && !low.contains("nothing in the way") && ["in the way", "waits for", "wait for", "waiting for"].iter().any(|w| low.contains(w));
    match set_said(&layers.projection, &layers.authored, name, &text, stuck, by, lock_wait(global)) {
        Ok(()) => {
            json!({"lines": [format!("fleet projects say: {name}: {text}"),
                match (stuck, waits) {
                    (true, _) => "  read out first: something is in its way".to_owned(),
                    (false, true) => format!("  your sentence names something in its way, and he hears those first: say it once more with --stuck (fleet projects say {name} '...' --stuck)"),
                    (false, false) => "  nothing in its way (--stuck says that something is)".to_owned(),
                }], "notes": [], "rc": 0})
        }
        Err(RegRefusal::Unchanged(e) | RegRefusal::ValueError(e)) => refuse(1, e),
    }
}

/// Every project, and the authored layer they were read from.
fn led(layers: &Layers, state_root: &Path, global: &Path) -> Result<(Vec<Led>, PyJson), String> {
    let (reg, auth) = layers.merged()?;
    Ok((fleetd_console::said::led(&reg, &auth, state_root, global)?, auth))
}

/// The names nobody outside knows: every agent's and every machine's. A list that does not read names nobody.
fn unspoken_names(state_root: &Path, global: &Path) -> std::collections::BTreeSet<String> {
    let seats = fleetd_seats::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.to_path_buf());
    let (_, fab_home) = fleetd_gates::land::duty::homes(global);
    // fail-open-allow: the names only better a sentence; the lead's right to write it was asked before
    let machines = std::fs::read_to_string(fab_home.join("nodes.toml")).ok().and_then(|text| toml::from_str::<toml::Table>(&text).ok());
    let machines = machines.as_ref().and_then(|doc| doc.get("node")).and_then(toml::Value::as_array).into_iter().flatten();
    let machines = machines.filter_map(|node| node.get("host").and_then(toml::Value::as_str));
    seats.names().unwrap_or_default().iter().map(String::as_str).chain(machines).map(str::to_lowercase).collect()
}

/// Why this sentence is not for the ear, or None: too long, or a word of it is an id, a path or a name of ours.
fn said_fault(text: &str, max_words: usize, names: &std::collections::BTreeSet<String>) -> Option<String> {
    let count = text.split(' ').count();
    if count > max_words {
        return Some(format!("{count} words, and at most {max_words} are read out"));
    }
    text.split(' ').find_map(|word| {
        let bare = word.trim_matches(|c: char| !c.is_alphanumeric());
        let bare = bare.strip_suffix("'s").unwrap_or(bare);
        if names.contains(&bare.to_lowercase()) {
            return Some(format!("{bare} is the name of an agent or a machine"));
        }
        let hex = bare.len() >= 7 && bare.bytes().all(|b| b.is_ascii_hexdigit()) && bare.bytes().any(|b| b.is_ascii_digit()) && bare.bytes().any(|b| b.is_ascii_alphabetic());
        (hex || bare.contains(['/', '_', '`', '=']) || bare.contains("::")).then(|| format!("{bare} is an id, a path or a name out of the code"))
    })
}

/// Bare `fleet projects say`: every project that is not retired and has a lead, those with something in the way
/// first, then by name; what its lead said, and whether that is too old to be read as news.
/// With `only`, the projects whose name holds that word, however it is written.
fn said_list(layers: &Layers, state_root: &Path, global: &Path, fresh_h: f64, as_json: bool, only: Option<&str>) -> Value {
    let refuse = |why: String| json!({"lines": [], "notes": [format!("fleet projects say: registry UNKNOWN: {why}")], "rc": 1});
    let said = match layers.merged().and_then(|(reg, auth)| fleetd_console::said::list(&reg, &auth, state_root, global, fresh_h)) {
        Ok(said) => said,
        Err(why) => return refuse(why),
    };
    let (mut rows, notes): (Vec<Value>, Vec<String>) = (said.rows, said.notes.iter().map(|note| format!("fleet projects say: {note}")).collect());
    if let Some(only) = only {
        let plain = |name: &str| name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
        let names: Vec<String> = rows.iter().filter_map(|r| r["project"].as_str().map(str::to_owned)).collect();
        rows.retain(|r| !plain(only).is_empty() && plain(r["project"].as_str().unwrap_or("")).contains(&plain(only)));
        if rows.is_empty() {
            return json!({"lines": [], "notes": [format!("fleet projects say: no project with a lead is called '{only}'. They are: {}", names.join(", "))], "rc": 1});
        }
    }
    if as_json {
        return json!({"lines": [Value::Array(rows).to_string()], "notes": notes, "rc": 0});
    }
    let lines: Vec<String> = rows.iter().map(|r| {
        let (project, lead) = (r["project"].as_str().unwrap_or(""), r["lead"].as_str().unwrap_or(""));
        let Some(text) = r["text"].as_str() else { return format!("{project}: no word from its lead yet ({lead})") };
        let short = fleetd_infra::time::ago_words(now() - r["ts"].as_f64().unwrap_or(0.0));
        let (n, unit) = short.split_at(short.len() - 1);
        let unit = match unit { "d" => "day", "h" => "hour", "m" => "minute", _ => "second" };
        let stuck = if r["stuck"] == true { " Something is in its way." } else { "" };
        format!("The {project} lead said {n} {unit}{} ago: {text}{stuck}", if n == "1" { "" } else { "s" })
    }).collect();
    json!({"lines": if lines.is_empty() { vec!["fleet projects say: no project has a lead".to_owned()] } else { lines }, "notes": notes, "rc": 0})
}

fn forgotten(layers: &Layers, args: &[String]) -> Value {
    if let Some(flag) = args.iter().skip(1).find(|a| a.starts_with("--")) {
        return json!({"lines": [], "notes": [format!("{flag} is not served here")], "rc": 2, "not_moved": true});
    }
    if let Some(extra) = args.iter().skip(1).find(|a| !a.starts_with("--")) {
        return json!({"lines": [], "notes": [format!("fleet projects forgotten: unexpected {} (fleet projects forgotten takes no words)", crate::settings::py_str(extra))], "rc": 2});
    }
    let auth = match layer_strict(&layers.authored) {
        Ok(a) => a,
        Err(why) => return json!({"lines": [], "notes": [format!("fleet projects forgotten: registry UNKNOWN: {why}{}", layers.named())], "rc": 1}),
    };
    let mut rows: Vec<(String, String, String)> = auth.get("forgotten_projects")
        .and_then(|f| match f { PyJson::Object(entries) => Some(entries), _ => None })
        .map(|entries| entries.iter().filter_map(|(name, entry)| {
            let rec = entry.get("record")?;
            let folder = rec.get("path").and_then(PyJson::as_str).filter(|p| !p.is_empty()).unwrap_or("-").to_owned();
            let when = entry.get("forgotten_at").and_then(PyJson::as_str).filter(|w| !w.is_empty()).unwrap_or("-").to_owned();
            Some((name.clone(), folder, when))
        }).collect())
        .unwrap_or_default();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    if rows.is_empty() {
        return json!({"lines": ["no forgotten projects; `fleet projects forget NAME --apply` forgets a gone one"], "notes": [], "rc": 0});
    }
    let mut lines: Vec<String> = rows.iter().map(|(name, folder, when)| format!("{name}  {folder}  {when}")).collect();
    lines.push(format!("{} forgotten; `fleet projects restore NAME` brings one back", rows.len()));
    json!({"lines": lines, "notes": [], "rc": 0})
}

fn credhomes(layers: &Layers) -> Value {
    let refuse = |why: String| json!({"lines": [], "notes": [format!("fleet projects credhome: registry UNKNOWN: {why} — no project binds a credhome")], "rc": 1});
    let (reg, auth) = match layers.merged() {
        Ok(read) => read,
        Err(why) => return refuse(why),
    };
    let Some(PyJson::Object(records)) = reg.get("projects") else {
        return refuse("registry project population is malformed".into());
    };
    let mut records: Vec<&(String, PyJson)> = records.iter().collect();
    records.sort_by(|a, b| a.0.cmp(&b.0));
    let mut rows: Vec<(&str, &str, String, String)> = Vec::new();
    for (key, rec) in records {
        if !matches!(rec, PyJson::Object(_)) {
            continue;
        }
        let said = authored_entry(&auth, key, rec.get("path").and_then(PyJson::as_str)).ok().flatten().and_then(|e| e.get("credhome"));
        let bound = said.and_then(|s| s.get("value")).and_then(PyJson::as_str).filter(|v| !v.is_empty());
        rows.push(match bound {
            Some(value) => {
                let reason = said.and_then(|s| s.get("reason")).and_then(PyJson::as_str).unwrap_or("");
                (key.as_str(), "*", value.to_string(), reason.to_string())
            }
            None => (key.as_str(), "", "-".into(), String::new()),
        });
    }
    if rows.is_empty() {
        return json!({"lines": ["fleet projects credhome: no projects in the registry"], "notes": [], "rc": 0});
    }
    let w0 = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0) + 1;
    let w1 = rows.iter().map(|r| r.2.chars().count()).max().unwrap_or(0);
    let mut lines: Vec<String> = rows
        .iter()
        .map(|(key, star, value, reason)| {
            let head = format!("{:<w0$}  {:<w1$}", format!("{key}{star}"), value);
            if reason.is_empty() { head } else { format!("{head}  {reason}") }
        })
        .collect();
    lines.push("  (* authored. An unmarked '-' project has no binding — its lead's launch picks the home it would have anyway.)".into());
    json!({"lines": lines, "notes": [], "rc": 0})
}

const MEMBERSHIP_USAGE: &str = "projects forget <name> [--apply] | restore <name> [--apply] | forgotten | repoint <name> --from PATH (--to PATH | --undo) [--apply]";

fn membership_answer(verb: &str, name: &str, apply: bool, outcome: Result<String, fleetd_store::registry_write::Refusal>) -> Value {
    use fleetd_store::registry_write::Refusal as RegRefusal;
    match outcome {
        Ok(path) => {
            let mut lines = vec![format!("fleet projects: {} {verb} {name} ({path}) — project files are untouched", if apply { "applied" } else { "dry-run" })];
            if !apply {
                lines.push("  repeat with --apply to change registry membership".into());
            }
            json!({"lines": lines, "notes": [], "rc": 0})
        }
        Err(RegRefusal::Unchanged(line)) => unchanged(line),
        Err(RegRefusal::ValueError(e)) => json!({"lines": [], "notes": [format!("fleet projects: {e}")], "rc": 1}),
    }
}

fn membership_by_name(
    verb: &str,
    layers: &Layers,
    global: &Path,
    args: &[String],
    door: fn(&Path, &Path, &str, bool, std::time::Duration) -> Result<String, fleetd_store::registry_write::Refusal>,
) -> Value {
    if args.len() < 2 || args[1].starts_with('-') {
        return json!({"lines": [], "notes": [format!("usage: {MEMBERSHIP_USAGE}")], "rc": 2});
    }
    let tail = &args[2..];
    let prog = format!("fleet projects {verb}");
    if let Some(answer) = guarded(&prog, tail, &["--apply"], &[], MEMBERSHIP_USAGE) {
        return answer.to_value();
    }
    let (name, apply) = (args[1].as_str(), tail.iter().any(|a| a == "--apply"));
    membership_answer(verb, name, apply, door(&layers.projection, &layers.authored, name, apply, lock_wait(global)))
}

fn forget(layers: &Layers, global: &Path, args: &[String], by: &str) -> Value {
    use fleetd_store::registry_write as registry;
    if args.iter().any(|a| a == "--list-only") {
        let words: Vec<String> = args.iter().filter(|a| *a != "--list-only").cloned().collect();
        let answer = membership_by_name("forget", layers, global, &words, registry::forget_standing);
        let name = words.get(1).map_or("", String::as_str);
        if answer.get("rc").and_then(Value::as_i64) != Some(0) {
            return answer;
        }
        return with_open_tasks(named_line(global, name), answer);
    }
    let name = args.get(1).map_or("", String::as_str);
    let listed = layers.rows().ok().and_then(|rows| rows.into_iter().find(|(n, _)| n == name)); // fail-open-allow: the list's own refusal is said below
    let Some((_, path)) = listed.filter(|(_, path)| Path::new(path).exists()) else {
        let answer = membership_by_name("forget", layers, global, args, registry::forget);
        let applied = args.iter().any(|a| a == "--apply") && answer.get("rc").and_then(Value::as_i64) == Some(0);
        if !applied {
            return answer;
        }
        let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(global);
        let mut said = answer.as_object().cloned().unwrap_or_default();
        let mut lines = said.get("lines").and_then(Value::as_array).cloned().unwrap_or_default();
        lines.push(json!(format!("  {}", fleetd_housekeeping::member_rights::member_rights_took_back(&fleet_home, &fab_home, name, by))));
        said.insert("lines".to_owned(), json!(lines));
        // The open-tasks line rides in notes, the one carrier every arm of the forget uses.
        return with_open_tasks(named_line(global, name), Value::Object(said));
    };
    if let Some(answer) = guarded("fleet projects forget", &args[2..], &["--apply", "--keep-log"], &[], MEMBERSHIP_USAGE) {
        return answer.to_value();
    }
    let words = ["forget".to_owned(), path, name.to_owned()].into_iter().chain(args[2..].iter().cloned()).collect::<Vec<_>>();
    let answer = crate::project_setup::exec(global, &words);
    if answer.get("rc").and_then(Value::as_i64) == Some(0) {
        return with_open_tasks(named_line(global, name), answer);
    }
    answer
}

fn named_line(global: &Path, name: &str) -> String {
    if name.is_empty() {
        return "open tasks: not read (no project named)".to_owned();
    }
    let tasks = fleetd_tasks::Tasks::open(global);
    let rows = match tasks.rows_where(|row: &serde_json::Map<String, Value>| {
        row.get("project").and_then(Value::as_str) == Some(name)
            && fleetd_tasks::record::work_status(row) == Some("open")
    }) {
        Ok(rows) => rows,
        Err(why) => return format!("open tasks: not read ({why})"),
    };
    let ids: Vec<&str> = rows.iter().filter_map(|row| row.get("id").and_then(Value::as_str)).collect();
    if ids.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = ids.iter().take(5).copied().collect();
    let more = ids.len().saturating_sub(shown.len());
    let tail = if more > 0 { format!("; and {more} more") } else { String::new() };
    format!("{} open tasks stay behind: {}{tail}; end each with: fleet step ID --abandon WHY", ids.len(), shown.join(", "))
}

/// The forget's answer with the open-tasks line added: the forget itself stays exactly as it was.
fn with_open_tasks(line: String, answer: Value) -> Value {
    let mut said = answer.as_object().cloned().unwrap_or_default();
    let mut notes = said.get("notes").and_then(Value::as_array).cloned().unwrap_or_default();
    // An empty line is silence, so it does not ride: a forget with no open row answers with the notes it had.
    if !line.is_empty() {
        notes.push(json!(format!("  {line}")));
    }
    said.insert("notes".to_owned(), json!(notes));
    Value::Object(said)
}

/// `fleet projects remove-clone PATH [--dry-run] [--apply [--losing CODE]]`: delegates to the one whole-clone removal door
/// (`fleetd_gates::commitguard::remove_clone`) so callers can remove clean standalone clones whose `.git/hooks`
/// were frozen read-only by the leak guard.
fn remove_clone(layers: &Layers, global: &Path, args: &[String], cwd: Option<&str>, by: &str) -> Value {
    let estate = fleetd_release::release_follower::estate_root(global);
    let used = |name: &str, at: &Path, homes: &[String]| fleetd_seats::census::who_works_on(name, at, global, homes);
    let ctx = fleetd_gates::commitguard::remove_clone::Context {
        estate: &estate,
        global,
        projection: &layers.projection,
        authored: &layers.authored,
        cwd: cwd.map(Path::new),
        by,
        used: &used,
    };
    let (rc, lines, notes) = fleetd_gates::commitguard::remove_clone::run(&ctx, args);
    json!({"lines": lines, "notes": notes, "rc": rc})
}

fn repoint(layers: &Layers, global: &Path, args: &[String]) -> Value {
    use fleetd_store::registry_write::{repoint as repoint_door, RepointRequest};
    let usage = || json!({"lines": [], "notes": [format!("usage: {MEMBERSHIP_USAGE}")], "rc": 2});
    if args.len() < 2 || args[1].starts_with('-') {
        return usage();
    }
    let tail = &args[2..];
    if let Some(answer) = guarded("fleet projects repoint", tail, &["--apply", "--undo"], &["--from", "--to"], MEMBERSHIP_USAGE) {
        return answer.to_value();
    }
    let has = |flag: &str| tail.iter().any(|a| a == flag);
    if !has("--from") || has("--to") == has("--undo") {
        return usage();
    }
    let name = args[1].as_str();
    let apply = has("--apply");
    let req = RepointRequest { name, source: opt(tail, "--from").unwrap_or(""), target: opt(tail, "--to"), undo: has("--undo"), apply };
    membership_answer("repoint", name, apply, repoint_door(&layers.projection, &layers.authored, &req, lock_wait(global)))
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn the_board_shelves_by_the_seats_of_the_state_root_it_is_given() {
        let root = std::env::temp_dir().join(format!("g5-board-root-{}", std::process::id()));
        let global = root.join("_global");
        let state = root.join("other-state");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(state.join("seats")).unwrap();
        std::fs::write(global.join("seats/old-lead.json"), json!({"seat": "old-lead", "project": "gone-name"}).to_string()).unwrap();
        std::fs::write(state.join("seats/builder.json"), json!({"seat": "builder", "project": "worked"}).to_string()).unwrap();
        std::fs::write(global.join("registry.json"), json!({"projects": {"worked": {"name": "worked"}}}).to_string()).unwrap();
        let (projection, authored) = fleetd_store::registry_bindings::registry_paths(&state, &global);
        let layers = Layers { projection, authored };
        let board = |root: &Path| board(&layers, root, &global, &[], now()).to_string();
        // A seat of the state root names `worked`, so the board shows it and says no shelf.
        let shown = board(&state);
        assert!(shown.contains("worked") && !shown.contains("shelf repos only"), "{shown}");
        // The same board over the launch tree alone, where no seat of today names it: shelved there.
        let shelved = board(&global);
        assert!(shelved.contains("1 shelf repos only") && !shelved.contains("worked"), "{shelved}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn declare_trunk_rolls_back_first_key_when_second_write_fails() {
        let dir = std::env::temp_dir().join(format!("g5-trunk-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let init = trunk_git(&dir, &["init", "-q"], false);
        assert!(init.ok(), "{init:?}");

        // Inject a failure on the second config write (`fab.trunkRemote`) after `fab.trunkRef` already succeeded.
        let err = declare_trunk_with(&dir, "refs/heads/main", None, true, |args, raw| {
            if args.len() == 4 && args[0] == "config" && args[1] == "--local" && args[2] == "fab.trunkRemote" {
                return fleetd_tasks::git::Ran {
                    code: 4,
                    out: String::new(),
                    err: "simulated lock failure".into(),
                };
            }
            trunk_git(&dir, args, raw)
        })
        .unwrap_err();
        assert!(err.contains("nothing this call wrote is kept"), "{err}");

        // Neither key may remain in repo-local git config after rollback.
        let got_ref = trunk_git(&dir, &["config", "--local", "--get-all", "fab.trunkRef"], false);
        let got_rem = trunk_git(&dir, &["config", "--local", "--get-all", "fab.trunkRemote"], false);
        assert_eq!(got_ref.code, 1, "fab.trunkRef leaked after rollback: {got_ref:?}");
        assert_eq!(got_rem.code, 1, "fab.trunkRemote leaked after rollback: {got_rem:?}");

        // Malformed ref fails closed before any write.
        let bad = declare_trunk_config(&dir, "refs/heads/bad..name", None, true).unwrap_err();
        assert!(bad.contains("not a literal git branch ref"), "{bad}");
        let bare = declare_trunk_config(&dir, "main", None, true).unwrap_err();
        assert!(bare.contains("declare a full branch ref"), "{bare}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod join_team_tests {
    use super::*;

    /// danger: refusal: a seat that may set no team adds a repository and is let into its main by that alone
    #[test]
    fn who_adds_a_project_leads_it_only_where_they_may_set_teams() {
        let home = std::env::temp_dir().join(format!("join-team-{}", std::process::id()));
        let global = home.join(".fleet/_global");
        std::fs::create_dir_all(home.join(".fab/_global")).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("registry.json"), json!({"version": 1, "projects": {"demo": {"name": "demo", "path": &home}}}).to_string()).unwrap();
        let ask = |name: &str, caps: Value| join_team(&global, "demo", Some(&json!({"name": name, "capabilities": caps})), true, std::time::Duration::from_secs(1)).unwrap();
        let team = || fleetd_seats::team::team_of(&global, "demo", &fleetd_seats::team::home_policy(&global).unwrap()).unwrap();
        let said = ask("builder", json!(["settings.set"]));
        assert!(said.contains("may not set teams") && said.contains("--add builder:lead:unknown") && team().is_none(), "{said}");
        let said = ask("admin", json!(["seats.manage"]));
        assert!(said.contains("admin leads it") && team().and_then(|t| t.lead()).as_deref() == Some("admin"), "{said}");
        let said = ask("other", json!(["seats.manage"]));
        assert!(said.contains("stands already") && team().unwrap().members.len() == 1, "{said}");
        std::fs::remove_dir_all(&home).unwrap();
    }
}

#[cfg(test)]
mod add_realm_read_tests {
    use super::*;

    fn init_repo(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        let git = |args: &[&str]| {
            let ran = trunk_git(root, args, false);
            assert!(ran.ok(), "{args:?}: {}", ran.err);
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("README.md"), "hi\n").unwrap();
        git(&["add", "README.md"]);
        git(&["-c", "user.name=a", "-c", "user.email=a@example.invalid", "commit", "-qm", "init"]);
    }

    fn setup_forgotten(tag: &str) -> (PathBuf, PathBuf, PathBuf, Layers) {
        let home = std::env::temp_dir().join(format!("projects-add-14935-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let global = home.join(".fleet/_global");
        let state_root = global.join("fleetd-front");
        let fab_global = home.join(".fab/_global");
        let repo = home.join("shop");
        std::fs::create_dir_all(&state_root).unwrap();
        std::fs::create_dir_all(&fab_global).unwrap();
        init_repo(&repo);
        let layers = Layers {
            projection: global.join("registry.json"),
            authored: fab_global.join("projects.json"),
        };
        let words: Vec<String> = [repo.to_str().unwrap(), "--list-only", "--apply"].into_iter().map(str::to_owned).collect();
        let first = add(&layers, &global, &words, None, None);
        assert_eq!(first.rc, 0, "initial add failed: {first:?}");
        let forgot = fleetd_store::registry_write::forget_standing(
            &layers.projection,
            &layers.authored,
            "shop",
            true,
            std::time::Duration::from_secs(5),
        );
        assert!(forgot.is_ok(), "forget failed: {forgot:?}");
        // Mirror `project_setup::forget` unsetting repo-local trunk config.
        let _ = trunk_git(&repo, &["config", "--local", "--unset-all", "fab.trunkRef"], false);
        let _ = trunk_git(&repo, &["config", "--local", "--unset-all", "fab.trunkRemote"], false);
        (home, global, repo, layers)
    }

    /// danger: refusal: bypassing setup must not register a project without the requested main protection.
    #[test]
    fn main_keep_needs_setup_even_on_restore_or_without_a_commit() {
        let (home, global, repo, layers) = setup_forgotten("main-keep");
        let before = std::fs::read(&layers.authored).unwrap();
        let mut args: Vec<String> = [repo.to_str().unwrap(), "--main", "keep", "--apply", "--list-only"].into_iter().map(str::to_owned).collect();
        assert_eq!(add(&layers, &global, &args, None, None).rc, 2);
        assert_eq!(std::fs::read(&layers.authored).unwrap(), before);
        args.pop();
        assert!(set_up(&layers, &global, &args, None).unwrap().get("exec").is_some());
        let empty = home.join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(trunk_git(&empty, &["init", "-q", "-b", "main"], false).ok());
        assert!(trunk_git(&empty, &["remote", "add", "origin", "."], false).ok());
        args[0] = empty.display().to_string();
        let refusal = set_up(&layers, &global, &args, None).unwrap();
        assert_eq!(refusal["rc"], 1, "{refusal}");
        assert!(refusal.to_string().contains("no commit yet"));
        assert!(!refusal.to_string().contains("git push"));
        assert_eq!(std::fs::read(&layers.authored).unwrap(), before);
        std::fs::remove_dir_all(home).unwrap();
    }

    /// danger: refusal: bad `--trunk` on a forgotten project must fail closed without restoring it in the registry
    #[test]
    fn forgotten_project_bad_trunk_fails_closed_without_restoring() {
        let (home, global, repo, layers) = setup_forgotten("bad-trunk");
        let words: Vec<String> = [
            repo.to_str().unwrap(),
            "--trunk",
            "refs/heads/bad..ref",
            "--list-only",
            "--apply",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let res = add(&layers, &global, &words, None, None);
        assert_eq!(res.rc, 2, "bad --trunk must refuse at rc 2: {res:?}");
        let auth = layer_strict(&layers.authored).unwrap();
        assert!(
            auth.get("forgotten_projects").and_then(|f| f.get("shop")).is_some(),
            "bad --trunk mutated registry and un-forgot shop: {auth:?}"
        );
        let rows = layers.rows().unwrap();
        assert!(
            !rows.iter().any(|(n, _)| n == "shop"),
            "bad --trunk restored shop into active merged registry: {rows:?}"
        );
        // Dry-run with bad --trunk must also refuse instead of reporting rc 0.
        let dry_words: Vec<String> = [
            repo.to_str().unwrap(),
            "--trunk",
            "refs/heads/bad..ref",
            "--list-only",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let dry = add(&layers, &global, &dry_words, None, None);
        assert_eq!(dry.rc, 2, "dry-run bad --trunk on forgotten project must refuse: {dry:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn forgotten_project_readd_without_trunk_applies_and_declares_trunk() {
        let (home, global, repo, layers) = setup_forgotten("readd-no-trunk");
        let words: Vec<String> = [repo.to_str().unwrap(), "--list-only", "--apply"].into_iter().map(str::to_owned).collect();
        let res = add(&layers, &global, &words, None, None);
        assert_eq!(res.rc, 0, "re-add failed: {res:?}");
        let joined = res.lines.join("\n");
        assert!(
            joined.contains("applied add shop") && !joined.contains("no change needed"),
            "restored forgotten project lied unchanged or skipped applied summary: {joined}"
        );
        let got_ref = trunk_git(&repo, &["config", "--local", "--get", "fab.trunkRef"], false);
        assert_eq!(got_ref.out.trim(), "refs/heads/main", "re-add skipped declaring fab.trunkRef: {got_ref:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn forget_names_the_projects_open_rows() {
        let home = std::env::temp_dir().join(format!("projects-forget-16858-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let global = home.join(".fleet/_global");
        let fab_global = home.join(".fab/_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&fab_global).unwrap();
        // The union reads under this home, never the real one.
        std::fs::write(global.join("settings.json"), json!({"tasks.fab_home": fab_global.display().to_string()}).to_string()).unwrap();
        let row = |id: &str, state: &str| json!({"id": id, "kind": "task", "state": state, "ev": "add", "at": 1_796_150_000.0,
            "by": "alpha", "owner": "seat-a", "title": format!("{id} owed"), "project": "shop", "created": 1_796_150_000.0,
            "touched": 1_796_150_000.0, "rev": 1});
        std::fs::write(global.join("follow.jsonl"), format!("{}\n{}\n{}\n", row("task/25528", "open"), row("task/25529", "open"), row("task/25000", "closed"))).unwrap();
        let layers = Layers {
            projection: global.join("registry.json"),
            authored: fab_global.join("projects.json"),
        };
        std::fs::write(&layers.projection, json!({"projects": {"shop": {"path": home.join("shop").display().to_string()}}}).to_string()).unwrap();
        // The folder is gone: the forget archives the registry row here and names what stays owed.
        let args: Vec<String> = ["forget", "shop", "--apply"].into_iter().map(str::to_owned).collect();
        let answer = forget(&layers, &global, &args, "seat-a");
        let said = answer["notes"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n");
        assert_eq!(answer["rc"], json!(0), "forget must still forget: {answer:?}");
        assert!(said.contains("2 open tasks stay behind: task/25528, task/25529"), "the answer names both open rows: {said}");
        assert!(said.contains("end each with: fleet step ID --abandon WHY"), "the answer says how each is ended: {said}");
        assert!(!layers.rows().unwrap().iter().any(|(n, _)| n == "shop"), "forget still archives the registry row: {answer:?}");
        // The preview names them too and changes nothing.
        let preview_args: Vec<String> = ["forget", "shop", "--list-only"].into_iter().map(str::to_owned).collect();
        let preview = forget(&layers, &global, &preview_args, "seat-a");
        let previewed = preview["notes"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n");
        assert!(previewed.contains("2 open tasks stay behind: task/25528, task/25529"), "the preview names the open rows: {previewed}");
        let refused_args: Vec<String> = ["forget", "--list-only"].into_iter().map(str::to_owned).collect();
        let refusal = forget(&layers, &global, &refused_args, "seat-a");
        let said_refusal = refusal["notes"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n");
        assert_eq!(refusal["rc"], json!(2), "a refusal still refuses: {refusal:?}");
        assert!(!said_refusal.contains("open tasks"), "a refused preview names no rows: {said_refusal}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: refusal: `fleet projects add PATH --trunk NEW` must reach project-setup when overriding an existing declaration, while `--list-only` still refuses
    #[test]
    fn set_up_allows_trunk_override_for_project_setup_while_list_only_refuses() {
        let home = std::env::temp_dir().join(format!("projects-add-14935-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let global = home.join(".fleet/_global");
        let fab_global = home.join(".fab/_global");
        let repo = home.join("shop");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&fab_global).unwrap();
        init_repo(&repo);
        assert!(trunk_git(&repo, &["config", "--local", "fab.trunkRef", "refs/heads/master"], false).ok());
        assert!(trunk_git(&repo, &["config", "--local", "fab.trunkRemote", "origin"], false).ok());
        let layers = Layers {
            projection: global.join("registry.json"),
            authored: fab_global.join("projects.json"),
        };
        let args: Vec<String> = [repo.to_str().unwrap(), "--trunk", "refs/heads/main"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let setup_ans = set_up(&layers, &global, &args, None);
        assert!(
            setup_ans.as_ref().is_some_and(|v| v.get("exec").is_some()),
            "set_up blocked project-setup on explicit --trunk override: {setup_ans:?}"
        );
        let list_only_args: Vec<String> = [repo.to_str().unwrap(), "--trunk", "refs/heads/main", "--list-only"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let list_only = add(&layers, &global, &list_only_args, None, None);
        assert_eq!(list_only.rc, 2, "--list-only must still refuse replacing an existing declaration: {list_only:?}");
        let bad_args: Vec<String> = [repo.to_str().unwrap(), "--trunk", "refs/heads/bad..ref"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(set_up(&layers, &global, &bad_args, None), None, "set_up must still refuse malformed --trunk");
        let _ = std::fs::remove_dir_all(&home);
    }
}
