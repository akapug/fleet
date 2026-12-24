
use super::lander::{
    announce_exit, Batch, BatchMember, Lander, OnMain, Request, Revert, Withdraw, RC_REFUSED, RC_USAGE,
};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use serde_json::Value;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: %s [--apply] [--fix] [--via-fabd] [--past-jam ROW]... [--json] [--repo DIR]\n       %s report [--json] [--repo DIR]\n       %s revert SHA --because TEXT [--apply] [--json] [--repo DIR]\n       %s batch TIP|PATCH TIP|PATCH... [--apply] [--json] [--repo DIR]\n       %s check [--all] [--json] [--repo DIR]\n       %s on-main TIP --commit SHA --files A,B [--because TEXT] [--withdraw] [--json] [--repo DIR]\n       %s trains [--last N] [--json] [--repo DIR]\n       %s withdraw TIP --because TEXT [--json] [--repo DIR]\nMerges main into the lane, pushes through the hook's push-tests rung, which holds a land redder than main, and fast-forwards the shared checkout. No read gates it; the lane's read comes after the land. Past the red-minutes cap (land.red_minutes_cap_per_day), it halts ordinary lands only for an owned open keeper episode without its witnessed main-cure exception; --fix is the cure path. Without --apply it stops before the push. `revert SHA` undoes one landed commit (SHA must be on the trunk), pushes the plain revert and records it; never a force push. --via-fabd delegates to the configured fabd LAND job, testing and advancing its composed candidate. `batch` lands several READY tips (lane, branch or sha) or patch files as ONE change: composed on main's tip as one land train, one push-tests rung on the union, a member the rung's failure names dropped and named, each member's commits kept; no worktree is needed. `check` names every land guard this lane's tip would trip, in each guard's own words with its cure, and the guards it did not run with why; it writes nothing and never refuses. `on-main TIP` states, with evidence, that a delivered conflict's lane content is already on main by another path (the commit that carries it and the files); it lands nothing, and `--withdraw` reopens the duty when a later finding shows the evidence was wrong. `trains` shows the newest land train records of this trunk's station (who drove, each train's lanes, head, outcome and rung jobs, each member's outcome: landed, refused with its failing tests, dropped or requeued with why); it writes nothing. `withdraw TIP` takes a queued ticket (a land still waiting, or one whose process was stopped) out of the land train's queue so no train carries it, with a ledger record of who and why; a ticket already riding a train is refused, and `revert` is the cure if it lands.";

const ELSEWHERE_SUBS: [&str; 2] = ["report", "trains"];
const ELSEWHERE_FLAGS: [&str; 4] = ["--fix", "--via-fabd", "--json", "--past-jam"];
const FLAGS: [&str; 4] = ["--apply", "--fix", "--via-fabd", "--json"];
const NOT_MOVED: [(&str, &str); 9] = [
    ("--bnw", "no read gates a land, so there is none to skip: the push-tests rung holds a redder land, and a read comes after it"),
    ("--preflight", "the old tree's door preflight (seam ceiling, unit census, spawn audit) checks the old tree's own cut; this tree's tests guard its own, and the push's hook runs them"),
    ("--after", "the landing engine runs main's tests behind each land (`fleet q main`)"),
    ("--sha", "it went with --after: the landing engine judges every landed commit"),
    ("--base", "it went with --preflight"),
    ("--remote-park-tick", "no remote custody ticket is kept here"),
    ("--cancel-ticket", "no remote custody ticket is kept here"),
    ("--unknown", "no remote custody ticket is kept here"),
    ("--reason", "no remote custody ticket is kept here"),
];

fn usage_refusal(text: String, spelling: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: vec![text, announce_exit(RC_USAGE, spelling)], rc: RC_USAGE }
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

struct BoundLane {
    lane: PathBuf,
    /// Canonical roots that served file operands (`hook-evidence --file`, `batch` patch files) must stay within.
    /// Empty for trusted in-process `LandDuty::answer` callers; non-empty for served `Duty::call` requests.
    file_roots: Vec<PathBuf>,
}

impl BoundLane {
    fn open(lane: PathBuf) -> Self {
        Self { lane, file_roots: Vec::new() }
    }

    fn check_file(&self, path: &Path) -> Result<PathBuf, CliAnswer> {
        if self.file_roots.is_empty() {
            return Ok(path.to_path_buf());
        }
        match std::fs::canonicalize(path) {
            Ok(real) if self.file_roots.iter().any(|root| real.starts_with(root)) => Ok(real),
            _ => {
                let r = super::custody::auth_denied();
                Err(CliAnswer {
                    lines: Vec::new(),
                    notes: vec![format!("fleet land: {}: {}", r.reason, r.detail.unwrap_or_default())],
                    rc: 1,
                })
            }
        }
    }
}

/// Upper bound for one served `fleet land batch` patch file read into memory during single-pass classification.
const BATCH_PATCH_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Read a canonical path returned by `BoundLane::check_file` without following a symlink in any component.
fn read_held_file(real: &Path, max_bytes: u64) -> std::io::Result<(String, Vec<u8>)> {
    use std::io::{Error, ErrorKind, Read};
    let (parent, name, _) = fleetd_infra::fs::HeldDirectory::open_parent_of(real)?;
    let file = parent.open_read(&name)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    if meta.len() > max_bytes {
        return Err(Error::new(ErrorKind::InvalidData, format!("{} bytes, over the {max_bytes}-byte bound", meta.len())));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::new(ErrorKind::InvalidData, format!("over the {max_bytes}-byte bound")));
    }
    Ok((name.to_string_lossy().into_owned(), bytes))
}

