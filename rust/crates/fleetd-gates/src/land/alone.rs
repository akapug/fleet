//! `fleet land enter` in a project that no engine stands for and no row of land.next.projects names. Its row is made here
//! from what the project has: the registered checkout's remote, branch and hooks, and its own test command (land.gate_cmd).
//! Merging, checking again when main moved, the swap, the log and the undo are fleetd-land's, as for every project.

use super::repogate::{self, Policy};
use super::{git, next};
use crate::commitguard::{git::{show, Repo}, secret};
use fleetd_infra::json::truthy_opt;
use fleetd_land::desk::{self, Desk};
use fleetd_land::kinds::{Answer, Check, Entered, Fault, Oid, Place, Project, Proof, Readers};
use fleetd_land::right::{self, Entry, Facts};
use fleetd_land::seams::{Ask, For, Run};
use fleetd_store::registry_read::{to_json, Registry};
use fleetd_store::settings::{catalog::Catalog, products::Product};
use serde_json::json;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The first word of the one check of such a project: it is no job of fab but the command of this setting.
const GATE: &str = fleetd_land::words::OWN_COMMAND;
/// The look for keys is no command of the project: this process looks ([ByGate::keys]).
const KEYS: &str = "fleet's own look for keys";
/// What finds a broken build before the tests are asked, and what somebody of another family looks at first, each KIND=PATTERN.
/// `fleet projects add` finds and writes all three.
const QUICK: &str = "land.quick_cmd";
const RISKY: &str = "land.risky_paths";
const DANGERS_MODE: &str = "land.dangers_mode";
const FETCH: Duration = Duration::from_secs(300);
const NO_HOOK: &str = "no-pre-push";

pub(super) fn is(project: &Project) -> bool {
    project.types.first().is_some_and(|word| word == GATE)
}

fn policy(root: &Path, fleet_home: &Path, fab_home: &Path) -> Result<Option<Policy>, String> {
    repogate::policy_by(root, fleet_home, fab_home, false)
}

/// What this project's settings say under a key of its own; its names must agree on it.
/// Resolves through the same `Product::fab` settings resolver as `fab settings get` (including `{add, drop}` deltas).
fn own(root: &Path, fleet_home: &Path, fab_home: &Path, key: &str) -> Result<serde_json::Value, String> {
    let mut said: Vec<serde_json::Value> = repogate::registered_settings(root, fleet_home, fab_home, &[key])?.into_iter().map(|(_, doc)| doc[key].clone()).collect();
    said.dedup();
    if said.len() > 1 {
        return Err(format!("projects of this repository disagree on {key}"));
    }
    match said.pop() {
        Some(value) => Ok(value),
        None => Product::fab(fab_home, Some(&fleet_home.join("_global")), Catalog::shipped_fab_arc()).lookup_strict(key, None),
    }
}

/// What a change of such a project is asked.
#[derive(Clone, Copy, PartialEq)]
enum Asks {
    Tests,
    Quick,
    /// Only whether it merges.
    Merge,
}

/// The quick check and then the test command, as one command, and which of them there are.
fn checks(root: &Path, fleet_home: &Path, fab_home: &Path) -> Result<(Policy, Asks), String> {
    let gate = policy(root, fleet_home, fab_home)?;
    let quick = own(root, fleet_home, fab_home, QUICK)?;
    let quick = quick.as_str().map(str::trim).filter(|q| !q.is_empty());
    Ok(match (gate, quick) {
        (Some(gate), None) => (gate, Asks::Tests),
        (Some(gate), Some(quick)) => (Policy { command: format!("(\n{quick}\n) && (\n{}\n)", gate.command), ..gate }, Asks::Tests),
        (None, quick) => {
            let command = quick.unwrap_or("true").to_owned();
            let asks = if quick.is_some() { Asks::Quick } else { Asks::Merge };
            (Policy { project: String::new(), command, budget_s: 2400, cores: 24, input: String::new(), tools: Vec::new(), tools_sha: String::new() }, asks)
        }
    })
}

fn asks_of(project: &Project) -> Asks {
    match project.types.get(2).map(String::as_str) {
        Some("quick") => Asks::Quick,
        Some("merge") => Asks::Merge,
        _ => Asks::Tests,
    }
}

/// What stood before a change that this row let through, in words for who has never seen Fleet.
pub(super) fn what_ran(project: &Project) -> &'static str {
    match asks_of(project) {
        Asks::Tests => "the project's tests: passed",
        Asks::Quick => "the project's quick check: passed; it has no test command",
        Asks::Merge => "it merges cleanly; the project has no test command and no quick check",
    }
}

