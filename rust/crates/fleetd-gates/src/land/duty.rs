//! Duty 4's land service as the front serves it: the `land`, `gate`, and `landproj` verbs of `cli.run`.
//!
//! Changes enter main through `fleet land enter` (`next.rs`, `stand.rs`, `alone.rs`) and come back out through
//! `fleet land undo`. The old batching lander (`fleet land --apply`, `revert`, `withdraw`, `batch`, `check`, `on-main`,
//! `adopt`) has been removed; those spellings refuse with the live replacement (`fleet land enter`, `fleet land undo`,
//! `fleet land may`, `fleet land danger`).

use super::lead;
use super::meter::{self, Meter, MeterArgs};
use super::ports::{ActClose, RoomPost, TaskDoor};
use super::shared::{
    announce_exit, override_doc, project_root, shell_quote, state_dir_path, trunk_of, RC_REFUSED, RC_USAGE,
};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::{Map, Value};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Usage text for `fleet land`.
const USAGE: &str = "usage: %s where SHA|LANE...   (is it on main, live, taken out, tested)\n       %s enter [--request N] [--because REASON]\n       %s answer ID WORDS|--stdin\n       %s undo NAME WHY\n       %s giveup LANE WHY\n       %s round [--repo DIR]\n       %s read SHA [WORDS | --fix COMMIT WHY | --no [--not-live] WHY]\n       %s yes SHA\n       %s unread\n       %s heads\n       %s may [FOLDER]\n       %s danger PROJECT.json PATH...\n       %s out REPO.json CHANGE [LOG]\n       %s meter [--json] [--repo DIR]\n       %s lease pass|release ...\n       %s export-check [COMMIT [WAIT_S]] [--base SHA] [--checked | --part=graph]\nSays where a change stands (`where`), puts committed work on main (`enter`), answers on a request where people keep main (`answer`), takes a landing out (`undo`), gives up a refused lane (`giveup`), starts the next behind-main round now (`round`), records or holds cross-family reads (`read`, `yes`, `unread`), checks permissions or risk (`may`, `danger`, `out`), or reads the land meter (`meter`).";

/// Flags that only belonged to the removed plain `fleet land [--apply]` command.
const OLD_PLAIN_FLAGS: [&str; 6] = ["--apply", "--repo", "--fix", "--via-fabd", "--json", "--past-jam"];

fn usage_refusal(text: String, spelling: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: vec![text, announce_exit(RC_USAGE, spelling)], rc: RC_USAGE }
}

fn removed_refusal(what: &str, replacement: &str, spelling: &str) -> CliAnswer {
    CliAnswer {
        lines: Vec::new(),
        notes: vec![
            format!("{what}: the old lander has been removed; use {replacement} instead"),
            announce_exit(RC_REFUSED, spelling),
        ],
        rc: RC_REFUSED,
    }
}

/// The fleet home and fab home of the front over `global`: the fleet home its parent (unwrapping an explicit
/// `<fleet home>/_global/fleetd-front` state root just as `fleetd-front` `listen::home_from_global` does), the fab home
/// the one rule beside it (`fleetd_infra::fabhome::beside`: FAB_HOME of the front's environment, else `<HOME>/.fab` for
/// `<HOME>/.fleet`, else the fleet home).
pub fn homes(global: &Path) -> (PathBuf, PathBuf) {
    homes_with(global, &fleetd_infra::fabhome::process_env)
}

fn homes_with(global: &Path, env: &dyn Fn(&str) -> Option<String>) -> (PathBuf, PathBuf) {
    let fleet_home = match global.file_name().and_then(|n| n.to_str()) {
        Some("fleetd-front") if global.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("_global") => {
            global.parent().and_then(Path::parent)
        }
        _ => global.parent(),
    }
    .map(Path::to_owned)
    .unwrap_or_else(|| global.to_owned());
    let fab_home = fleetd_infra::fabhome::beside_in(&fleet_home, env);
    (fleet_home, fab_home)
}

pub fn usage(spelling: &str) -> String {
    USAGE.replace("%s", spelling)
}

/// The front's lookup of an already-proved project/repository pair in its operator registry: None when it binds none.
pub(super) type RepoBinding = dyn Fn(&str, &str) -> Result<Option<PathBuf>, Refusal> + Send + Sync;

type EstatePair = dyn Fn(&str, &str) -> bool + Send + Sync;

struct BoundLane {
    lane: PathBuf,
}

impl BoundLane {
    fn open(lane: PathBuf) -> Self {
        Self { lane }
    }
}

type LaneCheck<'a> = dyn Fn(PathBuf) -> Result<BoundLane, CliAnswer> + 'a;

/// What a served caller with no operator-bound repository is told by a verb that writes or runs in its lane.
const UNBOUND: &str = "UNKNOWN: canonical land project/repository binding absent for this caller (the front's operator registry-bindings.json binds no repository to its project and repository ids), so no verb that writes or runs in a lane is served to it (an install of one project binds it with `fleet projects add <checkout> --apply`, then a restart of the server: `systemctl --user restart` with the login service's unit name, or `fleetd --registry-binding-home <checkout>` by hand); `fleet land enter` works in any project whose team names you, and `fleet land meter` answers from the measured checkout";

const LANDPROJ_USAGE: &str = "usage: fleet landproj [--tick | --force | --status] [--json]\n  Whether fleet's land view is current: fleetd's land meter folds every land and keeper verdict on the kernel's own\n  clock (every 120 s), so --tick and --force write nothing and report its last pass; --status prints OK or\n  UNKNOWN with its age against 600 s. `fleet land meter` has the numbers.";
const LANDPROJ_FLAGS: [&str; 5] = ["--tick", "--force", "--status", "--json", "--install-timer"];
const LANDPROJ_NO_TIMER: &str = "fleet landproj --install-timer: fleetd's kernel folds every land on its own clock (every 120 s); there is no projection timer to install";
const LANDPROJ_TIMER_WORDS: &str = "none: fleetd's kernel runs the land meter every 120 s";