fn read_checked_patch(bound: &BoundLane, cand: &Path) -> Result<(String, Vec<u8>), CliAnswer> {
    let real = bound.check_file(cand)?;
    read_held_file(&real, BATCH_PATCH_MAX_BYTES)
        .map_err(|e| CliAnswer { lines: Vec::new(), notes: vec![format!("fleet land: {}: {e}", real.display())], rc: 1 })
}

type LaneCheck<'a> = dyn Fn(PathBuf) -> Result<BoundLane, CliAnswer> + 'a;

/// What a served caller with no operator-bound repository is told by a verb that writes or runs in its lane.
const UNBOUND: &str = "UNKNOWN: canonical land project/repository binding absent for this caller (the front's operator registry-bindings.json binds no repository to its project and repository ids), so no verb that writes or runs in a lane is served to it (an install of one project binds it with `fleet projects add <checkout> --apply`, then `fleetd --registry-binding-home <checkout>`); `fleet land check` and `fleet land meter` answer it from the measured checkout";

const LANDPROJ_USAGE: &str = "usage: fleet landproj [--tick | --force | --status] [--json]\n  Whether fleet's land view is current: fleetd's land meter folds every land and keeper verdict on the kernel's own\n  clock (land.meter.every_s), so --tick and --force write nothing and report its last pass; --status prints OK or\n  UNKNOWN with its age against landproj.stale_after_s. `fleet land meter` has the numbers.";
const LANDPROJ_FLAGS: [&str; 5] = ["--tick", "--force", "--status", "--json", "--install-timer"];
const LANDPROJ_NO_TIMER: &str = "fleet landproj --install-timer: fleetd's kernel folds every land on its own clock (land.meter.every_s); there is no projection timer to install";
const LANDPROJ_TIMER_WORDS: &str = "none: fleetd's kernel runs the land meter each land.meter.every_s";

/// One custody refusal as the CLI says it.
fn refused(reason: &str, detail: &str) -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: vec![format!("fleet land: {reason}: {detail}")], rc: 1 }
}

/// The land service as a duty: verb `land`, answered by one resident `Lander`.
pub struct LandDuty {
    pub(crate) lander: Lander,
    repo_binding: Option<std::sync::Arc<RepoBinding>>,
    /// The release tree the measured checkout is found from (escalation `measured_repo`): what `check` and `meter`
    /// read for a served caller the operator bindings name no repository for.
    release_tree: Option<PathBuf>,
    /// The new landing system (next.rs): its logs and stores, the maker of the part that merges, a fab client that is not
    /// the release's own.
    pub(super) desk: fleetd_land::desk::Desk,
    pub(super) parts: std::sync::Arc<fleetd_land::desk::Parts>,
    pub(super) fab: Option<PathBuf>,
    /// Signs the orders for a project that a process of its own stands for.
    pub(super) seal: Option<std::sync::Arc<super::stand::Seal>>,
}

impl LandDuty {
    pub fn new(global: &Path) -> LandDuty {
        let (fleet_home, fab_home) = homes(global);
        Self::with(Lander::new(&fleet_home, &fab_home))
    }

    pub fn with(lander: Lander) -> LandDuty {
        let desk = fleetd_land::desk::Desk::new(lander.fleet_home());
        LandDuty { lander, repo_binding: None, release_tree: None, desk, parts: std::sync::Arc::new(super::next::door), fab: None, seal: None }
    }

    /// The service entering changes through `parts`, its jobs sent by the client `fab`.
    pub fn with_parts(mut self, parts: std::sync::Arc<fleetd_land::desk::Parts>, fab: Option<PathBuf>) -> Self {
        (self.parts, self.fab) = (parts, fab);
        self
    }

    pub fn with_seal(mut self, seal: std::sync::Arc<super::stand::Seal>) -> Self {
        self.seal = Some(seal);
        self
    }

    pub fn with_repo_binding(mut self, resolve: impl Fn(&str, &str) -> Result<Option<PathBuf>, Refusal> + Send + Sync + 'static) -> Self {
        self.repo_binding = Some(std::sync::Arc::new(resolve));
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
        crate::escalation::measured_repo(self.lander.fleet_home(), self.release_tree.as_deref()).ok_or_else(|| {
            refused("land_custody_state", "UNKNOWN: no measured checkout (land.meter.repo and keeper_lag.repo are empty and no release tree names its home repository), so a caller with no land binding has nothing to read")
        })
    }

    /// A read-only verb's lane for a caller with no land binding: the measured checkout or one of its registered worktrees,
    /// proved the same way a bound lane is (custody::bound_lane), with the note that names what it was read against.
    fn measured_lane(&self, where_: &Path) -> Result<(PathBuf, String), CliAnswer> {
        let root = self.measured()?;
        let (lane, _) = super::custody::bound_lane(&root, where_).map_err(|r| refused(r.reason, &r.detail.unwrap_or_default()))?;
        Ok((lane, format!("fleet land: this caller has no land project/repository binding, so this read-only answer is for the measured checkout {}", root.display())))
    }

    /// The land meter's pass over the checkout at `where_` at `at` (lander/meter.rs `meter_pass`), as duty 5's clock runs it
    /// (watch.rs `pass:landmeter`): None, or why the pass did not keep its state or publish its report.
    pub fn meter_pass(&self, where_: &Path, at: f64) -> Option<String> {
        super::git::with_env(&self.lander.git_env, || {
            let report = self.lander.meter_pass_clock(where_, at);
            let errors = report.get("errors").and_then(Value::as_object)?;
            ["state", "published"].iter().find_map(|k| errors.get(*k).and_then(Value::as_str).map(|why| format!("{k}: {why}")))
        })
    }

    /// The service telling a conflict refusal's author through `tell` (lander/conflict.rs).
    pub fn with_tell(self, tell: std::sync::Arc<dyn super::lander::Tell>) -> LandDuty {
        LandDuty { lander: self.lander.with_tell(tell), ..self }
    }