/// Whether this row names a command of the project's at all.
pub(super) fn has_command(project: &Project) -> bool {
    asks_of(project) != Asks::Merge
}

/// Whether the project declares pinned `land.gate_trusted_paths`.
pub(super) fn has_trusted_paths(root: &Path, fleet_home: &Path, fab_home: &Path) -> bool {
    policy(root, fleet_home, fab_home).ok().flatten().is_some_and(|p| !p.tools.is_empty())
}

/// Whether `seat` has a standing (non-ended) record in `<global>/.state/seat-archive/<seat>.json`.
fn is_archived_in_book(global: &Path, seat: &str) -> bool {
    let path = global.join(".state/seat-archive").join(format!("{}.json", seat.to_lowercase()));
    // fail-open-allow: a missing or unreadable archive file is not a standing archive
    let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) else { return false };
    let Ok(serde_json::Value::Object(doc)) = serde_json::from_slice(&raw) else { return false };
    matches!(doc.get("ended"), None | Some(serde_json::Value::Null))
}

/// `seat`'s front seat record (`fleetd-front/seats/<seat>.json`), or None when it is not there or does not read.
pub(super) fn seat_record(global: &Path, seat: &str) -> Option<serde_json::Value> {
    let path = global.join("fleetd-front/seats").join(format!("{seat}.json"));
    // fail-open-allow: an unreadable or non-JSON seat file names no record.
    let (raw, _) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Whether `seat` has a readable front seat record that is neither retired nor archived (in its record or archive book).
pub(super) fn is_seat_active(global: &Path, seat: &str) -> bool {
    if seat.is_empty() || seat.starts_with('.') || seat.contains('/') {
        return false;
    }
    if is_archived_in_book(global, seat) {
        return false;
    }
    let path = global.join("fleetd-front/seats").join(format!("{seat}.json"));
    // fail-open-allow: an unreadable or non-JSON seat file names no active seat
    let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false) else { return false };
    let Ok(rec) = serde_json::from_slice::<serde_json::Value>(&raw) else { return false };
    !(truthy_opt(rec.get("retired")) || truthy_opt(rec.get("archived")))
}

/// The seats at work here with the model family their records show: those of this project's team and, unless `team` alone is
/// meant, those whose own record names it. One of no known family is left out, and so is an archived or retired seat.
pub(super) fn seats_of(name: &str, team: bool, facts: &Facts) -> Result<Vec<(String, String)>, Fault> {
    let registry = Registry::new(&facts.global.join("registry.json"), &facts.fab_home.join("_global/registry-authored.json")).map_err(Fault)?;
    let projects = to_json(&registry.fold().map_err(|e| Fault(e.0))?.projects);
    let members = projects[name]["team"]["members"].as_array().cloned().unwrap_or_default();
    let mut seats: BTreeSet<String> = members.iter().filter_map(|m| m["seat"].as_str().map(str::to_owned)).collect();
    let seats_dir = facts.global.join("fleetd-front/seats");
    if let Some(entries) = std::fs::read_dir(&seats_dir).ok().filter(|_| !team) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(file_str) = file_name.to_str() else { continue };
            if file_str.starts_with('.') {
                continue;
            }
            let Some(seat_name) = file_str.strip_suffix(".json") else { continue };
            // fail-open-allow: an unreadable or non-JSON seat file names no active family
            let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&entry.path(), 1 << 20, false) else { continue };
            let Ok(rec) = serde_json::from_slice::<serde_json::Value>(&raw) else { continue };
            if rec["project"].as_str().map(str::trim) == Some(name) {
                seats.insert(seat_name.to_owned());
            }
        }
    }
    Ok(seats
        .iter()
        .filter(|seat| is_seat_active(facts.global, seat))
        .filter_map(|seat| Some((seat.clone(), right::family_of(seat, facts)?.to_lowercase())))
        .filter(|(_, f)| f != fleetd_land::readers::UNKNOWN)
        .collect())
}

/// The model families of those seats.
fn families(name: &str, facts: &Facts) -> Result<BTreeSet<String>, Fault> {
    Ok(seats_of(name, false, facts)?.into_iter().map(|(_, family)| family).collect())
}

/// Whether nobody of a second model family is there to read a change first.
pub(super) fn lone(name: &str, facts: &Facts) -> Result<bool, Fault> {
    Ok(families(name, facts)?.len() < 2)
}