fn auth_denied() -> Refusal { Refusal::with("AUTH_DENIED", "the request's identity or actor/project/repository scope is not authorized; use your own already-authorized session for that scope, or ask its administrator") }

/// Resolve the attested pair against the front's operator bindings, never against cwd, seat or request fields: None when
/// the caller names no pair or the front binds none to it (an unbound caller), Err when the binding does not read.
fn caller_root(caller: &Value, resolve: Option<&RepoBinding>) -> Result<Option<PathBuf>, Refusal> {
    let id = |key| caller.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    match (resolve, id("project_id"), id("repo_id")) {
        (Some(resolve), Some(project), Some(repo)) => resolve(project, repo),
        _ => Ok(None),
    }
}

/// Verify the exact path handed to the lander, including `--repo`. A matching remote, object store alternates,
/// or a pathname below the bound checkout does not make another checkout part of this repository.
fn bound_lane(root: &Path, where_: &Path) -> Result<PathBuf, Refusal> {
    use std::os::unix::ffi::OsStrExt;
    let unavailable = || Refusal::with("land_custody_state", "ValueError: UNKNOWN: canonical land checkout unavailable");
    let lane = std::fs::canonicalize(where_).map_err(|_| auth_denied())?;
    let root = std::fs::canonicalize(root).map_err(|_| unavailable())?;
    let top = super::shared::checkout_root(&lane).ok_or_else(auth_denied)?;
    let scoped = super::shared::common_gitdir(&root)
        .and_then(|dir| std::fs::canonicalize(dir).ok()).filter(|dir| dir.is_dir()).ok_or_else(unavailable)?;
    // Ask bounded Git, with repository selection scrubbed, how it will discover this untrusted worktree.
    let (rc, out, _) = super::git::run_bytes(
        &lane, &["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir", "--absolute-git-dir"],
        Duration::from_secs(10), &[], None,
    );
    let prefix = [top.as_os_str().as_bytes(), b"\n", scoped.as_os_str().as_bytes(), b"\n"].concat();
    let admin = out.strip_prefix(prefix.as_slice()).and_then(|p| p.strip_suffix(b"\n"))
        .map(|p| Path::new(OsStr::from_bytes(p))).filter(|p| p.is_absolute());
    if rc != 0 || !admin.is_some_and(|dir| top == root || scoped == top.join(".git") || registered_worktree(&top, &scoped, dir)) {
        return Err(auth_denied());
    }
    Ok(lane)
}

/// A forwarded `.git` pointer is not a linked worktree unless Git's own registration points back.
fn registered_worktree(top: &Path, common: &Path, admin: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if admin.parent() != Some(common.join("worktrees").as_path()) { return false; }
    // A Git pointer needs at most a pathname plus its line terminator, not an unbounded read.
    let Ok((link, _)) = fleetd_infra::fs::read_no_follow(&admin.join("gitdir"), 8192, false) else { return false };
    let Some(link) = link.strip_suffix(b"\n") else { return false };
    let dot = admin.join(OsStr::from_bytes(link));
    dot.file_name().is_some_and(|name| name == ".git")
        && dot.parent().and_then(|p| std::fs::canonicalize(p).ok()).as_deref() == Some(top)
}

/// One lane refusal as the CLI says it.
fn refused(reason: &str, detail: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: vec![format!("fleet land: {reason}: {detail}")], rc: 1 }
}

/// The land service as a duty: verb `land`.
pub struct LandDuty {
    fleet_home: PathBuf,
    fab_home: PathBuf,
    tasks: Option<Arc<dyn TaskDoor>>,
    pub(super) room_post: Option<Arc<dyn RoomPost>>,
    act_close: Option<Arc<dyn ActClose>>,
    pub(super) holds: Option<Arc<super::ports::Holds>>,
    claims_root: PathBuf,
    git_env: Arc<[(String, String)]>,
    env_overrides: Arc<[(String, Option<String>)]>,
    meter: Meter,
    repo_binding: Option<Arc<RepoBinding>>,
    /// Whether a proved pair is the one this front's own store has (no other estate's, and none issued for one repository).
    estate_pair: Option<Box<EstatePair>>,
    /// The release tree the measured checkout is found from (escalation `measured_repo`): what `meter`
    /// reads for a served caller the operator bindings name no repository for.
    release_tree: Option<PathBuf>,
    /// Landing logs and stores, and an optional job client instead of the release's own.
    pub(super) desk: fleetd_land::desk::Desk,
    pub(super) fab: Option<PathBuf>,
    /// Signs the orders for a project that a process of its own stands for.
    pub(super) seal: Option<Arc<super::stand::Seal>>,
    /// A test takes a pull request in this process, where no engine stands. Never so in a release.
    pub(super) requests_here: bool,
    /// Settled `FileStamp` and error/unowned-head cooldown cache for `tell_new_dead_parts`.
    pub(super) dead_parts_gate: std::sync::Mutex<super::next::DeadPartsGate>,
    /// The landings, by key, whose author has heard them while the helper that handed them in has not yet.
    pub(super) author_heard: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The landings, by key, whose helper has heard them. The heard file is taken on that pass, so a later
    /// pass would offer the line again unless this set still says the helper heard it.
    pub(super) helper_heard: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The engines this fleetd keeps, by project (keeper.rs).
    pub(super) engines: std::sync::Mutex<std::collections::BTreeMap<String, super::keeper::Engine>>,
}

impl LandDuty {
    pub fn new(global: &Path) -> LandDuty {
        let (fleet_home, fab_home) = homes(global);
        Self::with_homes(&fleet_home, &fab_home)
    }

    /// The service over an explicit fleet home and fab home.
    pub fn with_homes(fleet_home: &Path, fab_home: &Path) -> LandDuty {
        Self::with_client(fleet_home, fab_home, None)
    }

