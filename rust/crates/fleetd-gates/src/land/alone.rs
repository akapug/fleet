//! `fleet land enter` in a project that no engine stands for and no row of land.next.projects names. Its row is made here
//! from what the project has: the registered checkout's remote, branch and hooks, and its own test command (land.gate_cmd).
//! Merging, checking again when main moved, the swap, the log and the undo are fleetd-land's, as for every project.

use super::lander::repogate::{self, Policy};
use super::{git, next};
use fleetd_infra::json::truthy_opt;
use fleetd_land::desk::{self, Desk};
use fleetd_land::kinds::{Answer, Entered, Fault, Place, Project, Proof, Readers};
use fleetd_land::right::{self, Entry, Facts};
use fleetd_land::seams::{Ask, Run};
use fleetd_store::registry_read::{to_json, Registry};
use serde_json::json;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The first word of the one check of such a project: it is no job of fab but the command of this setting.
const GATE: &str = fleetd_land::words::OWN_COMMAND;
/// What finds a broken build before the tests are asked, and what somebody of another family looks at first, each KIND=PATTERN.
/// `fleet projects add` finds and writes all three.
const QUICK: &str = "land.quick_cmd";
const RISKY: &str = "land.risky_paths";
const FETCH: Duration = Duration::from_secs(300);
const NO_HOOK: &str = "no-pre-push";

pub(super) fn is(project: &Project) -> bool {
    project.types.first().is_some_and(|word| word == GATE)
}

fn policy(root: &Path, fleet_home: &Path, fab_home: &Path) -> Result<Option<Policy>, String> {
    repogate::policy_by(root, fleet_home, fab_home, false)
}

/// What this project's settings say under a key of its own; its names must agree on it.
fn own(root: &Path, fleet_home: &Path, fab_home: &Path, key: &str) -> Result<serde_json::Value, String> {
    let mut said: Vec<serde_json::Value> = repogate::registered_settings(root, fleet_home, fab_home, &[key])?.into_iter().map(|(_, doc)| doc[key].clone()).collect();
    said.dedup();
    if said.len() > 1 {
        return Err(format!("projects of this repository disagree on {key}"));
    }
    Ok(said.pop().unwrap_or_default())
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

/// Whether `seat` has a readable front seat record that is neither retired nor archived (in its record or archive book).
fn is_seat_active(global: &Path, seat: &str) -> bool {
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
    let mut dangers = json!({});
    if families(name, facts)?.len() > 1 {
        let mut guard: Vec<String> = gate.tools.iter().flat_map(|tool| [tool.clone(), format!("{tool}/**")]).collect();
        guard.extend(hooks.strip_prefix(root).ok().filter(|own| !own.starts_with(".git")).map(|own| format!("{}/**", own.display())));
        dangers = json!({"guard": guard, "one_way_migration": ["migrations/**", "**/migrations/**"]});
        for word in own(root, fleet_home, facts.fab_home, RISKY).map_err(Fault)?.as_array().into_iter().flatten() {
            let Some((kind, path)) = word.as_str().and_then(|w| w.split_once('=')) else {
                return Err(Fault(format!("project {name}: {RISKY} holds {word}, which is no KIND=PATTERN. Next: fab settings set {RISKY} --drop {word} --project {name} --because TEXT")));
            };
            match dangers[kind].as_array_mut() {
                Some(paths) => paths.push(json!(path)),
                None => dangers[kind] = json!([path]),
            }
        }
    }
    // Git passes over a hook that is not there, and so does this; one that is there and does not run is refused by the push.
    let guard = if hooks.join("pre-push").symlink_metadata().is_ok() { hooks } else { no_hook(fleet_home)? };
    let row = json!({"name": name, "url": entry.url, "trunk": entry.branch, "secrets": [], "types": [GATE, gate.command, asks], "test": [], "parts": [],
        "dangers": dangers, "door_core_ms": 0, "chosen_core_ms": 0, "guard": guard, "joined": "door"});
    serde_json::from_value(row).map_err(|e| Fault(format!("project {name}: {e}")))
}

/// The hooks folder of a project that has no pre-push of its own. The answer says each time that nothing looked.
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

impl ByGate {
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

/// The words without the name of the part that said them first.
fn plain(said: &str) -> &str {
    let said = said.strip_prefix("[fab push-tests] ").unwrap_or(said);
    said.strip_prefix("REFUSED: ").unwrap_or(said)
}

impl Run for ByGate {
    fn run(&self, asks: &[Ask]) -> Vec<Proof> {
        asks.iter().map(|ask| self.one(ask)).collect()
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
            if project.guard.as_ref().is_some_and(|g| g.ends_with(NO_HOOK)) {
                lines.push("this project has no pre-push hook, so nothing looked for secrets in what was pushed".into());
            }
            if !trusted_paths && asks == Asks::Tests {
                if project.dangers.is_empty() {
                    lines.push("no land.gate_trusted_paths is set, so this lane's own copies of the test files ran".into());
                } else {
                    lines.push("no land.gate_trusted_paths is set, so this lane's own copies of the test files ran and edits to test files were not held for a reader".into());
                }
            }
            if project.dangers.is_empty() {
                lines.push(format!("nobody was asked to read it: the seat records of {name}'s team show no second model family"));
            }
            let before = match asks {
                Asks::Tests => "its test command was green before it went in",
                Asks::Quick => "no tests ran, for it has no test command: only its merge and its quick check were good",
                Asks::Merge => "no tests ran, for it has no test command and no quick check: only its merge was good",
            };
            if asks != Asks::Tests {
                lines.push(format!("to give {name} a test command: fleet projects add CHECKOUT --name {name} --test COMMAND --apply"));
            }
            lines.push(format!(
                "landed as {}; no tests run behind it, for no engine stands for {name}: {before}. To undo it: fleet land undo {} WHY. For an engine, which tests behind every landing and takes a bad one out: give {name} its row in {} and its name in {}, then keep fleet-land run {name} running",
                l.place.commit, l.change.0, fleetd_land::project::PROJECTS, fleetd_land::project::ON
            ));
        }
    }
    lines
}