/// The seats that this project lets read a change of it.
pub(super) fn may_read(project: &Project, facts: &Facts) -> Result<Vec<(String, String)>, Fault> {
    seats_of(&project.name, project.readers == Readers::Team, facts)
}

/// The row of a project that nobody wrote one for.
pub(super) fn project(name: &str, entry: &Entry, fleet_home: &Path, facts: &Facts) -> Result<Project, Fault> {
    let root = &entry.root;
    let (gate, asks) = checks(root, fleet_home, facts.fab_home).map_err(Fault)?;
    let asks = match asks {
        Asks::Tests => "tests",
        Asks::Quick => "quick",
        Asks::Merge => "merge",
    };
    let ran = git::run(root, &["rev-parse", "--path-format=absolute", "--git-path", "hooks"], FETCH, &[]);
    if !ran.ok() {
        return Err(Fault(format!("{}: its hooks are not known: {}. Next: git -C {0} rev-parse --git-path hooks", root.display(), ran.said(200))));
    }
    let hooks = PathBuf::from(ran.out.trim());
    // Held for a second family, or where there is none for a person's yes (yes.rs).
    let mut guard: Vec<String> = gate.tools.iter().flat_map(|tool| [tool.clone(), format!("{tool}/**")]).collect();
    guard.extend(hooks.strip_prefix(root).ok().filter(|own| !own.starts_with(".git")).map(|own| format!("{}/**", own.display())));
    // What it names passes the look for keys.
    guard.push(secret::ADMIT_FILE.into());
    let mut dangers = json!({"guard": guard, "one_way_migration": ["migrations/**", "**/migrations/**"]});
    let risky_next = format!("Next: fab settings set {RISKY} KIND=PATTERN --replace --project {name} --because TEXT (or fab settings revert {RISKY} --project {name} --because TEXT)");
    let risky = own(root, fleet_home, facts.fab_home, RISKY).map_err(|why| Fault(format!("{why}. {risky_next}")))?;
    let Some(words) = risky.as_array() else {
        return Err(Fault(format!("project {name}: {RISKY} holds {risky}, which is neither a list nor a valid add/drop delta. {risky_next}")));
    };
    for word in words {
        let Some((kind, path)) = word.as_str().and_then(|w| w.split_once('=')) else {
            return Err(Fault(format!("project {name}: {RISKY} holds {word}, which is no KIND=PATTERN. Next: fab settings set {RISKY} --drop {word} --project {name} --because TEXT")));
        };
        match dangers[kind].as_array_mut() {
            Some(paths) => paths.push(json!(path)),
            None => dangers[kind] = json!([path]),
        }
    }
    // Git passes over a hook that is not there, and so does this; one that is there and does not run is refused by the push.
    let guard = if hooks.join("pre-push").symlink_metadata().is_ok() { hooks } else { no_hook(fleet_home)? };
    let dangers_mode = own(root, fleet_home, facts.fab_home, DANGERS_MODE)
        .map_err(Fault)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("flag")
        .to_owned();
    let row = json!({"name": name, "url": entry.url, "trunk": entry.branch, "secrets": [KEYS], "types": [GATE, gate.command, asks], "test": [], "parts": [],
        "dangers": dangers, "dangers_mode": dangers_mode, "door_core_ms": 0, "chosen_core_ms": 0, "guard": guard, "joined": "door"});
    serde_json::from_value(row).map_err(|e| Fault(format!("project {name}: {e}")))
}

/// Encodes `@` and `{` so `project::command` never expands `{name}`, `{part}`, `{commit}`, `{parent}`, or `{program}` inside a user's command.
fn literal(command: &str) -> String {
    command.replace('@', "@a").replace('{', "@b")
}

/// Runs a project's quick command as typed under `bash -c` with stdin closed.
const MADE_TYPES: &str = r#"c=${1//@b/{}; c=${c//@a/@}
exec bash -c "$c" </dev/null"#;

/// Runs a project's one test command under `bash -c`, sanitizing any `{"test"` lines it prints so child output cannot spoof a pass.
const MADE_TEST: &str = r#"c=${1//@b/{}; c=${c//@a/@}
bash -c "$c" </dev/null 2>&1 | sed 's/{"test"/{ "test"/g'
rc=${PIPESTATUS[0]}
[ "$rc" -eq 0 ] && printf '\n%s}\n' "$2"
exit "$rc""#;