    /// Substitute the job client, not the door that checks policy at the push.
    pub fn with_client(fleet_home: &Path, fab_home: &Path, fab: Option<PathBuf>) -> LandDuty {
        let desk = fleetd_land::desk::Desk::new(fleet_home);
        LandDuty {
            fleet_home: fleet_home.to_owned(),
            fab_home: fab_home.to_owned(),
            tasks: None,
            room_post: None,
            act_close: None,
            holds: None,
            claims_root: fleet_home.join("_global"),
            git_env: Arc::from([]),
            env_overrides: Arc::from([]),
            meter: Meter::new(fleet_home, fab_home),
            repo_binding: None,
            estate_pair: None,
            release_tree: None,
            desk,
            fab,
            seal: None,
            requests_here: false,
            dead_parts_gate: std::sync::Mutex::default(),
            author_heard: std::sync::Mutex::default(),
            helper_heard: std::sync::Mutex::default(),
            engines: std::sync::Mutex::default(),
        }
        .with_git_env(&[])
        .with_env(&[])
    }

    pub(crate) fn fleet_home(&self) -> &Path {
        &self.fleet_home
    }

    pub(crate) fn fab_home(&self) -> &Path {
        &self.fab_home
    }

    pub(crate) fn tasks(&self) -> Option<&Arc<dyn TaskDoor>> {
        self.tasks.as_ref()
    }

    pub(crate) fn claims_file(&self) -> Result<PathBuf, String> {
        fleetd_infra::claimsbook::path(&self.claims_root)
    }

    pub(crate) fn env_var(&self, name: &str) -> Option<String> {
        if let Some((_, val)) = self.env_overrides.iter().rev().find(|(k, _)| k == name) {
            return val.clone();
        }
        std::env::var(name).ok()
    }

    pub(crate) fn project_state_dir(&self, where_: &Path) -> PathBuf {
        super::git::with_env(&self.git_env, || state_dir_path(&self.fab_home, &self.fleet_home, &project_root(where_)))
    }

    pub(in crate::land) fn room(&self, root: &Path) -> Result<String, String> {
        lead::room_of(&self.fleet_home, &self.fab_home, root)
    }

    pub(in crate::land) fn tell_room(&self, root: &Path, text: &str, key: &str) -> Result<String, String> {
        lead::tell_room(&self.fleet_home, &self.fab_home, self.room_post.as_ref(), root, text, key)
    }

    pub(in crate::land) fn tell_read(&self, root: &Path, text: &str) -> Result<String, String> {
        lead::tell_read(&self.fleet_home, &self.fab_home, self.room_post.as_ref(), root, text)
    }

    pub(in crate::land) fn tell_lane(&self, seat: &str, text: &str, key: &str) -> Result<String, String> {
        lead::tell_lane(self.room_post.as_ref(), seat, text, key)
    }

    pub(in crate::land) fn close_acts(&self, room: &str, project: &str, lane: &str, sha: &str, by: &str) -> Result<(), String> {
        match &self.act_close {
            Some(close) => close.close(room, project, lane, sha, by),
            None => Ok(()),
        }
    }

    pub(in crate::land) fn close_reds(&self, room: &str, project: &str, green: &super::ports::GreenHeads) -> Result<(), String> {
        match &self.act_close {
            Some(close) => close.close_reds(room, project, green),
            None => Ok(()),
        }
    }

    pub(in crate::land) fn close_reads(&self, room: &str, seat: &str, sha: &str) -> Result<(), String> {
        match &self.act_close {
            Some(close) => close.close_reads(room, seat, sha),
            None => Ok(()),
        }
    }

    /// Extra environment variables applied to every git child spawned by this service.
    pub fn with_git_env(mut self, env: &[(&str, &str)]) -> Self {
        self.git_env = env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<Vec<_>>().into();
        self
    }