    /// The service reading duty 3's job records through `receipts`: a NEW RED refusal's HOMEWORK line and a landed row's
    /// `rung_cpu_s` (land::ports).
    pub fn with_receipts(self, receipts: std::sync::Arc<dyn super::ports::LaneReceipts>) -> LandDuty {
        LandDuty { lander: self.lander.with_receipts(receipts), ..self }
    }

    /// The service's meter filing and observing its band rows through duty 8's `tasks` (land::ports).
    pub fn with_tasks(self, tasks: std::sync::Arc<dyn super::ports::TaskDoor>) -> LandDuty {
        LandDuty { lander: self.lander.with_tasks(tasks), ..self }
    }

    /// The service posting red-cap asks to the resolved active project lead's room through duty 9 (land::ports).
    pub fn with_room_post(self, room_post: std::sync::Arc<dyn super::ports::RoomPost>) -> LandDuty {
        LandDuty { lander: self.lander.with_room_post(room_post), ..self }
    }

    /// The service closing a landed change's open [ACT] rows through duty 9's ack op (land::ports).
    pub fn with_act_close(self, act_close: std::sync::Arc<dyn super::ports::ActClose>) -> LandDuty {
        LandDuty { lander: self.lander.with_act_close(act_close), ..self }
    }

    /// Read leases from the custody book of `global`, the front's own global dir (Lander::with_claims_root).
    pub fn with_claims_root(self, global: &Path) -> LandDuty {
        LandDuty { lander: self.lander.with_claims_root(global), ..self }
    }

    /// In-process land answer for trusted callers; served requests go through `Duty::call` and always check their scope.
    pub fn answer(&self, args: &[String], cwd: &Path, seat: Option<&str>) -> CliAnswer {
        self.answer_checked(args, cwd, seat, &|lane| Ok(BoundLane::open(lane)), false)
    }

    /// `unbound`: a served caller the operator bindings name no repository for. Every verb that writes or runs in a lane
    /// refuses it through `check_lane`; `check` and `meter` (not `--late`) answer it from the measured checkout instead.
    fn answer_checked(&self, args: &[String], cwd: &Path, seat: Option<&str>, check_lane: &LaneCheck<'_>, unbound: bool) -> CliAnswer {
        super::git::with_env(&self.lander.git_env, || self.answer_checked_inner(args, cwd, seat, check_lane, unbound))
    }

    fn answer_checked_inner(&self, args: &[String], cwd: &Path, seat: Option<&str>, check_lane: &LaneCheck<'_>, unbound: bool) -> CliAnswer {
        let spelling = "fleet land";
        if let Some(first) = args.first() {
            if matches!(first.as_str(), "-h" | "--help" | "help") {
                return CliAnswer::out(0, vec![usage(spelling)]);
            }
            if first == "check" {
                return self.check(&args[1..], cwd, spelling, check_lane, unbound);
            }
            if first == "revert" {
                return self.revert(&args[1..], cwd, spelling, seat, check_lane);
            }
            if first == "withdraw" {
                return self.withdraw(&args[1..], cwd, spelling, seat, check_lane);
            }
            if first == "batch" {
                return self.batch(&args[1..], cwd, spelling, seat, check_lane);
            }
            if first == "on-main" {
                return self.on_main(&args[1..], cwd, spelling, seat, check_lane);
            }
            if first == "adopt" {
                return adopt(&args[1..], spelling);
            }
            if first == "meter" {
                return self.meter(&args[1..], cwd, spelling, check_lane, unbound);
            }
            if first == "export-check" {
                return self.export_check(&args[1..], cwd, check_lane);
            }
            if first == "push-select" {
                return self.push_select(&args[1..], cwd, check_lane);
            }
            if first == "live-probe" {
                return self.live_probe(&args[1..], cwd, check_lane);
            }
            if first == "hook-evidence" {
                return self.hook_evidence(&args[1..], cwd, check_lane);
            }
        }
        let (apply, repo) = match plain_words(args, spelling) {
            Ok(words) => words,
            Err(refusal) => return refusal,
        };
        let where_ = lane_dir(cwd, repo.as_deref());
        let where_ = match check_lane(where_.clone()) {
            Ok(bound) => bound.lane,
            // A project that lands through another door needs no binding here: it is told that door, not to make one.
            Err(refusal) => return match self.lander.refuse_own_driver(&where_) {
                Err(stop) => CliAnswer { lines: Vec::new(), notes: vec![stop.said(), announce_exit(RC_REFUSED, spelling)], rc: RC_REFUSED },
                Ok(()) => refusal,
            },
        };
        let got = self.lander.land(&Request { where_: &where_, apply, seat });
        CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc }
    }
}

fn plain_words(args: &[String], spelling: &str) -> Result<(bool, Option<String>), CliAnswer> {
    let (mut apply, mut repo) = (false, None::<String>);
    let mut elsewhere = args.first().filter(|first| ELSEWHERE_SUBS.contains(&first.as_str())).cloned();
    let mut i = 0;
    while elsewhere.is_none() && i < args.len() {
        let a = args[i].as_str();
        if let Some((_, why)) = NOT_MOVED.iter().find(|(flag, _)| *flag == a) {
            return Err(usage_refusal(format!("{spelling} {a} is not served here: {why}"), spelling));
        }
        if FLAGS.contains(&a) || a == "--past-jam" {
            if ELSEWHERE_FLAGS.contains(&a) {
                elsewhere = Some(a.to_owned());
                break;
            }
            apply = true;
        } else if a == "--repo" && i + 1 < args.len() {
            repo = Some(args[i + 1].clone());
            i += 1;
        } else {
            let mut notes = vec![format!(
                "{spelling}: unknown or incomplete argument {}\n{}",
                super::lander::shell_quote(a),
                usage(spelling)
            )];
            notes.push(announce_exit(RC_USAGE, spelling));
            return Err(CliAnswer { lines: Vec::new(), notes, rc: RC_USAGE });
        }
        i += 1;
    }
    if let Some(word) = elsewhere {
        let notes = vec![
            format!(
                "{spelling} {word}: the release's lander answers this spelling (the fleet client runs it); the land service answers {spelling} [--apply] [--repo DIR]"
            ),
            announce_exit(RC_USAGE, spelling),
        ];
        return Err(CliAnswer { lines: Vec::new(), notes, rc: RC_USAGE });
    }
    Ok((apply, repo))
}