/// Lists the one test of a project that brought no lister: its whole test command. Arguments: the encoded command, the test's name as
/// JSON, then as `--run N FILE`, which FILE names no other test than that one.
const ONE_TEST: &str = r#"c=${1//@b/{}; c=${c//@a/@}
row="{\"test\":$2"
[ "$3" = --run ] || { printf '\n%s}\n' "$row"; exit 0; }
n=$4
while [ "$n" -gt 0 ]; do n=$((n-1)); bash -c "$c" </dev/null 2>&1 | sed 's/{"test"/{ "test"/g'; if [ "${PIPESTATUS[0]}" -eq 0 ]; then ok=true; else ok=false; fi; printf '\n%s,"passed":%s}\n' "$row" "$ok"; done"#;

/// The row an engine stands by where nobody wrote one: that of [project], with its commands as jobs. Its tests behind main
/// are the project's one test command as ONE test. With it: how long that command may run.
pub(super) fn engine_project(name: &str, entry: &Entry, fleet_home: &Path, facts: &Facts) -> Result<(Project, u64), Fault> {
    let root = &entry.root;
    let Some(gate) = policy(root, fleet_home, facts.fab_home).map_err(Fault)? else {
        return Err(Fault(format!("{name} has no test command, so an engine would have nothing to test behind main. Next: fleet projects add {} --name {name} --test COMMAND --apply", root.display())));
    };
    let quick = own(root, fleet_home, facts.fab_home, QUICK).map_err(Fault)?;
    let quick = quick.as_str().map(str::trim).filter(|q| !q.is_empty());
    // Its jobs know neither the project's folder nor that name, and each change would be red for it.
    if let Some((key, _)) = [("land.gate_cmd", gate.command.as_str()), (QUICK, quick.unwrap_or_default())].into_iter().find(|(_, command)| command.contains("LAND_HEAD")) {
        return Err(Fault(format!("{key} of {name} sends a job of its own for the commit in LAND_HEAD, and a landing engine sends that job itself. Next: give it the plain commands: fleet projects add {} --name {name} --test COMMAND --quick COMMAND --apply", root.display())));
    }
    let mut made = project(name, entry, fleet_home, facts)?;
    let id = json!([name, "tests", "all"]).to_string();
    let passed = [r#"{"test":"#, &id, r#","passed":true"#].concat();
    let gate_lit = literal(&gate.command);
    let words = |all: &[&str]| all.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
    made.secrets = words(&[KEYS]);
    made.types = quick.map(|q| words(&["bash", "-c", MADE_TYPES, "types", &literal(q)])).unwrap_or_default();
    made.test = words(&["bash", "-c", MADE_TEST, "test", &gate_lit, &passed]);
    made.tests = words(&["bash", "-c", ONE_TEST, "tests", &gate_lit, &id]);
    made.proof = passed;
    made.joined = Default::default();
    (made.door_core_ms, made.chosen_core_ms) = (60_000, 60_000);
    Ok((made, gate.budget_s.saturating_mul(1000) as u64))
}

/// Whether the look for keys of this project is this process's own, no command of the project.
pub(super) fn keys_here(project: &Project) -> bool {
    project.secrets.first().is_some_and(|word| word == KEYS)
}

/// That look, of a change whose commits are in this engine's store (or a lane on `--dry`).
pub(super) fn look_for_keys(store: &Path, fleet_home: &Path, fab_home: &Path, ask: &Ask) -> Proof {
    // An engine store lives under <fleet_home>/_global/land/<name>; a dry look runs in the lane (which may be a git worktree whose `.git` is a file) and keeps its words inside its resolved git-dir, not beside the lane.
    let kept = if !fleet_home.as_os_str().is_empty() && store.starts_with(fleet_home.join(desk::DIR)) {
        store.to_owned()
    } else {
        let ran = git::run(store, &["rev-parse", "--path-format=absolute", "--git-dir"], FETCH, &[]);
        if ran.ok() && !ran.out.trim().is_empty() {
            PathBuf::from(ran.out.trim()).join("land-dry")
        } else {
            store.join(".git/land-dry")
        }
    };
    let fab_home = if fab_home.as_os_str().is_empty() { fleetd_infra::fabhome::beside(fleet_home) } else { fab_home.to_owned() };
    let by = ByGate { root: store.to_owned(), store: kept, fleet_home: fleet_home.to_owned(), fab_home, url: String::new() };
    by.keys(ask)
}

/// The hooks folder of a project that has no pre-push of its own.
fn no_hook(fleet_home: &Path) -> Result<PathBuf, Fault> {
    let dir = fleet_home.join(desk::DIR).join(NO_HOOK);
    let hook = dir.join("pre-push");
    let made = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&hook, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
    };
    if !hook.exists() {
        made().map_err(|e| Fault(format!("{}: {e}", hook.display())))?;
    }
    Ok(dir)
}