    /// Extra environment overrides (`Some(v)` sets, `None` unsets) read by `export-check --checked`.
    pub fn with_env(mut self, env: &[(&str, Option<&str>)]) -> Self {
        self.env_overrides = env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.map(str::to_owned)))
            .collect::<Vec<_>>()
            .into();
        self
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn with_requests_here(mut self) -> Self {
        self.requests_here = true;
        self
    }

    pub fn with_seal(mut self, seal: Arc<super::stand::Seal>) -> Self {
        self.seal = Some(seal);
        self
    }

    pub fn with_repo_binding(mut self, resolve: impl Fn(&str, &str) -> Result<Option<PathBuf>, Refusal> + Send + Sync + 'static) -> Self {
        self.repo_binding = Some(Arc::new(resolve));
        self
    }

    pub fn with_estate_pair(mut self, own: impl Fn(&str, &str) -> bool + Send + Sync + 'static) -> Self {
        self.estate_pair = Some(Box::new(own));
        self
    }

    /// The release tree whose home repository is the measured checkout when no `land.meter.repo`/`keeper_lag.repo` names one.
    pub fn with_release_tree(mut self, tree: Option<PathBuf>) -> Self {
        self.release_tree = tree;
        self
    }

    /// The checkout the clock's meter pass and the trunk keeper measure (escalation `measured_repo`, read per call so a
    /// moved setting answers at once).
    fn measured(&self) -> Result<PathBuf, CliAnswer> {
        crate::escalation::measured_repo(&self.fleet_home, self.release_tree.as_deref()).ok_or_else(|| {
            refused("land_custody_state", "UNKNOWN: no measured checkout (land.meter.repo and keeper_lag.repo are empty and no release tree names its home repository), so a caller with no land binding has nothing to read")
        })
    }

    /// The land meter's pass over the checkout at `where_` at `at` (meter.rs `meter_pass`), as duty 5's clock runs it
    /// (watch.rs `pass:landmeter`): None, or why the pass did not keep its state or publish its report.
    pub fn meter_pass(&self, where_: &Path, at: f64) -> Option<String> {
        super::git::with_env(&self.git_env, || {
            let report = self.meter.meter_pass_clock(where_, at);
            let errors = report.get("errors").and_then(Value::as_object)?;
            ["state", "published"].iter().find_map(|k| errors.get(*k).and_then(Value::as_str).map(|why| format!("{k}: {why}")))
        })
    }

    /// The service's meter filing and observing its band rows through duty 8's `tasks` (land::ports).
    pub fn with_tasks(mut self, tasks: Arc<dyn TaskDoor>) -> LandDuty {
        self.meter.set_tasks(Arc::clone(&tasks));
        self.tasks = Some(tasks);
        self
    }

    /// The service posting red-cap asks to the resolved active project lead's room through duty 9 (land::ports).
    pub fn with_room_post(mut self, room_post: Arc<dyn RoomPost>) -> LandDuty {
        self.meter.set_room_post(Arc::clone(&room_post));
        self.room_post = Some(room_post);
        self
    }

    /// The service closing a landed change's open [ACT] rows through duty 9's ack op (land::ports).
    pub fn with_act_close(mut self, act_close: Arc<dyn ActClose>) -> LandDuty {
        self.act_close = Some(act_close);
        self
    }

    /// The service keeping a change from going live on its reader's word (land::ports).
    pub fn with_holds(mut self, holds: Arc<super::ports::Holds>) -> LandDuty {
        self.holds = Some(holds);
        self
    }

    /// Read leases from the custody book of `global`, the front's own global dir.
    pub fn with_claims_root(mut self, global: &Path) -> LandDuty {
        self.claims_root = global.to_owned();
        self
    }

    /// In-process land answer for trusted callers; served requests go through `Duty::call` and always check their scope.
    pub fn answer(&self, args: &[String], cwd: &Path, seat: Option<&str>) -> CliAnswer {
        self.answer_checked(args, cwd, seat, &|lane| Ok(BoundLane::open(lane)), false)
    }

    /// `unbound`: a served caller the operator bindings name no repository for. Every verb that writes or runs in a lane
    /// refuses it through `check_lane`; `meter` answers it from the measured checkout instead.
    fn answer_checked(&self, args: &[String], cwd: &Path, seat: Option<&str>, check_lane: &LaneCheck<'_>, unbound: bool) -> CliAnswer {
        super::git::with_env(&self.git_env, || self.answer_checked_inner(args, cwd, seat, check_lane, unbound))
    }

    fn answer_checked_inner(&self, args: &[String], cwd: &Path, _seat: Option<&str>, check_lane: &LaneCheck<'_>, unbound: bool) -> CliAnswer {
        let spelling = "fleet land";
        match args.first().map(String::as_str) {
            None => removed_refusal("fleet land", "`fleet land enter` (it works in any registered project, with or without a standing engine)", spelling),
            Some("-h" | "--help" | "help") => CliAnswer::out(0, vec![usage(spelling)]),
            Some("meter") => self.meter(&args[1..], cwd, spelling, check_lane, unbound),
            Some("export-check") => self.export_check(&args[1..], cwd, check_lane),
            Some(sub @ ("revert" | "withdraw")) => {
                removed_refusal(&format!("fleet land {sub}"), "`fleet land undo NAME WHY`", spelling)
            }
            Some("check") => {
                removed_refusal("fleet land check", "`fleet land may`, `fleet land danger`, or `fleet land enter`", spelling)
            }
            Some(sub @ ("batch" | "on-main" | "adopt")) => {
                removed_refusal(&format!("fleet land {sub}"), "`fleet land enter` (or `fleet land undo`)", spelling)
            }
            Some(sub @ ("report" | "trains")) => {
                removed_refusal(&format!("fleet land {sub}"), "`fleet q lands` (what landed) or `fleet land heads` (what waits and what stands)", spelling)
            }
            Some(flag) if OLD_PLAIN_FLAGS.contains(&flag) => {
                removed_refusal("fleet land", "`fleet land enter` (it works in any registered project, with or without a standing engine)", spelling)
            }
            Some(sub @ ("status" | "list")) => usage_refusal(
                format!("{spelling} {sub}: one change is asked with `{spelling} where SHA|LANE`, what waits and stands with `{spelling} heads`"),
                spelling,
            ),
            Some(other) => usage_refusal(
                format!("{spelling}: unknown or incomplete argument {}\n{}", shell_quote(other), usage(spelling)),
                spelling,
            ),
        }
    }
}