/// The lane a plain land runs in: --repo (relative to the caller's directory), else the caller's directory.
fn lane_dir(cwd: &Path, repo: Option<&str>) -> PathBuf {
    match repo {
        Some(r) if Path::new(r).is_absolute() => PathBuf::from(r),
        Some(r) => cwd.join(r),
        None => cwd.to_owned(),
    }
}

fn adopt(args: &[String], spelling: &str) -> CliAnswer {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let flags = match parse_sub_flags(&refs, &[], spelling) {
        Ok(flags) => flags,
        Err(refusal) => return refusal,
    };
    if flags.jams || flags.seen.iter().any(|f| !matches!(*f, "--apply" | "--json")) {
        return usage_refusal(usage(spelling), spelling);
    }
    let lines = if flags.seen.contains(&"--json") { vec!["{\"stations\": []}".to_string()] } else { Vec::new() };
    CliAnswer::out(0, lines)
}

struct SubFlags<'a> {
    seen: Vec<&'a str>,
    jams: bool,
    vals: [Option<&'a str>; 4], // --repo, --because, --commit, --files
}

fn parse_sub_flags<'a>(args: &[&'a str], val_keys: &[&str], spelling: &str) -> Result<SubFlags<'a>, CliAnswer> {
    let (mut seen, mut jams, mut vals) = (Vec::new(), false, [None; 4]);
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if let Some((_, why)) = NOT_MOVED.iter().find(|(flag, _)| *flag == a) {
            return Err(usage_refusal(format!("{spelling} {a} is not served here: {why}"), spelling));
        }
        let next = args.get(i + 1).copied();
        if FLAGS.contains(&a) {
            seen.push(a);
        } else if a == "--past-jam" && next.is_some() {
            jams = true;
            i += 1;
        } else if val_keys.contains(&a) && next.is_some() {
            let slot = match a { "--repo" => 0, "--because" => 1, "--commit" => 2, _ => 3 };
            vals[slot] = next;
            i += 1;
        } else {
            return Err(usage_refusal(
                format!("{spelling}: unknown or incomplete argument {}\n{}", super::lander::shell_quote(a), usage(spelling)),
                spelling,
            ));
        }
        i += 1;
    }
    Ok(SubFlags { seen, jams, vals })
}