/// Runs the project's test command on exactly the commit asked about, in this process and on this machine.
pub(super) struct ByGate {
    pub root: PathBuf,
    /// Where the commit is, if the checkout has it not: the door merges in a store of its own.
    pub store: PathBuf,
    pub fleet_home: PathBuf,
    pub fab_home: PathBuf,
    pub url: String,
}

/// What the look for keys said of a change, by the tree it was seen in: its answer stands for that tree, and a second try to
/// enter, after its reader's yes, merges to another commit of it.
pub(super) fn looked(store: &Path, tree: &Oid) -> PathBuf {
    store.with_extension("gate").join(format!("{tree}.keys.txt"))
}

/// Message and file scans use the same configured shapes, or the shipped defaults.
pub(super) fn key_shapes(fab_home: &Path) -> Vec<(String, fleetd_infra::regex::Regex)> {
    let set = super::shared::override_doc(fab_home);
    set.get(fleetd_infra::regex::SECRET_PATTERNS_KEY).and_then(|v| fleetd_infra::regex::secret_patterns(v.as_str()?).ok()).unwrap_or_else(fleetd_infra::regex::secret_patterns_default) // fail-open-allow: the shipped shapes still look
}

impl ByGate {
    /// The look for keys in all that the commits of a change add. What goes out of main adds nothing that main has not had.
    fn keys(&self, ask: &Ask) -> Proof {
        let began = next::proof(ask, Answer::Passed);
        let looked = if ask.why == For::Out { Ok((true, String::new())) } else { self.look(&ask.place) };
        let (answer, said) = match looked {
            Ok((true, said)) => (Answer::Passed, said),
            Ok((false, said)) => (Answer::Failed, said),
            Err(why) => (Answer::NotAnswered(format!("the look for keys did not end: {why}")), why),
        };
        let kept = looked_at(&self.store, &ask.place.tree, &said);
        Proof { answer, runner: KEYS.into(), job: kept.unwrap_or_default(), ended_ms: next::proof(ask, Answer::Passed).ended_ms, ..began }
    }

    /// Whether nothing was found, and the lines that say so or name each place. The text that was found is in none of them.
    fn look(&self, place: &Place) -> Result<(bool, String), String> {
        let there = git::run(&self.root, &["cat-file", "-e", &format!("{}^{{commit}}", place.commit)], FETCH, &[]).ok();
        let repo = Repo::at(if there { &self.root } else { &self.store });
        let shapes = key_shapes(&self.fab_home);
        let (found, notes) = secret::look(&repo, place.parent.as_str(), place.commit.as_str(), &shapes)?;
        let at = |a: &secret::Added| format!("{} line {} looks like a key ({}), in commit {}", show(&a.path), a.line, a.label, &a.commit[..12]);
        let (let_in, keys): (Vec<_>, Vec<_>) = found.iter().partition(|a| a.admitted.is_some());
        let notes = notes.into_iter().map(|n| format!("  {n}"));
        if !keys.is_empty() {
            return Ok((false, keys.into_iter().map(|a| format!("  {}; its line id is {}", at(a), a.id)).chain(notes).collect::<Vec<_>>().join("\n")));
        }
        let mut said = vec![format!("looked for keys in every line it adds ({} shapes) and found none", shapes.len())];
        if !let_in.is_empty() {
            said = vec![format!("looked for keys in every line it adds ({} shapes) and found only what {} lets through:", shapes.len(), secret::ADMIT_FILE)];
            said.extend(let_in.into_iter().filter_map(|a| Some(format!("  {}; line {} there says: {}", at(a), a.admitted.as_ref()?.0, show(a.admitted.as_ref()?.1.as_bytes())))));
        }
        said.extend(notes);
        Ok((true, said.join("\n")))
    }

    fn gate(&self, place: &Place) -> Result<String, repogate::No> {
        let commit = place.commit.as_str();
        // The command may name the commit to fab, which sends it from the project's checkout.
        if !git::run(&self.root, &["cat-file", "-e", &format!("{commit}^{{commit}}")], FETCH, &[]).ok() {
            let store = self.store.display().to_string();
            let ran = git::run(&self.root, &["-c", "protocol.version=2", "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--no-auto-gc", &store, commit], FETCH, &[]);
            if !ran.ok() {
                return Err(format!("{commit} did not come into {}: {}", self.root.display(), ran.said(300)).into());
            }
        }
        let (gate, _) = checks(&self.root, &self.fleet_home, &self.fab_home)?;
        repogate::run_gate_said(&self.root, &self.fab_home, &self.url, place.parent.as_str(), commit, place.tree.as_str(), &gate)
    }