impl LandDuty {
    fn landproj(&self, args: &[String]) -> CliAnswer {
        let spelling = "fleet landproj";
        if let Some(bad) = args.iter().find(|a| !LANDPROJ_FLAGS.contains(&a.as_str())) {
            let notes = vec![format!("{spelling}: unknown argument {}", shell_quote(bad)), LANDPROJ_USAGE.to_owned()];
            return CliAnswer { lines: Vec::new(), notes, rc: RC_USAGE };
        }
        if args.iter().any(|a| a == "--install-timer") {
            return CliAnswer::out(0, vec![LANDPROJ_NO_TIMER.to_owned()]);
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        const STALE_AFTER_S: i64 = 600;
        let bound = STALE_AFTER_S;
        let interval = crate::watch::METER_EVERY_S;
        let (mut report, mut pass_age) = (None, None);
        let (ok, why) = match self.measured() {
            Err(_) => (false, "no measured checkout (land.meter.repo and keeper_lag.repo are empty and no release tree names its home repository), so there is no land view to read".to_owned()),
            Ok(measured) => {
                let (path, kept) = self.meter.kept_report(&measured);
                report = Some(path.to_string_lossy().into_owned());
                match kept.map(|doc| doc.map(|d| d.get("at").and_then(Value::as_f64))) {
                    Err(e) => (false, format!("the land view's kept report did not read, so it is UNKNOWN, never empty: {e}")),
                    Ok(None) => (false, "the land meter has published no report yet: the clock's pass:landmeter has made none".to_owned()),
                    Ok(Some(None)) => (false, "the land meter's kept report names no pass time".to_owned()),
                    Ok(Some(Some(at))) => {
                        let age = (now - at).max(0.0) as i64;
                        pass_age = Some(age);
                        if age > bound {
                            (false, format!("the land meter's last pass was {age}s ago, past its {bound}s bound"))
                        } else {
                            (true, format!("the land view was folded {age}s ago; inside its {bound}s bound"))
                        }
                    }
                }
            }
        };
        let detail = format!(
            "{why}\n  report: {}\n  bound: {bound}s\n  timer: {LANDPROJ_TIMER_WORDS}",
            report.as_deref().unwrap_or("UNKNOWN")
        );
        let rc = if ok { 0 } else { 1 };
        let as_json = args.iter().any(|a| a == "--json");
        let dumps = |v: Value| fleetd_infra::pyjson::dumps_value(&v, None, true);
        let line = if args.iter().any(|a| a == "--status") {
            if as_json {
                dumps(serde_json::json!({"ok": ok, "detail": detail, "bound_s": bound, "interval_s": interval,
                    "timer": {"live": false, "words": LANDPROJ_TIMER_WORDS}}))
            } else {
                format!("{}{detail}", if ok { "OK  " } else { "UNKNOWN  " })
            }
        } else {
            let action = if ok { "unchanged" } else { "unavailable" };
            if as_json {
                dumps(serde_json::json!({"action": action, "why": why, "unavailable": !ok, "bound_s": bound,
                    "pass_age_s": pass_age, "report": report}))
            } else {
                format!("landproj: {action} - {why}; fleetd's land meter keeps the view, nothing to write")
            }
        };
        CliAnswer { lines: vec![line], notes: Vec::new(), rc }
    }

    /// `fleet land meter`: a bound caller's call runs the pass over its checkout; a caller with no land binding reads the
    /// clock's last published pass over the measured checkout (meter.rs `meter_kept`), since a pass keeps the meter's
    /// state and steps band rows.
    fn meter(&self, rest: &[String], cwd: &Path, spelling: &str, check_lane: &LaneCheck<'_>, unbound: bool) -> CliAnswer {
        match meter::parse_args(rest, cwd, spelling) {
            Err(got) => CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc },
            Ok(MeterArgs::Help) => CliAnswer::out(0, vec![meter::USAGE.into()]),
            Ok(MeterArgs::Run { json_out, .. }) if unbound => {
                let measured = match self.measured() { Ok(m) => m, Err(refusal) => return refusal };
                let got = self.meter.meter_kept(&measured, json_out);
                CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc }
            }
            Ok(MeterArgs::Run { where_, json_out }) => {
                let bound = match check_lane(where_) { Ok(bound) => bound, Err(refusal) => return refusal };
                let mut checked = Vec::new();
                if json_out {
                    checked.push("--json".to_owned());
                }
                let got = self.meter.meter(&checked, &bound.lane, spelling);
                CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc }
            }
        }
    }

    /// Push-leg export check subverb wiring (`land/pushhook/export.rs` & `land/pushhook/reach.rs`):
    /// `fleet land export-check [COMMIT [WAIT_S]] [--base SHA] [--checked | --part=graph]`. The lines half scans the change's
    /// paths and added lines (`--base`..COMMIT; with no base, every line of COMMIT's tree) against the private lists under
    /// the fleet home's `_global` and the `secret_guard.patterns` setting; the kept --check pass is keyed on the digest of
    /// those lists (and the base), so a changed list scans again.
    fn export_check(&self, rest: &[String], cwd: &Path, check_lane: &LaneCheck<'_>) -> CliAnswer {
        use super::pushhook::export::{self, ExportDecision, ExportLists, GraphJobResult};
        use super::pushhook::reach::FactsCache;
        let cwd = match check_lane(cwd.to_owned()) { Ok(bound) => bound.lane, Err(refusal) => return refusal };
        let bounds = super::pushhook::GitBounds::default();
        let mut positional = Vec::new();
        let mut base: Option<&str> = None;
        let mut it = rest.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--base" => base = it.next().map(String::as_str),
                s if s.starts_with("--") => {}
                s => positional.push(s),
            }
        }
        let commit = positional.first().copied().unwrap_or("HEAD");
        let wait_s: u64 = positional.get(1).and_then(|s| s.parse().ok()).unwrap_or(240);
        let slot_dir = self.project_state_dir(&cwd).join("export-check");
        let mut cache = FactsCache::new();
        if rest.iter().any(|a| a == "--part=graph") {
            return match export::run_graph_half(&cwd, commit, &mut cache, bounds.call) {
                Ok((rc, out)) => CliAnswer::out(rc, out.lines().map(str::to_owned).collect()),
                Err(e) => CliAnswer { lines: Vec::new(), notes: vec![e], rc: 1 },
            };
        }
        let overrides = override_doc(&self.fab_home);
        let patterns = match overrides.get(fleetd_infra::regex::SECRET_PATTERNS_KEY) {
            Some(serde_json::Value::String(text)) => Some(text.clone()),
            Some(v) if !v.is_null() => Some(v.to_string()),
            _ => None,
        };
        let lists = ExportLists::load(&self.fleet_home.join("_global"), patterns.as_deref());
        let refused = std::cell::RefCell::new(Vec::<String>::new());
        let run_lines = |r: &Path, c: &str| -> Result<i32, String> {
            let found = export::scan_lines(r, base, c, &lists, bounds)?;
            let rc = i32::from(!found.is_empty());
            refused.borrow_mut().extend(found);
            Ok(rc)
        };
        let refusal = |reason: String| {
            let mut notes = refused.borrow().clone();
            notes.push(reason);
            CliAnswer { lines: Vec::new(), notes, rc: 1 }
        };
        if rest.iter().any(|a| a == "--checked") {
            let key = format!("{}:{}", lists.digest(), base.unwrap_or("tree"));
            let mut run = || -> Result<bool, String> {
                Ok((run_lines(&cwd, commit)? == 0)
                    && export::run_graph_half(&cwd, commit, &mut cache, bounds.call).map(|(rc, _)| rc == 0)?)
            };
            let checked_env = self.env_var(export::CHECKED_ENV);
            return match export::checked_file(checked_env.as_deref(), &slot_dir) {
                Some(cache_path) => match export::check_export_cached(&cache_path, &cwd, commit, &key, bounds.call, run) {
                    Ok((true, from_cache)) => CliAnswer::out(0, vec![format!("export-check ok cached={from_cache}")]),
                    Ok((false, _)) => refusal("REFUSED: export-check failed".into()),
                    Err(e) => refusal(e),
                },
                None => match run() {
                    Ok(true) => CliAnswer::out(
                        0,
                        vec![format!("export-check ok cached=false ({0}=off keeps nothing)", export::CHECKED_ENV)],
                    ),
                    Ok(false) => refusal("REFUSED: export-check failed".into()),
                    Err(e) => refusal(e),
                },
            };
        }
        let ask = export::GraphJobAsk { wait_s, place_s: export::PLACE_WAIT_S, priority: Some(export::GATE_PRIORITY.into()) };
        let dec = export::export_check_push(
            &cwd,
            &slot_dir,
            commit,
            "python3",
            &ask,
            bounds.call,
            run_lines,
            |r, c, _t, _a| match export::run_graph_half(r, c, &mut cache, bounds.call) {
                Ok((rc, out)) => GraphJobResult {
                    client_exit: Some(rc),
                    stdout: out,
                    stderr: if rc == 0 { "fab: exit=0\n".into() } else { format!("fab: exit={rc}\n") },
                    unplaced: false,
                    timed_out: false,
                    missing_client: false,
                },
                Err(e) => GraphJobResult {
                    client_exit: Some(1),
                    stdout: String::new(),
                    stderr: e,
                    unplaced: false,
                    timed_out: false,
                    missing_client: false,
                },
            },
            |r, c| {
                let mut hub_cache = FactsCache::new();
                export::run_graph_half(r, c, &mut hub_cache, bounds.call).map(|(rc, _)| rc)
            },
        );
        match dec {
            ExportDecision::Pass { via, detail } => CliAnswer::out(0, vec![format!("{via}: {detail}")]),
            ExportDecision::Refuse { reason } => refusal(reason),
        }
    }

    /// `fleet land lease pass|release` (land_lease.rs): reads/writes the BNW lease over the fleet settings product
    /// using the proved caller seat and live roster; requires no working directory.
    fn lease(&self, rest: &[String], call: &Call<'_>) -> CliAnswer {
        let seat = call.caller_text("name").unwrap_or("");
        crate::land_lease::serve(rest, &self.fleet_home, &self.fab_home, seat, call.roster)
    }

    /// `fleet land out REPO.json CHANGE [LOG]`: would it come out of main cleanly; main does not move.
    fn out_look(&self, rest: &[String]) -> CliAnswer {
        let (repo, change, log) = match rest {
            _ if fleetd_infra::argv::asks_help(rest) => return CliAnswer::out(0, fleetd_land::take_out::USAGE.split('\n').map(String::from).collect()),
            // NAME.json is read with the log of project NAME.
            [repo, change] => {
                let name = Path::new(repo).file_stem().and_then(std::ffi::OsStr::to_str).unwrap_or_default();
                (repo, change, fleetd_land::desk::log_of(&self.fleet_home, name))
            }
            [repo, change, log] => (repo, change, PathBuf::from(log)),
            _ => return CliAnswer::refuse(2, fleetd_land::take_out::USAGE.to_string()),
        };
        match fleetd_land::take_out::say(Path::new(repo), &log, change) {
            Ok(lines) => CliAnswer::out(0, lines),
            Err(why) => CliAnswer::refuse(1, format!("fleet land out: {}", why.0)),
        }
    }

    /// `fleet land danger PROJECT.json PATH...`: what the new landing system's danger list says of these paths, read only.
    fn danger(&self, rest: &[String]) -> CliAnswer {
        match rest {
            _ if fleetd_infra::argv::asks_help(rest) => CliAnswer::out(0, fleetd_land::danger::USAGE.split('\n').map(String::from).collect()),
            [project, paths @ ..] if !paths.is_empty() => match fleetd_land::danger::say(Path::new(project), paths) {
                Ok(lines) => CliAnswer::out(0, lines),
                Err(why) => CliAnswer::refuse(1, format!("fleet land danger: {}", why.0)),
            },
            _ => CliAnswer::refuse(2, fleetd_land::danger::USAGE.to_string()),
        }
    }

    /// `fleet land may [FOLDER]`: may this caller put a change of FOLDER onto that repository's main (fleetd-land right.rs)?
    /// Every registered project, read only.
    fn may(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> CliAnswer {
        use fleetd_land::right;
        if fleetd_infra::argv::asks_help(rest) {
            return CliAnswer::out(0, right::USAGE.split('\n').map(String::from).collect());
        }
        let cwd = Path::new(call.request.get("cwd").and_then(Value::as_str).unwrap_or(""));
        let folder = rest.first().map_or_else(|| cwd.to_owned(), |f| cwd.join(f));
        if rest.len() > 1 || !folder.is_absolute() {
            return CliAnswer::refuse(2, right::USAGE.into());
        }
        let kept = |name: &str| super::kept_main::keeps(self.fleet_home(), self.fab_home(), name);
        match self.rights(call, caller, |who, facts| right::say(who, &folder, facts, &kept)) {
            Ok(lines) => CliAnswer::out(0, lines),
            Err(why) => CliAnswer::refuse(1, format!("fleet land may: {why}")),
        }
    }

    pub(super) fn may_do(&self, to: fleetd_land::right::To, folder: &Path, call: &Call<'_>, caller: &Value) -> Result<fleetd_land::right::Entry, String> {
        self.rights(call, caller, |who, facts| fleetd_land::right::may(to, who, folder, facts))
    }

    /// Asks right.rs as this caller, over this front's project list and settings.
    pub(super) fn rights<T>(&self, call: &Call<'_>, caller: &Value, ask: impl FnOnce(&fleetd_land::right::Caller, &fleetd_land::right::Facts) -> T) -> T {
        use fleetd_land::right;
        let own = caller_root(caller, self.repo_binding.as_deref()).ok().flatten();
        // A key issued for one repository (identity.scope.issue) stays in it; the estate's own pair has no such name.
        let issued = call.caller_text("project_id").is_none_or(|id| id.starts_with("fleetd-scope-v1:"));
        // With several projects no one checkout is the key's own; a team that names the seat lets it into each of them.
        let pair = (caller.get("project_id").and_then(Value::as_str), caller.get("repo_id").and_then(Value::as_str));
        let estate = own.is_some() || matches!((pair, &self.estate_pair), ((Some(project), Some(repo)), Some(is_ours)) if is_ours(project, repo));
        let who = right::Caller { name: call.caller_text("name").unwrap_or(""), own: own.as_deref(), teams: estate && !issued };
        self.facts(|facts| ask(&who, facts))
    }

    /// What right.rs judges by, as it is now.
    pub(super) fn facts<T>(&self, ask: impl FnOnce(&fleetd_land::right::Facts) -> T) -> T {
        let global = self.fleet_home.join("_global");
        let tasks = self.tasks().map(Arc::as_ref);
        let handed = |seat: &str, project: &str, lane_top: &Path| {
            super::lanetask::handed_land_row(&global, tasks, seat, project, lane_top)
        };
        ask(&fleetd_land::right::Facts {
            global: &global,
            fab_home: &self.fab_home,
            trunk: &trunk_of,
            slug: &crate::commitguard::hostpath::github_slug,
            anon_probe: None,
            native: &|| super::next::native_family(&self.next_settings()),
            handed_land: Some(&handed),
            now: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()),
        })
    }

    fn meter_call(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> Result<CliAnswer, Refusal> {
        if fleetd_infra::argv::asks_help(rest) {
            return Ok(CliAnswer::out(0, vec![meter::USAGE.into()]));
        }
        let root = caller_root(caller, self.repo_binding.as_deref());
        let unbound = matches!(root, Ok(None));
        let cwd = match call.request.get("cwd").and_then(Value::as_str) {
            Some(c) if Path::new(c).is_absolute() => PathBuf::from(c),
            _ if unbound => PathBuf::from("/"),
            _ => return Err(Refusal::with("invalid_request", "fleet land needs the caller's absolute working directory (cwd)")),
        };
        let check_lane = |where_: PathBuf| match &root {
            Ok(Some(root)) => bound_lane(root, &where_)
                .map(|lane| BoundLane { lane })
                .map_err(|r| refused(r.reason, &r.detail.unwrap_or_default())),
            Ok(None) => Err(refused("land_custody_state", UNBOUND)),
            Err(r) => Err(refused(r.reason, r.detail.as_deref().unwrap_or_default())),
        };
        Ok(self.meter(rest, &cwd, "fleet land", &check_lane, unbound))
    }
}