impl LandDuty {
    fn landproj(&self, args: &[String]) -> CliAnswer {
        let spelling = "fleet landproj";
        if let Some(bad) = args.iter().find(|a| !LANDPROJ_FLAGS.contains(&a.as_str())) {
            let notes = vec![format!("{spelling}: unknown argument {}", super::lander::shell_quote(bad)), LANDPROJ_USAGE.to_owned()];
            return CliAnswer { lines: Vec::new(), notes, rc: RC_USAGE };
        }
        if args.iter().any(|a| a == "--install-timer") {
            return CliAnswer::out(0, vec![LANDPROJ_NO_TIMER.to_owned()]);
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let fleet = super::lander::override_doc(self.lander.fleet_home());
        let num = |key: &str, default: i64, min: i64, max: i64| {
            super::lander::over(&fleet, key, now).and_then(Value::as_i64).filter(|n| (min..=max).contains(n)).unwrap_or(default)
        };
        let (bound, interval) = (num("landproj.stale_after_s", 600, 60, 86_400), num("land.meter.every_s", 120, 30, 3600));
        let (mut report, mut pass_age) = (None, None);
        let (ok, why) = match self.measured() {
            Err(_) => (false, "no measured checkout (land.meter.repo and keeper_lag.repo are empty and no release tree names its home repository), so there is no land view to read".to_owned()),
            Ok(measured) => {
                let (path, kept) = self.lander.kept_report(&measured);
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

    fn check(&self, rest: &[String], cwd: &Path, spelling: &str, check_lane: &LaneCheck<'_>, unbound: bool) -> CliAnswer {
        let show_all = rest.iter().any(|a| a == "--all");
        let args: Vec<&str> = rest.iter().map(String::as_str).filter(|a| *a != "--all").collect();
        let f = match parse_sub_flags(&args, &["--repo"], spelling) {
            Ok(f) => f,
            Err(ans) => return ans,
        };
        if f.jams || f.seen.iter().any(|s| *s != "--json") {
            return usage_refusal(usage(spelling), spelling);
        }
        let where_ = f.vals[0].map_or_else(|| cwd.to_owned(), |r| cwd.join(r));
        let (where_, said) = if unbound {
            match self.measured_lane(&where_) { Ok((lane, said)) => (lane, Some(said)), Err(refusal) => return refusal }
        } else {
            match check_lane(where_) { Ok(bound) => (bound.lane, None), Err(refusal) => return refusal }
        };
        let got = self.lander.check(&where_, f.seen.contains(&"--json"), show_all);
        CliAnswer { lines: got.lines, notes: said.into_iter().chain(got.notes).collect(), rc: got.rc }
    }

    /// `fleet land meter`: a bound caller's call runs the pass over its checkout; a caller with no land binding reads the
    /// clock's last published pass over the measured checkout (lander/meter.rs `meter_kept`), since a pass keeps the meter's
    /// state and steps band rows. `--late` reads the caller's lane and stays bound.
    fn meter(&self, rest: &[String], cwd: &Path, spelling: &str, check_lane: &LaneCheck<'_>, unbound: bool) -> CliAnswer {
        use super::lander::meter::{self, MeterArgs};
        if rest.first().map(String::as_str) == Some("--late") {
            let where_ = match rest.iter().position(|a| a == "--repo").and_then(|i| rest.get(i + 1)) {
                Some(r) if Path::new(r).is_absolute() => PathBuf::from(r),
                Some(r) => cwd.join(r),
                None => cwd.to_owned(),
            };
            let bound = match check_lane(where_) { Ok(bound) => bound, Err(refusal) => return refusal };
            let flights: Vec<meter::LateFlight> = Vec::new();
            let at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let lines = self.lander.meter_late(&bound.lane, at, &flights);
            return CliAnswer::out(0, lines);
        }
        match meter::parse_args(rest, cwd, spelling) {
            Err(got) => CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc },
            Ok(MeterArgs::Help) => CliAnswer::out(0, vec![meter::USAGE.into()]),
            Ok(MeterArgs::Run { days, json_out, .. }) if unbound => {
                let measured = match self.measured() { Ok(m) => m, Err(refusal) => return refusal };
                let got = self.lander.meter_kept(&measured, days, json_out);
                CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc }
            }
            Ok(MeterArgs::Run { where_, days, json_out }) => {
                let bound = match check_lane(where_) { Ok(bound) => bound, Err(refusal) => return refusal };
                let mut checked = Vec::new();
                if let Some(d) = days {
                    checked.push("--days".to_owned());
                    checked.push(d.to_string());
                }
                if json_out {
                    checked.push("--json".to_owned());
                }
                let got = self.lander.meter(&checked, &bound.lane, spelling);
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
        let bounds = super::pushhook::GitBounds::load(self.lander.fab_home());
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
        let slot_dir = self.lander.project_state_dir(&cwd).join("export-check");
        let mut cache = FactsCache::new();
        if rest.iter().any(|a| a == "--part=graph") {
            return match export::run_graph_half(&cwd, commit, &mut cache, bounds.call) {
                Ok((rc, out)) => CliAnswer::out(rc, out.lines().map(str::to_owned).collect()),
                Err(e) => CliAnswer { lines: Vec::new(), notes: vec![e], rc: 1 },
            };
        }
        let overrides = super::lander::override_doc(self.lander.fab_home());
        let patterns = match overrides.get(fleetd_infra::regex::SECRET_PATTERNS_KEY) {
            Some(serde_json::Value::String(text)) => Some(text.clone()),
            Some(v) if !v.is_null() => Some(v.to_string()),
            _ => None,
        };
        let lists = ExportLists::load(&self.lander.fleet_home().join("_global"), patterns.as_deref());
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
            let checked_env = self.lander.env_var(export::CHECKED_ENV);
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
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let place_s = super::lander::over(&overrides, export::PLACE_KEY, at)
            .and_then(Value::as_i64)
            .filter(|n| (1..=3600).contains(n))
            .unwrap_or(300) as u64;
        let gate_priority = super::lander::over(&overrides, export::GATE_PRIORITY_KEY, at)
            .and_then(Value::as_str)
            .unwrap_or("p0");
        let priority = super::lander::over(&overrides, export::PRIORITY_KEY, at)
            .and_then(Value::as_str)
            .unwrap_or(export::PRIORITY_GATE);
        let ask = export::GraphJobAsk {
            wait_s,
            place_s,
            priority: export::job_priority(priority, gate_priority),
        };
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

    /// Push-tests lane-receipt-before-selection subverb wiring (`land/pushhook/selection.rs`).
    fn push_select(&self, rest: &[String], cwd: &Path, check_lane: &LaneCheck<'_>) -> CliAnswer {
        use super::pushhook::selection::{
            self, LaneReceipt, NodeSelectionAnswer, NodeSelectionRequest,
        };
        use std::collections::{BTreeMap, BTreeSet};
        let cwd = match check_lane(cwd.to_owned()) { Ok(bound) => bound.lane, Err(refusal) => return refusal };
        let bounds = super::pushhook::GitBounds::load(self.lander.fab_home());
        let base = rest.first().map(String::as_str).unwrap_or("origin/main");
        let head = rest.get(1).map(String::as_str).unwrap_or("HEAD");
        let res = selection::plan_push_selection(
            &cwd,
            base,
            head,
            bounds.call,
            |_trees| (Vec::<LaneReceipt>::new(), Vec::new()),
            |_req: &NodeSelectionRequest| {
                Ok(NodeSelectionAnswer { selected: BTreeSet::new(), plan_reruns: BTreeMap::new() })
            },
            |_plan| Ok(BTreeSet::new()),
        );
        match res {
            Ok(out) => CliAnswer::out(0, vec![format!("to_run={} covered={} hub_reruns={}", out.to_run.len(), out.covered.len(), out.hub_reruns)]),
            Err(e) => CliAnswer { lines: Vec::new(), notes: vec![e], rc: 1 },
        }
    }

    /// After-land console probe subverb wiring (`land/live.rs`).
    fn live_probe(&self, rest: &[String], cwd: &Path, check_lane: &LaneCheck<'_>) -> CliAnswer {
        let cwd = match check_lane(cwd.to_owned()) { Ok(bound) => bound.lane, Err(refusal) => return refusal };
        let head = rest.first().map(String::as_str).unwrap_or("HEAD");
        let mut notes = Vec::new();
        let report = super::live::after_land(&cwd, head, self.lander.fleet_home(), self.lander.fab_home(), &mut |l| notes.push(l));
        CliAnswer { lines: vec![report.to_json().to_string()], notes, rc: 0 }
    }

    /// Hook evidence reader and after-land evaluator subverb wiring (`land/hook_evidence.rs`).
    fn hook_evidence(&self, rest: &[String], cwd: &Path, check_lane: &LaneCheck<'_>) -> CliAnswer {
        use super::hook_evidence::{self, VerdictChannel};
        let bound = match check_lane(cwd.to_owned()) { Ok(bound) => bound, Err(refusal) => return refusal };
        if rest.len() >= 4 && rest[0] == "--file" {
            let file = match bound.check_file(&bound.lane.join(&rest[1])) {
                Ok(path) => path,
                Err(refusal) => return refusal,
            };
            let git_ref = rest.get(4).map(String::as_str).unwrap_or("refs/heads/main");
            let out = if bound.file_roots.is_empty() {
                hook_evidence::read_file_evidence(&file, &rest[2], &rest[3], git_ref, String::new())
            } else {
                let raw = read_held_file(&file, hook_evidence::LIMIT as u64).map(|(_, bytes)| bytes);
                hook_evidence::evidence_from_read(raw, &rest[2], &rest[3], git_ref, String::new())
            };
            let mut notes = Vec::new();
            let err_val = hook_evidence::evaluate_landed_evidence(&out, None).map(|ne| {
                notes.extend(ne.lines.clone());
                ne.to_json()
            });
            let line = serde_json::json!({"notes": out.notes(), "proved_green": out.proved_green(), "note_error": err_val}).to_string();
            return CliAnswer { lines: vec![line], notes, rc: i32::from(err_val.is_some()) };
        }
        let head = rest.first().map(String::as_str).unwrap_or("");
        let branch = rest.get(1).map(String::as_str).unwrap_or("main");
        match VerdictChannel::create(head, branch) {
            Ok(ch) => {
                let env: Vec<String> = ch.env_vars().into_iter().map(|(k, v)| format!("{k}={v}")).collect();
                let out = ch.read_output(String::new());
                CliAnswer { lines: env, notes: out.error.into_iter().collect(), rc: 0 }
            }
            Err(e) => CliAnswer { lines: Vec::new(), notes: vec![e.to_string()], rc: 1 },
        }
    }
}

impl LandDuty {
    fn on_main(&self, rest: &[String], cwd: &Path, spelling: &str, seat: Option<&str>, check_lane: &LaneCheck<'_>) -> CliAnswer {
        let mut args: Vec<&str> = rest.iter().map(String::as_str).collect();
        let tip = if args.first().is_some_and(|a| !a.starts_with('-')) { Some(args.remove(0)) } else { None };
        let withdraw = args.contains(&"--withdraw");
        args.retain(|a| *a != "--withdraw");
        let f = match parse_sub_flags(&args, &["--commit", "--files", "--because", "--repo"], spelling) {
            Ok(f) => f,
            Err(ans) => return ans,
        };
        if f.jams || f.seen.iter().any(|s| *s != "--json") {
            return usage_refusal(usage(spelling), spelling);
        }
        let where_ = f.vals[0].map_or_else(|| cwd.to_owned(), |r| cwd.join(r));
        let where_ = match check_lane(where_) { Ok(bound) => bound.lane, Err(refusal) => return refusal };
        let got = self.lander.on_main_statement(&OnMain {
            where_: &where_, tip, commit: f.vals[2], files: f.vals[3], because: f.vals[1],
            withdraw, json: f.seen.contains(&"--json"), seat,
        });
        CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc }
    }

    fn revert(&self, rest: &[String], cwd: &Path, spelling: &str, seat: Option<&str>, check_lane: &LaneCheck<'_>) -> CliAnswer {
        let mut args: Vec<&str> = rest.iter().map(String::as_str).collect();
        let sha = if args.first().is_some_and(|a| !a.starts_with('-')) { Some(args.remove(0)) } else { None };
        let f = match parse_sub_flags(&args, &["--repo", "--because"], spelling) {
            Ok(f) => f,
            Err(ans) => return ans,
        };
        if f.jams || f.seen.iter().any(|s| !matches!(*s, "--json" | "--apply")) {
            return usage_refusal(usage(spelling), spelling);
        }
        let Some(sha) = sha else {
            return usage_refusal(format!("{spelling} revert: name the landed commit to revert (a sha or a lane)\n{}", usage(spelling)), spelling);
        };
        let where_ = f.vals[0].map_or_else(|| cwd.to_owned(), |r| cwd.join(r));
        let where_ = match check_lane(where_) { Ok(bound) => bound.lane, Err(refusal) => return refusal };
        let got = self.lander.revert(&Revert {
            where_: &where_, token: sha, because: f.vals[1],
            apply: f.seen.contains(&"--apply"), json: f.seen.contains(&"--json"), seat,
        });
        CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc }
    }

    fn withdraw(&self, rest: &[String], cwd: &Path, spelling: &str, seat: Option<&str>, check_lane: &LaneCheck<'_>) -> CliAnswer {
        let mut args: Vec<&str> = rest.iter().map(String::as_str).collect();
        let tip = if args.first().is_some_and(|a| !a.starts_with('-')) { Some(args.remove(0)) } else { None };
        let f = match parse_sub_flags(&args, &["--repo", "--because"], spelling) {
            Ok(f) => f,
            Err(ans) => return ans,
        };
        let Some(tip) = tip.filter(|_| !f.jams && f.seen.iter().all(|s| *s == "--json")) else {
            let msg = if tip.is_none() { format!("{spelling} withdraw: name the queued tip (a sha or a lane) and say why (--because TEXT)\n{}", usage(spelling)) } else { usage(spelling) };
            return usage_refusal(msg, spelling);
        };
        let where_ = f.vals[0].map_or_else(|| cwd.to_owned(), |r| cwd.join(r));
        let where_ = match check_lane(where_) { Ok(bound) => bound.lane, Err(refusal) => return refusal };
        let req = Withdraw { where_: &where_, token: tip, because: f.vals[1], json: f.seen.contains(&"--json"), seat };
        let got = self.lander.withdraw(&req);
        CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc }
    }

    fn batch(&self, rest: &[String], cwd: &Path, spelling: &str, seat: Option<&str>, check_lane: &LaneCheck<'_>) -> CliAnswer {
        let split = rest.iter().position(|a| a.starts_with('-')).unwrap_or(rest.len());
        let (members, tail) = rest.split_at(split);
        let args: Vec<&str> = tail.iter().map(String::as_str).collect();
        let f = match parse_sub_flags(&args, &["--repo"], spelling) {
            Ok(f) => f,
            Err(ans) => return ans,
        };
        if members.is_empty() {
            return usage_refusal(format!("{spelling} batch: name two or more READY tips or patch files; it takes --apply, --json and --repo only\n{}", usage(spelling)), spelling);
        }
        if f.jams || f.seen.iter().any(|s| !matches!(*s, "--json" | "--apply")) {
            return usage_refusal(usage(spelling), spelling);
        }
        let where_ = f.vals[0].map_or_else(|| cwd.to_owned(), |r| cwd.join(r));
        let bound = match check_lane(where_) { Ok(bound) => bound, Err(refusal) => return refusal };
        let checked = if bound.file_roots.is_empty() {
            None
        } else {
            let mut items = Vec::with_capacity(members.len());
            for token in members {
                let cand = super::lander::normpath(&cwd.join(token));
                if cand.is_file() {
                    let (name, bytes) = match read_checked_patch(&bound, &cand) {
                        Ok(patch) => patch,
                        Err(refusal) => return refusal,
                    };
                    items.push(BatchMember::Patch { token: token.clone(), name, bytes });
                } else {
                    items.push(BatchMember::Ref(token.clone()));
                }
            }
            Some(items)
        };
        let got = self.lander.batch(&Batch {
            cwd, where_: &bound.lane, tokens: members,
            checked: checked.as_deref(),
            apply: f.seen.contains(&"--apply"), json: f.seen.contains(&"--json"), seat,
        });
        CliAnswer { lines: got.lines, notes: got.notes, rc: got.rc }
    }

    /// `fleet land lease pass|release` (land_lease.rs): reads/writes the BNW lease over the fleet settings product
    /// using the proved caller seat and live roster; requires no working directory.
    fn lease(&self, rest: &[String], call: &Call<'_>) -> CliAnswer {
        let seat = call.caller_text("name").unwrap_or("");
        crate::land_lease::serve(rest, self.lander.fleet_home(), self.lander.fab_home(), seat, call.roster)
    }

    /// `fleet land out REPO.json CHANGE [LOG]`: would it come out of main cleanly; main does not move.
    fn out_look(&self, rest: &[String]) -> CliAnswer {
        let (repo, change, log) = match rest {
            _ if fleetd_infra::argv::asks_help(rest) => return CliAnswer::out(0, fleetd_land::take_out::USAGE.split('\n').map(String::from).collect()),
            // NAME.json is read with the log of project NAME.
            [repo, change] => {
                let name = Path::new(repo).file_stem().and_then(std::ffi::OsStr::to_str).unwrap_or_default();
                (repo, change, fleetd_land::desk::log_of(self.lander.fleet_home(), name))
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
        match self.rights(call, caller, |who, facts| right::say(who, &folder, facts)) {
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
        let own = super::custody::caller_root(caller, self.repo_binding.as_deref()).ok().flatten();
        // A key issued for one repository (identity.scope.issue) stays in it; the estate's own pair has no such name.
        let issued = call.caller_text("project_id").is_none_or(|id| id.starts_with("fleetd-scope-v1:"));
        let who = right::Caller { name: call.caller_text("name").unwrap_or(""), own: own.as_deref(), teams: own.is_some() && !issued };
        self.facts(|facts| ask(&who, facts))
    }

    /// What right.rs judges by, as it is now.
    pub(super) fn facts<T>(&self, ask: impl FnOnce(&fleetd_land::right::Facts) -> T) -> T {
        ask(&fleetd_land::right::Facts {
            global: &self.lander.fleet_home().join("_global"),
            fab_home: self.lander.fab_home(),
            trunk: &super::lander::trunk_of,
            slug: &crate::commitguard::hostpath::github_slug,
            now: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()),
        })
    }

    fn meter_call(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> Result<CliAnswer, Refusal> {
        if fleetd_infra::argv::asks_help(rest) {
            return Ok(CliAnswer::out(0, vec![super::lander::meter::USAGE.into()]));
        }
        let root = super::custody::caller_root(caller, self.repo_binding.as_deref());
        let unbound = matches!(root, Ok(None));
        let late = rest.first().map(String::as_str) == Some("--late");
        let cwd = match call.request.get("cwd").and_then(Value::as_str) {
            Some(c) if Path::new(c).is_absolute() => PathBuf::from(c),
            _ if unbound && !late => PathBuf::from("/"),
            _ => return Err(Refusal::with("invalid_request", "fleet land needs the caller's absolute working directory (cwd)")),
        };
        let check_lane = |where_: PathBuf| match &root {
            Ok(Some(root)) => super::custody::bound_lane(root, &where_)
                .map(|(lane, file_roots)| BoundLane { lane, file_roots })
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

    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        self.lander.census()
    }

    fn ops(&self) -> &[&'static str] {
        &["land.admission-check", "land.admit", "land.prepare", "land.settle"]
    }

    fn verbs(&self) -> &[&'static str] {
        &["land", "gate", "landproj"]
    }

    /// A gate that submits hands its caller's FAB_EXCLUDE_HOSTS to the fab client, as `fab test` reads it from its shell.
    fn caller_env(&self, request: &serde_json::Map<String, Value>) -> &'static [&'static str] {
        let gate = fleetd_infra::duty::words(request).is_some_and(|w| w.first().map(String::as_str) == Some("gate") && crate::gate_run::submits(&w[1..]));
        if gate { &[crate::gate_run::EXCLUDE_HOSTS] } else { &[] }
    }

    /// A land with --apply writes (the lane, the trunk, the record); a dry run writes the record and may merge the trunk
    /// into the lane, so every land call is a write and a retried one joins the first run.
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
                    Some("heads" | "danger" | "out" | "may") => false,
                    _ => true,
                },
                _ => true,
            }
        })
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let Some(caller) = call.caller else { return Err(Refusal::new("authentication_required")) };
        if call.op != WORDS_OP {
            return super::custody::dispatch(
                self.lander.fleet_home(),
                self.lander.fab_home(),
                call.op,
                call.request,
                caller,
                self.repo_binding.as_deref(),
                call.roster,
            );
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
                    Some("enter") => return Ok(self.next_enter(&words[2..], call, caller).to_value()),
                    Some("read") => return Ok(self.next_read(&words[2..], call, caller).to_value()),
                    Some("unread") => return Ok(self.next_unread(&words[2..], call, caller).to_value()),
                    Some("undo") => return Ok(self.next_undo(&words[2..], call, caller).to_value()),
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
                let root = super::custody::caller_root(caller, self.repo_binding.as_deref());
                let check_lane = |where_: PathBuf| match &root {
                    Ok(Some(root)) => super::custody::bound_lane(root, &where_)
                        .map(|(lane, file_roots)| BoundLane { lane, file_roots })
                        .map_err(|r| refused(r.reason, &r.detail.unwrap_or_default())),
                    Ok(None) => Err(refused("land_custody_state", UNBOUND)),
                    Err(r) => Err(refused(r.reason, r.detail.as_deref().unwrap_or_default())),
                };
                let unbound = matches!(root, Ok(None));
                Ok(self.answer_checked(&words[1..], &cwd, seat, &check_lane, unbound).to_value())
            }
            Some("landproj") => Ok(self.landproj(&words[1..]).to_value()),
            Some("gate") => {
                // `fab gate` (gate_run.rs): its run, joins and imports work in the caller's checkout, so the request names it;
                // compact, find and qualify read the ledger alone.
                let cwd = call.request.get("cwd").and_then(Value::as_str).filter(|c| Path::new(c).is_absolute()).map(PathBuf::from);
                let needs_cwd = !matches!(words.get(1).map(String::as_str), Some("compact" | "find" | "qualify" | "-h" | "--help" | "help"));
                let cwd = match cwd {
                    Some(c) => c,
                    None if needs_cwd => return Err(Refusal::with("invalid_request", "fab gate needs the caller's absolute working directory (cwd)")),
                    None => PathBuf::from("/"),
                };
                let Some(tools) = crate::gate_run::GateTools::of_release() else {
                    return Err(Refusal::with("unavailable", "fab gate: this front cannot name its own release (current_exe)"));
                };
                let ctx = crate::gate_run::Ctx {
                    fleet_home: self.lander.fleet_home(),
                    fab_home: self.lander.fab_home(),
                    cwd: &cwd,
                    seat: caller.get("name").and_then(Value::as_str),
                    tools: &tools,
                    exclude_hosts: call.request.get("env").and_then(|env| env.get(crate::gate_run::EXCLUDE_HOSTS)).and_then(Value::as_str),
                };
                Ok(crate::gate_run::answer(&ctx, &words[1..]).to_value())
            }
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::homes_with;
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
    fn hook_evidence_file_subverb_validates_raw_evidence_through_live_path() {
        let dir = std::env::temp_dir().join(format!("land-duty-hook-ev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let duty = super::LandDuty::new(&dir.join("_global"));

        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let git_ref = "refs/heads/main";
        let nonce = "0123456789abcdef0123456789abcdef";
        let id = "fedcba9876543210fedcba9876543210";
        let path = dir.join("verdict.jsonl");
        let start = serde_json::json!({
            "v": 1, "nonce": nonce, "head": head, "ref": git_ref,
            "phase": "start", "id": id, "tip": head
        });
        let finish = serde_json::json!({
            "v": 1, "nonce": nonce, "head": head, "ref": git_ref,
            "phase": "finish", "id": id, "tip": head,
            "exit": 0, "messages": ["EXECUTED GREEN: tests.a", "PASS: 1 test"], "overflow": false
        });
        std::fs::write(&path, format!("{start}\n{finish}\n")).unwrap();

        let args: Vec<String> = [
            "hook-evidence",
            "--file",
            &path.to_string_lossy(),
            nonce,
            head,
            git_ref,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let ok = duty.answer(&args, &dir, None);
        assert_eq!(ok.rc, 0, "valid evidence must pass: {:?}", ok.notes);
        let doc: serde_json::Value = serde_json::from_str(&ok.lines[0]).unwrap();
        assert_eq!(doc["proved_green"], serde_json::json!(["tests.a"]));
        assert!(doc["note_error"].is_null());

        // Wrong nonce fails closed through read_file_evidence -> validate_raw -> evaluate_landed_evidence.
        let mut bad_args = args;
        bad_args[3] = "deadbeef".to_owned();
        let bad = duty.answer(&bad_args, &dir, None);
        assert_eq!(bad.rc, 1);
        let bad_doc: serde_json::Value = serde_json::from_str(&bad.lines[0]).unwrap();
        assert!(bad_doc["note_error"]["why"].as_str().is_some_and(|w| w.contains("wrong invocation")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