    fn one(&self, ask: &Ask) -> Proof {
        let began = next::proof(ask, Answer::Passed);
        let (answer, said) = match self.gate(&ask.place) {
            Ok(said) => (Answer::Passed, said),
            Err(no) if repogate::judged_red(&no.line) => (Answer::Failed, if no.out.trim().is_empty() { no.line } else { no.out }),
            Err(no) => (Answer::NotAnswered(plain(&no.line).to_owned()), no.line),
        };
        let kept = self.store.with_extension("gate").join(format!("{}.txt", ask.place.commit));
        let kept_it = kept.parent().is_some_and(|dir| std::fs::create_dir_all(dir).is_ok()) && std::fs::write(&kept, plain(&said)).is_ok();
        Proof { answer, runner: GATE.into(), job: if kept_it { kept.display().to_string() } else { String::new() }, ended_ms: next::proof(ask, Answer::Passed).ended_ms, ..began }
    }
}

/// Keeps the words of a look, and names their file.
fn looked_at(store: &Path, tree: &Oid, said: &str) -> Option<String> {
    let at = looked(store, tree);
    // fail-open-allow: the answer stands without its words, and is then said without a place
    std::fs::create_dir_all(at.parent()?).ok()?;
    std::fs::write(&at, said).ok()?;
    Some(at.display().to_string())
}

/// The words without the name of the part that said them first.
fn plain(said: &str) -> &str {
    let said = said.strip_prefix("[fab push-tests] ").unwrap_or(said);
    said.strip_prefix("REFUSED: ").unwrap_or(said)
}

impl Run for ByGate {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        // A commit with a key in it is sent nowhere, so its tests wait for that look; it stands first in what is asked.
        let mut held = None;
        let one = |ask: &Ask| match &held {
            Some(why) => next::proof(ask, Answer::NotAnswered(String::clone(why))),
            None if ask.check == Check::Secrets => {
                let looked = self.keys(ask);
                held = match &looked.answer {
                    Answer::Passed => None,
                    Answer::Failed => Some("a key was found first".into()),
                    Answer::NotAnswered(why) => Some(why.clone()),
                };
                looked
            }
            None => self.one(ask),
        };
        asks.iter().map(one).collect()
    }
    fn one_place(&self) -> bool {
        true
    }
}

/// Lets go of the project's log when an answer is out, so that an engine can stand up for it.
pub(super) struct Leaves<'a>(pub &'a Desk, pub &'a Project);

impl Drop for Leaves<'_> {
    fn drop(&mut self) {
        if is(self.1) {
            self.0.leave(&self.1.name);
        }
    }
}

/// The door's answer in the words of a project without an engine.
pub(super) fn said(project: &Project, entered: &Entered, trusted_paths: bool, mut lines: Vec<String>) -> Vec<String> {
    let name = &project.name;
    let asks = asks_of(project);
    match entered {
        Entered::Refused(_) => {
            for line in &mut lines {
                let red = if asks == Asks::Tests { "the project's test command is red" } else { "the project's quick check is red" };
                *line = line.replace("the project's test command is red", red).replace(": then it goes in by itself", ", and then its author enters it again");
            }
        }
        Entered::Landed(l) => {
            if !trusted_paths && asks == Asks::Tests {
                lines.push("no land.gate_trusted_paths is set, so this lane's own copies of the test files ran and edits to test files were not held for a reader".into());
            }
            let before = match asks {
                Asks::Tests => "your tests ran before it went in, and they are green",
                Asks::Quick => "no tests ran, for it has no test command: only its merge and its quick check were good",
                Asks::Merge => "no tests ran, for it has no test command and no quick check: only its merge was good",
            };
            if asks != Asks::Tests {
                lines.push(format!("to give {name} a test command: fleet projects add CHECKOUT --name {name} --test COMMAND --apply"));
            }
            lines.insert(lines.len().min(1), before.into());
            lines.push(format!(
                "landed as {}; no tests run behind it, for no engine stands for {name}. To undo it: fleet land undo {} WHY. For tests behind main, which take a bad change out by themselves: fleet projects add CHECKOUT --name {name} --tests behind --apply",
                l.place.commit, l.change.0
            ));
        }
    }
    lines
}