impl Duty for LandDuty {
    fn number(&self) -> u8 {
        4
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn verbs(&self) -> &[&'static str] {
        &["land", "landproj"]
    }

    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] {
        let hands_in = fleetd_infra::duty::words(request).is_some_and(|w| w.len() > 1 && w[0] == "land" && w[1] == "enter");
        if hands_in { &[fleetd_chat::delivery::HELPER_CALL, fleetd_chat::delivery::HELPER_AGENT_ENV] } else { &[] }
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        // `fleet landproj` reads the kept report and writes nothing; `--help` on `land lease` / `land meter` reads nothing.
        (op == WORDS_OP).then_some(|request| {
            let Some(words) = fleetd_infra::duty::words(request) else { return true };
            match words.first().map(String::as_str) {
                Some("landproj") => false,
                Some("landlease") => crate::land_lease::writes(&words[1..]),
                Some("landmeter") => !fleetd_infra::argv::asks_help(&words[1..]),
                Some("land") => match words.get(1).map(String::as_str) {
                    Some("lease") => crate::land_lease::writes(&words[2..]),
                    Some("meter") => !fleetd_infra::argv::asks_help(&words[2..]),
                    Some("where" | "heads" | "danger" | "out" | "may") => false,
                    _ => true,
                },
                _ => true,
            }
        })
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let Some(caller) = call.caller else { return Err(Refusal::new("authentication_required")) };
        if call.op != WORDS_OP {
            return Err(Refusal::new("unsupported_operation"));
        }
        let words = call.words();
        match words.first().map(String::as_str) {
            Some("landlease") => Ok(self.lease(&words[1..], call).to_value()),
            Some("landmeter") => Ok(self.meter_call(&words[1..], call, caller)?.to_value()),
            Some("land") => {
                if words.get(1).map(String::as_str) == Some("lease") {
                    return Ok(self.lease(&words[2..], call).to_value());
                }
                match words.get(1).map(String::as_str) {
                    Some("where") => return Ok(super::where_is::say(&self.fleet_home, &words[2..]).to_value()),
                    Some("enter") => return Ok(self.next_enter(&words[2..], call, caller).to_value()),
                    Some("read") => return Ok(self.next_read(&words[2..], call, caller).to_value()),
                    Some("answer") => return Ok(self.next_answer(&words[2..], call, caller).to_value()),
                    Some("yes") => return Ok(self.next_yes(&words[2..], call, caller)),
                    Some("unread") => return Ok(self.next_unread(&words[2..], call, caller).to_value()),
                    Some("undo") => return Ok(self.next_undo(&words[2..], call, caller).to_value()),
                    Some("giveup") => return Ok(self.next_giveup(&words[2..], call, caller).to_value()),
                    Some("round") => return Ok(self.next_round(&words[2..], call, caller).to_value()),
                    Some("try") => return Ok(self.next_try(&words[2..], call, caller).to_value()),
                    Some("heads") => return Ok(self.next_heads(&words[2..], call).to_value()),
                    _ => {}
                }
                if words.get(1).map(String::as_str) == Some("danger") {
                    return Ok(self.danger(&words[2..]).to_value());
                }
                if words.get(1).map(String::as_str) == Some("out") {
                    return Ok(self.out_look(&words[2..]).to_value());
                }
                if words.get(1).map(String::as_str) == Some("may") {
                    return Ok(self.may(&words[2..], call, caller).to_value());
                }
                if words.get(1).map(String::as_str) == Some("meter") {
                    return Ok(self.meter_call(&words[2..], call, caller)?.to_value());
                }
                let cwd = match call.request.get("cwd").and_then(Value::as_str) {
                    Some(c) if Path::new(c).is_absolute() => PathBuf::from(c),
                    _ => return Err(Refusal::with("invalid_request", "fleet land needs the caller's absolute working directory (cwd)")),
                };
                let seat = caller.get("name").and_then(Value::as_str);
                let root = caller_root(caller, self.repo_binding.as_deref());
                let check_lane = |where_: PathBuf| match &root {
                    Ok(Some(root)) => bound_lane(root, &where_)
                        .map(|lane| BoundLane { lane })
                        .map_err(|r| refused(r.reason, &r.detail.unwrap_or_default())),
                    Ok(None) => Err(refused("land_custody_state", UNBOUND)),
                    Err(r) => Err(refused(r.reason, r.detail.as_deref().unwrap_or_default())),
                };
                let unbound = matches!(root, Ok(None));
                Ok(self.answer_checked(&words[1..], &cwd, seat, &check_lane, unbound).to_value())
            }
            Some("landproj") => Ok(self.landproj(&words[1..]).to_value()),
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{homes_with, LandDuty};
    use std::path::{Path, PathBuf};

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_owned())
    }

    #[test]
    fn homes_unwraps_routed_state_root_under_global() {
        let none = env_of(&[]);
        let routed_global = Path::new("/estate/.fleet/_global");
        assert_eq!(homes_with(routed_global, &none), (PathBuf::from("/estate/.fleet"), PathBuf::from("/estate/.fleet")));
        // The default fleet home (<HOME>/.fleet) reads fab beside it, never inside.
        assert_eq!(
            homes_with(routed_global, &env_of(&[("HOME", "/estate")])),
            (PathBuf::from("/estate/.fleet"), PathBuf::from("/estate/.fab"))
        );

        let explicit_state_root = Path::new("/estate/.fleet/_global/fleetd-front");
        assert_eq!(
            homes_with(explicit_state_root, &none),
            (PathBuf::from("/estate/.fleet"), PathBuf::from("/estate/.fleet")),
            "explicit FLEETD_STATE_ROOT=<home>/_global/fleetd-front must resolve fleet_home and fab_home to <home>, not <home>/_global"
        );

        let opaque_front = Path::new("/tmp/custom/fleetd-front");
        assert_eq!(homes_with(opaque_front, &none), (PathBuf::from("/tmp/custom"), PathBuf::from("/tmp/custom")));

        let custom = Path::new("/tmp/custom-root");
        assert_eq!(homes_with(custom, &none), (PathBuf::from("/tmp"), PathBuf::from("/tmp")));

        assert_eq!(
            homes_with(explicit_state_root, &env_of(&[("FAB_HOME", "/alt/fab"), ("HOME", "/estate")])),
            (PathBuf::from("/estate/.fleet"), PathBuf::from("/alt/fab"))
        );
    }

    #[test]
    fn old_lander_verbs_refuse_and_name_their_replacements() {
        let duty = LandDuty::with_homes(Path::new("/tmp/fleet-unused"), Path::new("/tmp/fab-unused"));
        let cwd = Path::new("/tmp");
        let ask = |words: &[&str]| {
            let owned: Vec<String> = words.iter().map(|s| (*s).to_owned()).collect();
            let ans = duty.answer(&owned, cwd, Some("seat-a"));
            (ans.rc, ans.notes.join("\n"))
        };

        for args in [&[][..], &["--apply"], &["--repo", "."], &["--fix", "--apply"]] {
            let (rc, text) = ask(args);
            assert_eq!(rc, 1, "{args:?}: {text}");
            assert!(text.contains("fleet land enter"), "{args:?} must name fleet land enter: {text}");
        }

        for args in [&["revert", "abc123", "--because", "broken"][..], &["withdraw", "lane/x", "--because", "done"]] {
            let (rc, text) = ask(args);
            assert_eq!(rc, 1, "{args:?}: {text}");
            assert!(text.contains("fleet land undo"), "{args:?} must name fleet land undo: {text}");
        }

        let (rc, text) = ask(&["check", "--json"]);
        assert_eq!(rc, 1, "check: {text}");
        assert!(
            text.contains("fleet land may") && text.contains("fleet land danger") && text.contains("fleet land enter"),
            "check must name may/danger/enter: {text}"
        );

        for sub in ["batch", "on-main", "adopt"] {
            let (rc, text) = ask(&[sub]);
            assert_eq!(rc, 1, "{sub}: {text}");
            assert!(
                text.contains("fleet land enter") && text.contains("fleet land undo"),
                "{sub} must name enter/undo: {text}"
            );
        }

        for sub in ["status", "list"] {
            let (rc, text) = ask(&[sub]);
            assert!(rc == 2 && text.contains("fleet land where SHA|LANE") && !text.contains("fleet land giveup"), "{rc} {text}");
        }

        let (rc, text) = ask(&["--not-a-real-flag"]);
        assert_eq!(rc, 2, "unknown flag must return usage rc 2: {text}");
        assert!(text.contains("unknown or incomplete argument"), "{text}");
    }
}
