//! ONCE PER ROW: each rung is a kernel obligation `row-first-commit/<row>@<start>/<rung>`; the kernel's outcome record
//! (bones-outcomes.jsonl, per obligation and remedy) answers "on record, not run again" across restarts. A rung opens
//! only after the one before it breached, due no sooner than one window after it. A row that starts, closes, leaves
//! `tasks.first_commit.horizon_hours`, or loses its priority's window discharges every rung.
//!
//! NO FIRST-MOUNT STORM: at most `tasks.first_commit.per_look` rungs already past due open in one look, oldest first;
//! the rest wait the next look. A checkout that does not read is UNKNOWN: nothing opens, and a due remedy retries.
//!
//! OFF: `tasks.first_commit_min` empty (the rollback). Rows outside the horizon are never read into the clock.

use super::asks::{is_hex, is_sha_token};
use super::idleseat::{Headroom, SeatFacts, SeatHeadroom, Seats};
use super::{secs, values, Rows, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::health_passes::clock_hm;
use fleetd_bones::kernel::{Answer, Breach, Obligation, State};
use fleetd_bones::seat_passes::parse_ts_epoch;
use fleetd_bones::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const TICK: &str = "timer:kernel:tick:row-first-commit";
pub const REMEDY_OWNER: &str = "row-first-commit-owner";
pub const REMEDY_LEAD: &str = "row-first-commit-lead";
pub const REMEDY_OFFER: &str = "row-first-commit-offer";

/// Fixed per-priority first-commit windows, words `P<n>=<minutes>`.
pub const WINDOWS_DEFAULT: [&str; 3] = ["P0=30", "P1=120", "P2=480"];
/// Lead-escalation multiple of the owner's first-commit window (formerly `tasks.first_commit.lead_x`).
pub const LEAD_X_DEFAULT: f64 = 2.0;
/// Offer-escalation multiple of the owner's first-commit window (formerly `tasks.first_commit.offer_x`).
pub const OFFER_X_DEFAULT: f64 = 3.0;
/// Seconds between row-first-commit clock ticks (formerly `tasks.first_commit.look_s`).
pub const LOOK_S_DEFAULT: f64 = 300.0;
/// Hours after handoff that a row remains on the first-commit clock (formerly `tasks.first_commit.horizon_hours`).
pub const HORIZON_H_DEFAULT: f64 = 24.0;
/// Max overdue rungs opened per look to prevent first-mount storms (formerly `tasks.first_commit.per_look`).
pub const PER_LOOK_DEFAULT: usize = 5;
/// Max git commits walked when probing first commit (formerly `tasks.first_commit.git_max`).
pub const GIT_MAX_DEFAULT: usize = 5000;

const RUNGS: [&str; 3] = ["owner", "lead", "offer"];

/// The project's lead seat, or why none (`Tasks::project_lead`, planlead's `LeadOf`).
pub type LeadOf = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

pub struct Binds {
    /// Duty 8's task rows (the union view).
    pub rows: Rows,
    /// The bound checkout whose branches, remotes and lane bindings are read; None reads no commit and no binding
    /// there. A row's own project's registered checkouts are read from the registry either way.
    pub repo: Option<PathBuf>,
    pub lead: LeadOf,
    /// Duty 2's seat facts and duty 10's headroom, as the idle-seat wake reads them.
    pub seats: Seats,
    pub headroom: Headroom,
    pub tell: Tell,
    /// Optional explicit knobs override (tests); `None` reads shipped defaults.
    pub knobs: Option<Knobs>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub windows: BTreeMap<String, f64>,
    pub lead_x: f64,
    pub offer_x: f64,
    pub look_s: f64,
    pub horizon_s: f64,
    pub per_look: usize,
    pub git_max: usize,
    /// `idleassigned::STANDDOWN_LIFT_S`, as [`crate::actuator::standdown_hold`] takes it.
    pub lift_s: f64,
}

impl Knobs {
    pub fn of(_v: &Map<String, Value>) -> Self {
        let words: Vec<String> = WINDOWS_DEFAULT.iter().map(|s| (*s).to_owned()).collect();
        Self {
            windows: parse_windows(&words),
            lead_x: LEAD_X_DEFAULT,
            offer_x: OFFER_X_DEFAULT,
            look_s: LOOK_S_DEFAULT,
            horizon_s: HORIZON_H_DEFAULT * 3600.0,
            per_look: PER_LOOK_DEFAULT,
            git_max: GIT_MAX_DEFAULT,
            lift_s: super::idleassigned::STANDDOWN_LIFT_S,
        }
    }

    fn multiple(&self, rung: &str) -> f64 {
        match rung {
            "lead" => self.lead_x,
            "offer" => self.offer_x.max(self.lead_x),
            _ => 1.0,
        }
    }
}

/// `P1=120` words to {priority: value in seconds}, each scaled by `unit_s`; a word that does not read, or a value
/// not above zero, is no entry. One reader for every `P<n>=<number>` word setting in the crate: the first-commit
/// clock's minutes (`parse_windows`) and `tasks.due_max_h`'s hours (`parse_hours`) differ only in the scale.
pub fn parse_words(words: &[String], unit_s: f64) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for w in words {
        let Some((p, m)) = w.trim().split_once('=') else { continue };
        let (p, m) = (p.trim().to_ascii_uppercase(), m.trim().parse::<f64>().ok());
        if let Some(m) = m.filter(|m| m.is_finite() && *m > 0.0) {
            if !p.is_empty() {
                out.insert(p, m * unit_s);
            }
        }
    }
    out
}

/// `P1=120` words to {priority: window seconds}; a word that does not read, or a window not above zero, is no window.
pub fn parse_windows(words: &[String]) -> BTreeMap<String, f64> {
    parse_words(words, 60.0)
}

/// `P1=6` words to {priority: hours in seconds}; the reader of `tasks.due_max_h`. A word that does not read, or a
/// limit not above zero, names no limit, so a priority left out has no furthest date.
pub fn parse_hours(words: &[String]) -> BTreeMap<String, f64> {
    parse_words(words, 3600.0)
}

/// One owned row on the clock.
#[derive(Clone, Debug, PartialEq)]
pub struct Clocked {
    pub id: String,
    pub owner: String,
    pub project: Option<String>,
    pub priority: String,
    pub title: String,
    /// The clock start, epoch seconds (filing or last custody change).
    pub start: f64,
    pub window_s: f64,
    /// The evidence that started it, or None.
    pub started: Option<String>,
    pub landed: Option<String>,
    pub unknown: bool,
}

#[derive(Default)]
struct ClockState {
    rows: BTreeMap<String, Clocked>,
    /// Why the last look could not read the checkout or the rows (UNKNOWN: nothing pages).
    unread: Option<String>,
    failed: Option<BTreeMap<String, String>>,
}

/// A checkout to ask, the oldest clock start among the rows it may hold, and those row ids.
type Checkouts = BTreeMap<PathBuf, (f64, BTreeSet<String>)>;

/// The registry is read ONCE (`registry`: Err where it does not read, and then every row's project is UNKNOWN — a
/// registry that does not read answers no project's folder). What is asked of a project is commitproof
/// `project_checkouts` itself, which is not widened here: it decides what counts as proof of a close. What rowclock
/// adds is only what it does with the answer — a registered folder that is no git repository keeps the registered
/// projects whose folder lies below it, so a commit in one of them still starts the row.
///
/// A row whose project had no repository read at all is UNKNOWN (`Err`'s answer for the whole pass, and for a
/// registered folder that is gone or that holds nothing): the page would claim a look that never happened. A project
/// the registry does not know keeps its page exactly as before (task/9103's shape).
fn project_reads(
    root: &Path,
    bound: Option<&Path>,
    next: &BTreeMap<String, Clocked>,
    registry: Result<&Map<String, Value>, &String>,
) -> (Checkouts, BTreeSet<String>) {
    let Ok(population) = registry else {
        // A registry that does not read: no project's folder is known, so nothing of any row was read.
        let unknown_rows: BTreeSet<String> = next
            .iter()
            .filter(|(_, c)| c.started.is_none())
            .filter(|(_, c)| c.project.as_deref().is_some_and(|p| !p.is_empty()))
            .map(|(id, _)| id.clone())
            .collect();
        return (BTreeMap::new(), unknown_rows);
    };
    let sub_repos = |canon: &Path| -> Vec<PathBuf> {
        population
            .values()
            .filter_map(|r| r.get("path").and_then(Value::as_str))
            .filter_map(|p| {
                let cand = std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
                (cand.starts_with(canon) && cand != canon && crate::vcs::common_of(&cand).is_some()).then_some(cand)
            })
            .collect()
    };
    // The registry's record for the project, by its key or by the name it authors (lanes::lead_of's own rule): a row
    // names its project, which is not always the registry's key.
    let path_of = |project: &str| -> Option<&str> {
        population
            .get(project)
            .or_else(|| population.values().find(|r| r.get("name").and_then(Value::as_str) == Some(project)))
            .and_then(|r| r.get("path"))
            .and_then(Value::as_str)
    };
    let settings = values(root);
    let fab_home = settings.get("tasks.fab_home").and_then(Value::as_str).unwrap_or("");
    let bound_canon = bound.map(|r| std::fs::canonicalize(r).unwrap_or_else(|_| r.to_path_buf()));
    let mut projects: BTreeMap<&str, Vec<PathBuf>> = BTreeMap::new();
    // The registered projects below a plain folder, asked once per distinct folder.
    let mut below: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut per_checkout: Checkouts = BTreeMap::new();
    let mut unknown_rows: BTreeSet<String> = BTreeSet::new();
    for (id, c) in next.iter().filter(|(_, c)| c.started.is_none()) {
        let Some(project) = c.project.as_deref().filter(|p| !p.is_empty()) else { continue };
        let checkouts = projects
            .entry(project)
            .or_insert_with(|| crate::commitproof::project_checkouts(root, project, fab_home));
        let mut any_read = false;
        for checkout in checkouts.iter() {
            let canon = std::fs::canonicalize(checkout).unwrap_or_else(|_| checkout.to_path_buf());
            if bound_canon.as_ref().is_some_and(|b| *b == canon) {
                // The bound checkout is read by [`apply_bound_repo_evidence`], so a repository of the row was read
                // even though this loop skips it.
                any_read = true;
                continue;
            }
            if crate::vcs::common_of(&canon).is_some() {
                any_read = true;
                let slot = per_checkout.entry(canon).or_insert((f64::INFINITY, BTreeSet::new()));
                slot.0 = slot.0.min(c.start);
                slot.1.insert(id.clone());
                continue;
            }
            // A registered folder that is no git repository: a plain folder that holds repositories and is none.
            if canon.is_dir() {
                for sub in below.entry(canon.clone()).or_insert_with(|| sub_repos(&canon)) {
                    let slot = per_checkout.entry(sub.clone()).or_insert((f64::INFINITY, BTreeSet::new()));
                    slot.0 = slot.0.min(c.start);
                    slot.1.insert(id.clone());
                    any_read = true;
                }
            }
        }
        // No repository of the project was read: UNKNOWN, nothing pages for this row. Where the registry names no
        // folder for the project at all, the page stands as before (task/9103's shape).
        if !any_read && path_of(project).is_some() {
            unknown_rows.insert(id.clone());
        }
    }
    (per_checkout, unknown_rows)
}

fn s<'a>(row: &'a Map<String, Value>, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("")
}

/// A sha-shaped token (asks.rs `is_sha_token`: 7 to 40 lower hex with a digit and a letter) or a fab job id.
fn proofs(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|tok| {
        tok.strip_prefix("job_").is_some_and(|rest| rest.len() >= 8 && is_hex(rest))
            || is_sha_token(tok)
    })
}

/// Upper bound for `git log` on the shared bones clock thread, and its stdout/stderr cap.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_OUTPUT_MAX: usize = 8 * 1024 * 1024;

/// Token delimiter predicate shared by [`cites`] and [`first_citing_commits`] so both match identical whole tokens.
fn is_token_sep(c: char) -> bool {
    !(c.is_alphanumeric() || c == '/' || c == '_' || c == '-')
}

/// Whether `text` names `row_id` as a whole token (commitproof `message_cites`).
pub fn cites(text: &str, row_id: &str) -> bool {
    text.split(is_token_sep).any(|tok| tok == row_id)
}

/// First commit sha in `commits` whose message cites each row id in `wanted`, in one pass (`O(commits + wanted)`).
fn first_citing_commits<'a>(
    commits: &'a [(String, String)],
    wanted: &HashSet<&str>,
) -> HashMap<&'a str, &'a str> {
    let mut found: HashMap<&'a str, &'a str> = HashMap::new();
    if wanted.is_empty() || commits.is_empty() {
        return found;
    }
    for (sha, msg) in commits {
        for tok in msg.split(is_token_sep) {
            if wanted.contains(tok) {
                found.entry(tok).or_insert(sha.as_str());
            }
        }
        if found.len() == wanted.len() {
            break;
        }
    }
    found
}

/// Apply checkout lane bindings and git commit citations to unstarted entries of `rows` in place.
fn apply_git_evidence(
    rows: &mut BTreeMap<String, Clocked>,
    commits: &[(String, String)],
    bound: &BTreeSet<String>,
) {
    for (id, entry) in rows.iter_mut() {
        if entry.started.is_none() && bound.contains(id) {
            entry.started = Some("a lane is bound to it (fab work claim)".to_owned());
        }
    }
    if commits.is_empty() {
        return;
    }
    let cited = {
        let unstarted: HashSet<&str> = rows
            .iter()
            .filter(|(_, entry)| entry.started.is_none())
            .map(|(id, _)| id.as_str())
            .collect();
        first_citing_commits(commits, &unstarted)
    };
    for (id, sha) in cited {
        if let Some(entry) = rows.get_mut(id) {
            entry.started = Some(format!("commit {} names it", sha.get(..12).unwrap_or(sha)));
        }
    }
}

/// The clock start: the filing, or the last custody change or the end of a stand-down after it (`standdown_end`, so the
/// time a reason re-test was owed counts as held too).
fn clock_start(row: &Map<String, Value>, lift_s: f64) -> Option<f64> {
    let filed = row.get("created").and_then(parse_ts_epoch).or_else(|| row.get("ts").and_then(parse_ts_epoch))?;
    let custody = [row.get("custody_updated").and_then(parse_ts_epoch), row.get("takeover").and_then(|t| t.get("ts")).and_then(parse_ts_epoch)];
    let lapsed = row.get("standdown").and_then(Value::as_object).and_then(|sd| crate::actuator::standdown_end(sd, lift_s));
    Some(custody.into_iter().chain([lapsed]).flatten().fold(filed, f64::max))
}

/// The proof-shaped tokens of the owner's own comments, in order.
fn owner_proofs<'a>(row: &'a Map<String, Value>, owner: &'a str) -> impl Iterator<Item = &'a str> {
    let comments = row.get("comments").and_then(Value::as_array).into_iter().flatten();
    comments
        .filter(move |c| c.get("by").and_then(Value::as_str).unwrap_or("").trim().eq_ignore_ascii_case(owner))
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .flat_map(proofs)
}

/// Evidence on the row itself: a recorded lane, or an owner comment with a sha (not asked of git here) or job id.
fn row_evidence(row: &Map<String, Value>, owner: &str) -> Option<String> {
    if let Some(lane) = crate::commitproof::row_lanes(row).into_iter().next() {
        return Some(format!("lane/{lane} recorded on the row"));
    }
    owner_proofs(row, owner).next().map(|proof| format!("the owner's comment names {proof}"))
}

fn row_landed(row: &Map<String, Value>) -> Option<String> {
    let sha = row.get("landed").and_then(Value::as_object)?.get("sha").and_then(Value::as_str)?.trim();
    (!sha.is_empty()).then(|| format!("its landing record names {sha}"))
}

/// The shas one row rests on: those of its owner's comments, and the full ones of its next step.
struct Named<'a> {
    said: Vec<&'a str>,
    next: Vec<&'a str>,
}

/// The shas `row` rests on, None when a lane or a job id starts it anyway or it names none.
fn named_shas<'a>(row: &'a Map<String, Value>, owner: &'a str) -> Option<Named<'a>> {
    let said: Vec<&str> = owner_proofs(row, owner).collect();
    if said.iter().any(|t| t.starts_with("job_")) || !crate::commitproof::row_lanes(row).is_empty() {
        return None;
    }
    let next: Vec<&str> = proofs(s(row, "next")).filter(|t| t.len() == 40).collect();
    (!said.is_empty() || !next.is_empty()).then_some(Named { said, next })
}

/// Every sha the rows `of` one project name.
fn all_shas<'a>(of: &[(String, Named<'a>)]) -> BTreeSet<&'a str> {
    of.iter().flat_map(|(_, n)| n.said.iter().chain(&n.next).copied()).collect()
}

/// Which of `shas` (hex words only) name a commit `repo` holds, from one `git cat-file`.
fn known_commits<'a>(repo: &Path, shas: &BTreeSet<&'a str>) -> Result<HashSet<&'a str>, String> {
    if shas.is_empty() {
        return Ok(HashSet::new());
    }
    let asked: String = shas.iter().map(|t| format!("{t}^{{commit}}\n")).collect();
    let said = git_fed(repo, &["cat-file", "--batch-check=%(objecttype)"], Some(asked.as_bytes()))?;
    if said.lines().count() != shas.len() {
        return Err(format!("git cat-file in {} answered {} of {} names", repo.display(), said.lines().count(), shas.len()));
    }
    Ok(shas.iter().copied().zip(said.lines()).filter(|(_, kind)| *kind == "commit").map(|(t, _)| t).collect())
}

/// Hold the shas the rows of `next` name against git: a commit it knows starts the row, and a comment whose
/// full shas every checkout asked denies no longer does.
fn weigh_named_shas(next: &mut BTreeMap<String, Clocked>, rows: &BTreeMap<String, Arc<Map<String, Value>>>, root: &Path, fab_home: &str, bound: Option<&Path>) {
    let mut named: BTreeMap<Option<String>, Vec<(String, Named)>> = BTreeMap::new();
    for (id, c) in next.iter() {
        let Some(row) = rows.get(id) else { continue };
        if let Some(n) = named_shas(row, s(row, "owner")) {
            named.entry(c.project.clone()).or_default().push((id.clone(), n));
        }
    }
    if named.is_empty() {
        return;
    }
    let every: BTreeSet<&str> = named.values().flat_map(|of| all_shas(of)).collect();
    let mut here = HashSet::new();
    let mut here_read = true;
    if let Some(repo) = bound {
        match known_commits(repo, &every) {
            Ok(k) => here = k,
            Err(_) => here_read = false,
        }
    }
    for (project, of) in &named {
        let own = project.as_deref().map(|p| crate::commitproof::project_checkouts(root, p, fab_home)).unwrap_or_default();
        let asked = all_shas(of);
        let mut known = here.clone();
        let mut all_read = here_read && !own.is_empty();
        for repo in &own {
            match known_commits(repo, &asked) {
                Ok(k) => known.extend(k),
                Err(_) => all_read = false,
            }
        }
        for (id, n) in of {
            let Some(c) = next.get_mut(id) else { continue };
            if let Some(t) = n.said.iter().find(|t| known.contains(*t)) {
                c.started = Some(format!("the owner's comment names {t}"));
            } else if let Some(t) = n.next.iter().find(|t| known.contains(*t)) {
                c.started = Some(format!("its next step names commit {t}"));
            } else if all_read && n.said.iter().all(|t| t.len() == 40) {
                c.started = None;
            }
        }
    }
}

pub fn clocked(rows: &BTreeMap<String, Arc<Map<String, Value>>>, commits: &[(String, String)], bound: &BTreeSet<String>, now: f64, k: &Knobs) -> BTreeMap<String, Clocked> {
    let mut out = BTreeMap::new();
    for (id, row) in rows {
        if !matches!(s(row, "kind"), "" | "task") || !matches!(s(row, "status"), "open" | "in_progress") {
            continue;
        }
        // The row's status is its current word and comes first: a reopen (the repeat detector sets state open and
        // keeps the closed object, lib.rs:792) leaves a stale close behind, and a row open now is not dropped by it.
        // Only a row with no status word is judged by its close keys (a legacy close is status + closed_at).
        let status = s(row, "status");
        if matches!(status, "closed" | "archived")
            || (status.is_empty() && (row.get("closed").is_some_and(|c| !c.is_null()) || row.get("closed_at").is_some_and(|c| !c.is_null())))
        {
            continue;
        }
        if super::offer::is_waiting(row, now).is_some() {
            continue;
        }
        let owner = s(row, "owner");
        if owner.is_empty() || owner.eq_ignore_ascii_case("UNOWNED") {
            continue;
        }
        let priority = s(row, "priority").to_ascii_uppercase();
        let Some(&window_s) = k.windows.get(&priority) else { continue };
        if crate::actuator::stood_down(row, now, k.lift_s).is_some() {
            continue;
        }
        let Some(start) = clock_start(row, k.lift_s) else { continue };
        if now - start > k.horizon_s {
            continue;
        }
        let started = row_evidence(row, owner);
        let project = [s(row, "project"), s(row, "about")].into_iter().find(|p| !p.is_empty()).map(str::to_owned);
        let title: String = s(row, "title").chars().take(120).collect();
        let landed = row_landed(row);
        out.insert(id.clone(), Clocked { id: id.clone(), owner: owner.to_owned(), project, priority, title, start, window_s, started, landed, unknown: false });
    }
    apply_git_evidence(&mut out, commits, bound);
    out
}

fn git_out(repo: &Path, args: &[&str]) -> Result<String, String> {
    git_fed(repo, args, None)
}

fn git_fed(repo: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<String, String> {
    let verb = args.first().copied().unwrap_or("");
    // The same git argv the raw Command ran (`git <QUIET_GIT> -C <repo> <args>`; `-C` and the quiet
    // globals parse in any order before the verb), through crate::git::Git so the call is bounded, honours
    // the thread's git-bin override, and keeps the env the raw call set. `raw` keeps the answer untrimmed,
    // as `Bounded::out_text` gave it.
    let mut cmd = Vec::with_capacity(args.len() + fleetd_infra::child::QUIET_GIT.len());
    cmd.extend_from_slice(fleetd_infra::child::QUIET_GIT);
    cmd.extend_from_slice(args);
    let ran = crate::git::Git { timeout: GIT_TIMEOUT }.call(repo, &cmd, crate::git::How {
        stdin,
        raw: true,
        read: true,
        env: &[("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_NO_LAZY_FETCH", "1")],
        ..crate::git::How::default()
    });
    if ran.code == -1 {
        // code -1 is "did not run" or the bound's kill; the err text names which, as the raw call's two
        // failure arms did.
        return Err(if ran.err.contains("did not finish") {
            format!("git {verb} in {} ran past {}s", repo.display(), GIT_TIMEOUT.as_secs())
        } else {
            let why = ran.err.strip_prefix("git did not run: ").unwrap_or(ran.err.as_str());
            format!("git did not run in {}: {why}", repo.display())
        });
    }
    if ran.code != 0 {
        return Err(format!(
            "git {verb} in {}: {}",
            repo.display(),
            ran.err.lines().next().unwrap_or("failed")
        ));
    }
    if ran.out.len() >= GIT_OUTPUT_MAX {
        return Err(format!(
            "git {verb} in {} exceeded {} byte output cap",
            repo.display(),
            GIT_OUTPUT_MAX
        ));
    }
    Ok(ran.out)
}

/// Max `--grep=<id>` patterns per `git log` call so argv stays small even with many unstarted rows.
const CITED_GREP_BATCH: usize = 100;

/// The (sha, message) records of a `--format=%H%x1f%B%x1e` `git log` listing.
fn commit_records(text: &str) -> Vec<(String, String)> {
    text.split('\x1e')
        .filter_map(|rec| {
            let (sha, msg) = rec.trim_start_matches('\n').split_once('\x1f')?;
            (!sha.is_empty()).then(|| (sha.to_owned(), msg.to_owned()))
        })
        .collect()
}

/// Read `(sha, message)` of commits on `refs` whose message carries any of `ids` as a literal (`--fixed-strings`),
/// chunked by [`CITED_GREP_BATCH`] so argv stays bounded. Whole-token matching stays [`first_citing_commits`]'s.
fn cited_commits_in(
    repo: &Path,
    refs: &[&str],
    since: f64,
    max: usize,
    ids: &BTreeSet<String>,
) -> Result<Vec<(String, String)>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let id_list: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for chunk in id_list.chunks(CITED_GREP_BATCH) {
        let mut owned: Vec<String> = Vec::with_capacity(refs.len() + chunk.len() + 5);
        owned.push("log".to_owned());
        owned.extend(refs.iter().map(|r| (*r).to_owned()));
        owned.push("--fixed-strings".to_owned());
        if since > 0.0 {
            owned.push(format!("--since=@{}", since.floor() as i64));
        }
        owned.push(format!("-n{max}"));
        for id in chunk {
            owned.push(format!("--grep={id}"));
        }
        owned.push("--format=%H%x1f%B%x1e".to_owned());
        let args: Vec<&str> = owned.iter().map(String::as_str).collect();
        let text = git_out(repo, &args)?;
        out.extend(commit_records(&text));
    }
    Ok(out)
}

/// One read of a project's own checkout: (sha, message) of every commit on ANY ref whose message carries one of `ids`
/// as a literal, at most `max`. `--all` covers every lane, remote and tag the checkout holds; one `--grep` per wanted
/// row id keeps it a single call per checkout for the whole pass's rows of that checkout, never one per row. The
/// whole-token rule stays [`first_citing_commits`]'s: the grep only bounds what git prints.
fn cited_commits(repo: &Path, since: f64, max: usize, ids: &BTreeSet<String>) -> Result<Vec<(String, String)>, String> {
    cited_commits_in(repo, &["--all"], since, max, ids)
}

/// The row ids a lane is bound to in the checkout's config (`branch.lane/<name>.fabTask`).
fn bound_rows(repo: &Path) -> BTreeSet<String> {
    let Some((_, common)) = crate::vcs::common_of(repo) else { return BTreeSet::new() };
    crate::paused::lane_bindings(&common).iter().map(|(_, task)| task.clone()).collect()
}

/// Before when a "began" mark no longer holds a row for its owner (`runnext.began_stale_h`); None: it always holds (the
/// setting is 0, or the row is P0). The row move's judge and its door ([`started`]) both ask here.
pub fn began_cutoff(values: &Map<String, Value>, priority: Option<&str>, now: f64) -> Option<f64> {
    let hours = values.get("runnext.began_stale_h").and_then(Value::as_f64).unwrap_or(24.0);
    (hours > 0.0 && priority != Some("P0")).then_some(now - hours * 3600.0)
}

pub fn next_step_holds(row: &Map<String, Value>, cutoff: f64) -> Option<Began> {
    let at = row.get("next_at").and_then(Value::as_f64).filter(|t| t.is_finite())?;
    (at >= cutoff).then(|| Began::Stands(format!("its next step was set {}", clock_hm(at))))
}

/// What the row move's door found of work on a row.
pub enum Began {
    /// The row stays with its owner, and why.
    Stands(String),
    /// It may go; what its owner began and left (lanes and commits), for the row's note.
    Left(Vec<String>),
}

/// The checkouts of `row`'s project. Err where it names none, or none of them reads.
fn row_checkouts(root: &Path, settings: &Map<String, Value>, row: &Map<String, Value>) -> Result<Vec<PathBuf>, String> {
    let owners = fleetd_seats::record::record_read(root, s(row, "owner")).ok().flatten()
        .and_then(|r| r.get("project").and_then(Value::as_str).map(str::to_owned));
    let project = [s(row, "project"), s(row, "about"), owners.as_deref().unwrap_or("")].into_iter().find(|p| !p.is_empty())
        .ok_or("the row names no project")?;
    let fab_home = settings.get("tasks.fab_home").and_then(Value::as_str).unwrap_or("");
    let key = crate::custodyserve::project_key(root, Some(project)).unwrap_or_else(|| project.to_owned());
    let repos: Vec<PathBuf> = crate::commitproof::project_checkouts(root, &key, fab_home).into_iter().filter(|r| crate::vcs::common_of(r).is_some()).collect();
    if repos.is_empty() { Err(format!("no checkout of {project} reads")) } else { Ok(repos) }
}

/// The commits on the trunk of `row`'s project whose message names it, newest first, each with its time and its message:
/// one bounded `git log` a checkout, from the day the row was made.
pub(super) fn on_trunk(root: &Path, row: &Map<String, Value>) -> Result<Vec<(String, f64, String)>, String> {
    let settings = values(root);
    let ids = BTreeSet::from([s(row, "id").to_owned()]);
    let since: Vec<String> = row.get("created").and_then(Value::as_f64).map(|at| format!("--since=@{}", at as i64)).into_iter().collect();
    let mut out: Vec<(String, f64, String)> = Vec::new();
    for repo in row_checkouts(root, &settings, row)? {
        let Some(trunk) = fleetd_infra::trunk::start_from(&repo, None)? else { continue };
        for commit in cited_commits_pass(&repo, &[&trunk.name, "--no-merges"], Knobs::of(&settings).git_max, &ids, &since)? {
            if cites(&commit.2, s(row, "id")) && !out.iter().any(|(sha, ..)| *sha == commit.0) {
                out.push(commit);
            }
        }
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    Ok(out)
}

/// With no `cutoff` any of it, of any age, stands. With one ([`began_cutoff`]) only a live lease on the row's lane or a
/// commit made since does; the rest is named and left.
pub fn started(root: &Path, bound: Option<&Path>, row: &Map<String, Value>, cutoff: Option<f64>) -> Result<Began, String> {
    started_with_grants(root, bound, row, cutoff, None)
}

pub fn started_with_grants(
    root: &Path,
    bound: Option<&Path>,
    row: &Map<String, Value>,
    cutoff: Option<f64>,
    index: Option<&super::lanefill::GrantTaskIndex>,
) -> Result<Began, String> {
    let id = s(row, "id");
    if !id.is_empty() {
        let owned;
        let rows = match index {
            Some(_) => None,
            None => { owned = crate::custody::read_grants_raw(root)?; Some(&owned) }
        };
        let now = crate::clock::now();
        let mut cache = super::lanefill::StandingLaneCache::default();
        let mut live = match index {
            Some(ix) => super::lanefill::blocking_lanes_for_row_indexed(root, ix, now, id, None, &mut cache),
            None => super::lanefill::blocking_lanes_for_row(root, rows.unwrap(), now, id, None, &mut cache),
        };
        let owner = s(row, "owner");
        if live.is_empty() && !owner.is_empty() {
            let by_owner = match index {
                Some(ix) => super::lanefill::blocking_lanes_for_row_indexed(root, ix, now, id, Some(owner), &mut cache),
                None => super::lanefill::blocking_lanes_for_row(root, rows.unwrap(), now, id, Some(owner), &mut cache),
            };
            live = by_owner;
        }
        if !live.is_empty() {
            let noun = if live.len() == 1 { "lane" } else { "lanes" };
            let named: Vec<String> = live.iter().map(|(lane, holder)| {
                if holder.is_empty() { lane.clone() } else { format!("{lane} ({holder})") }
            }).collect();
            return Ok(Began::Stands(format!("live {noun} {} stands for it", named.join(", "))));
        }
    }
    if cutoff.is_none() {
        if let Some(why) = row_evidence(row, s(row, "owner")) {
            return Ok(Began::Stands(why));
        }
    }
    let settings = values(root);
    let mut repos = row_checkouts(root, &settings, row)?;
    repos.extend(bound.map(Path::to_path_buf));
    let next_shas: Vec<&str> = proofs(s(row, "next")).filter(|t| !t.starts_with("job_")).collect();
    let note_shas: Vec<&str> = proofs(s(row, "note")).filter(|t| !t.starts_with("job_")).collect();
    // An aged row's owner comments are not taken at their word: git says how old each commit they name is.
    let said: Vec<&str> = cutoff.map_or_else(Vec::new, |_| owner_proofs(row, s(row, "owner")).filter(|t| !t.starts_with("job_")).collect());
    let asked_shas: BTreeSet<&str> = next_shas.iter().chain(&note_shas).chain(&said).copied().collect();
    let max = Knobs::of(&settings).git_max;
    let wanted = BTreeSet::from([id.to_owned()]);
    let mut lanes: BTreeSet<String> = cutoff.map_or_else(BTreeSet::new, |_| crate::commitproof::row_lanes(row).into_iter().collect());
    let mut left = BTreeSet::new();
    for repo in &repos {
        let of_row: Vec<String> = crate::vcs::common_of(repo).map_or_else(Vec::new, |(_, common)| {
            crate::paused::lane_bindings(&common).iter().filter(|(_, task)| task == id).map(|(lane, _)| lane.clone()).collect()
        });
        if cutoff.is_none() && !of_row.is_empty() {
            return Ok(Began::Stands("a lane is bound to it (fab work claim)".to_owned()));
        }
        lanes.extend(of_row);
        let known = if asked_shas.is_empty() { HashSet::new() } else { known_commits(repo, &asked_shas)? };
        if let Some(since) = cutoff {
            for sha in &known {
                // goal/12: a commit's time is immutable, so the shared `revlist_cache::commit_time` answers a
                // repeat with no git (a short hex word bypasses the cache and reads live, exactly as before).
                let at = fleetd_infra::revlist_cache::commit_time(repo, sha, || {
                    git_out(repo, &["log", "-1", "--format=%ct", sha])
                        .and_then(|t| t.trim().parse::<i64>().map_err(|_| format!("the date of commit {sha} did not read")))
                })?;
                if at as f64 >= since {
                    return Ok(Began::Stands(format!("commit {sha}, which it names, is younger than runnext.began_stale_h")));
                }
                left.insert(format!("commit {sha}"));
            }
            if cited_commits(repo, since, max, &wanted)?.iter().any(|(_, msg)| cites(msg, id)) {
                return Ok(Began::Stands("a commit younger than runnext.began_stale_h names it".to_owned()));
            }
        } else {
            if let Some(t) = next_shas.iter().find(|t| known.contains(*t)) {
                return Ok(Began::Stands(format!("its next step names commit {t}")));
            }
            if let Some(t) = note_shas.iter().find(|t| known.contains(*t)) {
                return Ok(Began::Stands(format!("its note names commit {t}")));
            }
        }
        let commits = cited_commits(repo, 0.0, max, &wanted)?;
        if let Some((sha, _)) = commits.iter().find(|(_, msg)| cites(msg, id)) {
            let sha = sha.get(..12).unwrap_or(sha);
            if cutoff.is_none() {
                return Ok(Began::Stands(format!("commit {sha} names it")));
            }
            left.insert(format!("commit {sha}"));
        }
    }
    let Some(since) = cutoff else { return Ok(Began::Left(Vec::new())) };
    if !lanes.is_empty() {
        let grants = crate::custody::read_grants_raw(root)?;
        let now = crate::clock::now();
        for lane in &lanes {
            let of_lane = format!(":{lane}");
            if grants.iter().any(|(k, v)| k.starts_with("worktree:") && k.ends_with(&of_lane) && fleetd_infra::claimsbook::live(v, now)) {
                return Ok(Began::Stands(format!("lane/{lane} is leased")));
            }
            for repo in &repos {
                let refs = [format!("refs/heads/lane/{lane}"), format!("refs/remotes/*/lane/{lane}")];
                let tips = git_out(repo, &["for-each-ref", "--format=%(committerdate:unix)", &refs[0], &refs[1]])?;
                if tips.lines().any(|at| at.trim().parse::<f64>().is_ok_and(|at| at >= since)) {
                    return Ok(Began::Stands(format!("lane/{lane} has a commit younger than runnext.began_stale_h")));
                }
            }
            left.insert(format!("lane/{lane}"));
        }
    }
    Ok(Began::Left(left.into_iter().collect()))
}

pub struct PlaceFacts {
    /// The newest tip epoch of each lane ref the place holds (`lane/<name>` under heads and remotes), from ONE
    /// `git for-each-ref` of the place.
    lane_tips: BTreeMap<String, f64>,
    /// (sha, epoch, message) of the commits on ANY ref whose message cites any row id of the pass, from ONE
    /// `git log --all` of the place (the `-n` cap keeps it bounded, as [`cited_commits_in`]'s does).
    cited: Vec<(String, f64, String)>,
    /// Epoch of each sha the pass's rows name (next/note/owner comments) that this place knows, from ONE
    /// `git cat-file --batch-check` and ONE `git log --no-walk`.
    named: HashMap<String, f64>,
    /// The row ids lanes of this place's config are bound to (`fab work claim --task`), read from its files.
    bound: BTreeSet<String>,
}

/// What one judged row resolved to: the project it names and the indexes of that project's registered places.
struct RowPlaces {
    project: Option<String>,
    places: Vec<usize>,
}

/// The git a whole pass needs, read ONCE per registered place: one `git for-each-ref`, one `git log --all`, one
/// `git cat-file` and one `git log --no-walk` per place, and NOTHING per row. [`PassIndex::judge`] answers every
/// row from these reads, so a pass over N rows starts the same git processes as a pass over one.
pub struct PassIndex {
    /// The oldest cutoff among the rows the pass judges (kept for the caller's record; the reads take no since).
    pub since: Option<f64>,
    places: Vec<PlaceFacts>,
    rows: HashMap<String, RowPlaces>,
    /// Lanes a live lease holds (the `worktree:<repo>:<lane>` resources of the lease book), read once with the
    /// pass's own `now`, as [`started_with_grants`]'s per-row check read it per lane.
    leased: BTreeSet<String>,
}

impl PassIndex {
    /// Read the git the judged rows need, once: the registered places of the projects the rows name (the registry's
    /// own checkouts and their declared extras — never every checkout under a folder), one set of git reads per
    /// place, and the row ids, named shas and projects the rows carry. A place whose git does not read fails the
    /// pass, as [`started_with_grants`] always did; a project with no registered place answers nothing and fails
    /// nothing. `grants` is the lease book the pass read once; `now` the pass's own clock.
    pub fn build(
        root: &Path,
        rows: &BTreeMap<String, Arc<Map<String, Value>>>,
        settings: &Map<String, Value>,
        grants: &Map<String, Value>,
        now: f64,
    ) -> Result<Self, String> {
        let mut since: Option<f64> = None;
        let mut ids = BTreeSet::new();
        let mut named_shas = BTreeSet::new();
        let mut projects: BTreeSet<String> = BTreeSet::new();
        let mut rows_out: HashMap<String, RowPlaces> = HashMap::new();
        for (id, row) in rows {
            if super::row_ended(row) { continue; }
            let state = row.get("state").and_then(Value::as_str).unwrap_or("").trim();
            if !matches!(state, "active" | "in_progress") { continue; }
            // A row filed with neither tag is asked in its owner's project, as [`started_with_grants`] reads it.
            let owners = fleetd_seats::record::record_read(root, s(row, "owner")).ok().flatten()
                .and_then(|r| r.get("project").and_then(Value::as_str).map(str::to_owned));
            let project = [s(row, "project"), s(row, "about"), owners.as_deref().unwrap_or("")].into_iter()
                .find(|p| !p.is_empty()).map(str::to_owned);
            if let Some(p) = &project { projects.insert(p.clone()); }
            rows_out.insert(id.clone(), RowPlaces { project, places: Vec::new() });
            // The reads cover every active row's ids and named shas; `since` is the oldest cutoff of the rows a
            // cutoff judges (a P0 row or a setting of 0 judges none, and holds its row for ever).
            let priority = row.get("priority").and_then(Value::as_str);
            if let Some(cutoff) = began_cutoff(settings, priority, now) {
                since = Some(since.map_or(cutoff, |m: f64| m.min(cutoff)));
                ids.insert(id.clone());
                named_shas.extend(proofs(s(row, "next")).filter(|t| !t.starts_with("job_")).map(str::to_owned));
                named_shas.extend(proofs(s(row, "note")).filter(|t| !t.starts_with("job_")).map(str::to_owned));
                named_shas.extend(owner_proofs(row, s(row, "owner")).filter(|t| !t.starts_with("job_")).map(str::to_owned));
            }
        }
        // The lanes a live lease holds: the lease book read once, judged at the pass's own `now`.
        let mut leased = BTreeSet::new();
        for (k, v) in grants {
            if let Some((_, lane)) = k.strip_prefix("worktree:").and_then(|r| r.rsplit_once(':')) {
                if !lane.is_empty() && fleetd_infra::claimsbook::live(v, now) {
                    leased.insert(lane.to_owned());
                }
            }
        }
        let git_max = Knobs::of(settings).git_max;
        if ids.is_empty() {
            return Ok(Self { since, places: Vec::new(), rows: rows_out, leased });
        }
        let since_arg: Vec<String> = since.map(|t| vec![format!("--since=@{}", t as i64)]).unwrap_or_default();
        let fab_home = settings.get("tasks.fab_home").and_then(Value::as_str).unwrap_or("");
        // The registered places only: the projects the rows name, each resolved to its key, read through
        // [`crate::commitproof::project_checkouts`] (registered checkout + declared extras). Deduped by git common
        // dir, so a worktree and its main are read once; two projects that name one checkout share its reads.
        let mut places: Vec<Place> = Vec::new();
        let mut common_to_idx: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut place_of_project: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for project in &projects {
            let key = crate::custodyserve::project_key(root, Some(project)).unwrap_or_else(|| project.clone());
            let mut idx = Vec::new();
            for repo in crate::commitproof::project_checkouts(root, &key, fab_home) {
                let Some((_, common)) = crate::vcs::common_of(&repo) else { continue };
                let at = match common_to_idx.get(&common) {
                    Some(at) => *at,
                    None => {
                        let at = places.len();
                        places.push(Place { repo, common: common.clone() });
                        common_to_idx.insert(common, at);
                        at
                    }
                };
                if !idx.contains(&at) { idx.push(at); }
            }
            place_of_project.insert(project.clone(), idx);
        }
        for rp in rows_out.values_mut() {
            if let Some(p) = &rp.project {
                if let Some(idx) = place_of_project.get(p) { rp.places = idx.clone(); }
            }
        }
        let named: BTreeSet<&str> = named_shas.iter().map(String::as_str).collect();
        let mut out = Vec::with_capacity(places.len());
        for place in &places {
            out.push(PlaceFacts {
                lane_tips: lane_tip_times(&place.repo)?,
                cited: cited_commits_pass(&place.repo, &["--all"], git_max, &ids, &since_arg)?,
                named: named_commit_dates(&place.repo, &named)?,
                bound: bound_rows(&place.common),
            });
        }
        Ok(Self { since, places: out, rows: rows_out, leased })
    }

    /// Judge one row from the reads [`PassIndex::build`] made: the answers [`started_with_grants`] gives, from
    /// the index instead of git. `gindex` is the lease book's task index and `standing` the shared standing-lane
    /// cache the pass holds, so a lane several rows hold is read once for the whole pass (its git is cached by
    /// [`super::lanefill::StandingLaneCache`], never per row).
    pub fn judge(
        &self,
        root: &Path,
        row: &Map<String, Value>,
        cutoff: Option<f64>,
        gindex: &super::lanefill::GrantTaskIndex,
        standing: &mut super::lanefill::StandingLaneCache,
    ) -> Result<Began, String> {
        if let Some(cutoff) = cutoff {
            if let Some(b) = next_step_holds(row, cutoff) {
                return Ok(b);
            }
        }
        let id = s(row, "id");
        if !id.is_empty() {
            let now = crate::clock::now();
            let bl_started = std::time::Instant::now();
            let mut live = super::lanefill::blocking_lanes_for_row_indexed(root, gindex, now, id, None, standing);
            let owner = s(row, "owner");
            if live.is_empty() && !owner.is_empty() {
                live = super::lanefill::blocking_lanes_for_row_indexed(root, gindex, now, id, Some(owner), standing);
            }
            if std::env::var("NOTWHOLE_JUDGE_TIMING").is_ok() && bl_started.elapsed().as_secs_f64() > 0.2 {
                eprintln!("judge {id}: blocking_lanes {:.2} s", bl_started.elapsed().as_secs_f64());
            }
            if !live.is_empty() {
                let noun = if live.len() == 1 { "lane" } else { "lanes" };
                let named: Vec<String> = live.iter().map(|(lane, holder)| {
                    if holder.is_empty() { lane.clone() } else { format!("{lane} ({holder})") }
                }).collect();
                return Ok(Began::Stands(format!("live {noun} {} stands for it", named.join(", "))));
            }
        }
        if cutoff.is_none() {
            if let Some(why) = row_evidence(row, s(row, "owner")) {
                return Ok(Began::Stands(why));
            }
        }
        let Some(rp) = self.rows.get(id) else {
            return Err(format!("{id}: the pass did not judge this row"));
        };
        let Some(project) = rp.project.as_deref() else { return Err("the row names no project".into()) };
        if rp.places.is_empty() {
            return Err(format!("no checkout of {project} reads"));
        }
        let next_shas: Vec<&str> = proofs(s(row, "next")).filter(|t| !t.starts_with("job_")).collect();
        let note_shas: Vec<&str> = proofs(s(row, "note")).filter(|t| !t.starts_with("job_")).collect();
        // An aged row's owner comments are not taken at their word: git says how old each commit they name is.
        let said: Vec<&str> = cutoff.map_or_else(Vec::new, |_| owner_proofs(row, s(row, "owner")).filter(|t| !t.starts_with("job_")).collect());
        let mut lanes: BTreeSet<String> = cutoff.map_or_else(BTreeSet::new, |_| crate::commitproof::row_lanes(row).into_iter().collect());
        let mut left = BTreeSet::new();
        for &pi in &rp.places {
            let facts = &self.places[pi];
            let of_row: Vec<String> = facts.bound.iter().filter(|t| *t == id).cloned().collect();
            if cutoff.is_none() && !of_row.is_empty() {
                return Ok(Began::Stands("a lane is bound to it (fab work claim)".to_owned()));
            }
            lanes.extend(of_row);
            if let Some(since) = cutoff {
                // The shas this row names that the place knows, with their dates: one younger than the cutoff
                // stands; the rest is named and left.
                let mut named_here: Vec<(&str, f64)> = Vec::new();
                for sha in next_shas.iter().chain(&note_shas).chain(&said) {
                    if let Some(at) = facts.named.get(*sha) { named_here.push((*sha, *at)); }
                }
                for (sha, at) in named_here {
                    if at >= since {
                        return Ok(Began::Stands(format!("commit {sha}, which it names, is younger than runnext.began_stale_h")));
                    }
                    left.insert(format!("commit {sha}"));
                }
                if facts.cited.iter().any(|(_, at, msg)| *at >= since && cites(msg, id)) {
                    return Ok(Began::Stands("a commit younger than runnext.began_stale_h names it".to_owned()));
                }
            } else {
                // `.copied()` because the iterator's Item is already `&str`: find's predicate gets `&&str`,
                // and `contains_key` wants a `&str` (String: Borrow<str>), never a `&&str`.
                if let Some(t) = next_shas.iter().copied().find(|t| facts.named.contains_key(*t)) {
                    return Ok(Began::Stands(format!("its next step names commit {t}")));
                }
                if let Some(t) = note_shas.iter().copied().find(|t| facts.named.contains_key(*t)) {
                    return Ok(Began::Stands(format!("its note names commit {t}")));
                }
            }
            if let Some((sha, _, _)) = facts.cited.iter().find(|(_, _, msg)| cites(msg, id)) {
                let sha = sha.get(..12).unwrap_or(sha);
                if cutoff.is_none() {
                    return Ok(Began::Stands(format!("commit {sha} names it")));
                }
                left.insert(format!("commit {sha}"));
            }
        }
        let Some(since) = cutoff else { return Ok(Began::Left(Vec::new())) };
        if !lanes.is_empty() {
            for lane in &lanes {
                if self.leased.contains(lane) {
                    return Ok(Began::Stands(format!("lane/{lane} is leased")));
                }
                let newest = rp.places.iter().filter_map(|&pi| self.places[pi].lane_tips.get(lane).copied()).fold(f64::NEG_INFINITY, f64::max);
                if newest.is_finite() && newest >= since {
                    return Ok(Began::Stands(format!("lane/{lane} has a commit younger than runnext.began_stale_h")));
                }
                left.insert(format!("lane/{lane}"));
            }
        }
        Ok(Began::Left(left.into_iter().collect()))
    }
}

/// A registered place the pass reads: a registered checkout that is a git repository.
struct Place {
    repo: PathBuf,
    common: PathBuf,
}

/// The newest tip epoch of each lane ref of `repo` (`lane/<name>` under heads and remotes), ONE `git for-each-ref`.
fn lane_tip_times(repo: &Path) -> Result<BTreeMap<String, f64>, String> {
    let text = git_out(repo, &["for-each-ref", "--format=%(refname)%09%(committerdate:unix)", "refs/heads/lane/*", "refs/remotes/*/lane/*"])?;
    let mut out: BTreeMap<String, f64> = BTreeMap::new();
    for line in text.lines() {
        let Some((name, at)) = line.split_once('\t') else { continue };
        let Ok(at) = at.trim().parse::<f64>() else { continue };
        let bare = name.split_once("/lane/").map_or(name, |(_, bare)| bare);
        if bare.is_empty() { continue; }
        if at >= *out.get(bare).unwrap_or(&f64::NEG_INFINITY) {
            out.insert(bare.to_owned(), at);
        }
    }
    Ok(out)
}

/// (sha, epoch, message) of the commits on `refs` of `repo` whose message carries any of `ids`, ONE `git log` capped by `-n` and (when the pass gives a window) bounded by `--since`, with the date in the record so a row can ask how old it is.
fn cited_commits_pass(repo: &Path, refs: &[&str], max: usize, ids: &BTreeSet<String>, since: &[String]) -> Result<Vec<(String, f64, String)>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut owned: Vec<String> = vec!["log".to_owned(), "--fixed-strings".to_owned()];
    owned.extend(refs.iter().map(|r| (*r).to_owned()));
    owned.extend(since.iter().cloned());
    owned.push(format!("-n{max}"));
    for id in ids {
        owned.push(format!("--grep={id}"));
    }
    owned.push("--format=%H%x1f%ct%x1f%B%x1e".to_owned());
    let args: Vec<&str> = owned.iter().map(String::as_str).collect();
    let text = git_out(repo, &args)?;
    let mut out = Vec::new();
    for rec in text.split('\x1e') {
        let rec = rec.trim_start_matches('\n');
        let Some((sha, rest)) = rec.split_once('\x1f') else { continue };
        let Some((at, msg)) = rest.split_once('\x1f') else { continue };
        let Ok(at) = at.trim().parse::<f64>() else { continue };
        if sha.is_empty() { continue; }
        out.push((sha.to_owned(), at, msg.to_owned()));
    }
    Ok(out)
}

/// The epochs of the shas of `shas` that `repo` knows, ONE `git cat-file --batch-check` and ONE
/// `git log --no-walk` (the names the place knows are exactly the ones it can date).
fn named_commit_dates(repo: &Path, shas: &BTreeSet<&str>) -> Result<HashMap<String, f64>, String> {
    if shas.is_empty() {
        return Ok(HashMap::new());
    }
    let known = known_commits(repo, shas)?;
    let mut out = HashMap::new();
    if known.is_empty() {
        return Ok(out);
    }
    let named: Vec<&str> = known.iter().copied().collect();
    let mut owned: Vec<String> = vec!["log".to_owned(), "--no-walk".to_owned(), "--format=%H%x1f%ct".to_owned()];
    owned.extend(named.iter().map(|t| (*t).to_owned()));
    let args: Vec<&str> = owned.iter().map(String::as_str).collect();
    let text = git_out(repo, &args)
        .map_err(|e| format!("the dates of the named commits did not read in {}: {e}", repo.display()))?;
    for line in text.lines() {
        let Some((sha, at)) = line.split_once('\x1f') else { continue };
        let Ok(at) = at.trim().parse::<f64>() else { continue };
        if sha.is_empty() { continue; }
        out.insert(sha.to_owned(), at);
    }
    Ok(out)
}

fn obligation_id(c: &Clocked, rung: &str) -> String {
    format!("row-first-commit/{}@{}/{rung}", c.id, c.start.floor() as i64)
}

fn minutes(s: f64) -> String {
    let m = s / 60.0;
    if (m - m.round()).abs() < 1e-9 { format!("{}", m.round() as i64) } else { format!("{m:.1}") }
}

/// The free seat an offer goes to: a Listening worker seat of the row's project (any project when the row names none)
/// whose fresh memo shows a free lane, not the owner or the lead; the most free lanes first, then by name.
pub fn pick_free_seat(facts: &BTreeMap<String, SeatFacts>, room: &BTreeMap<String, SeatHeadroom>, project: Option<&str>, exclude: &[&str]) -> Option<String> {
    let mut best: Option<(i64, &String)> = None;
    for (seat, f) in facts {
        if exclude.iter().any(|x| x.eq_ignore_ascii_case(seat)) || f.state.as_deref() != Ok("Listening") {
            continue;
        }
        if f.role.as_deref().map(str::trim).is_some_and(|r| !r.is_empty() && !r.eq_ignore_ascii_case("worker")) {
            continue;
        }
        if project.is_some_and(|p| f.project.as_deref() != Some(p)) {
            continue;
        }
        let Some(free) = room.get(seat).and_then(|h| h.free_lanes).filter(|n| *n > 0) else { continue };
        if best.is_none_or(|(b, name)| free > b || (free == b && seat < name)) {
            best = Some((free, seat));
        }
    }
    best.map(|(_, s)| s.clone())
}

struct Look {
    state: Arc<Mutex<ClockState>>,
    rows: Rows,
    repo: Option<PathBuf>,
    root: PathBuf,
    opener: Opener,
    knobs: Option<Knobs>,
}

impl Look {
    fn open(&self, c: &Clocked, rung: &str, deadline: f64) -> Result<bool, String> {
        let (state, id, start) = (Arc::clone(&self.state), c.id.clone(), c.start);
        let ob = Obligation {
            id: obligation_id(c, rung),
            owner: c.owner.clone(),
            deadline: super::safe_system_time(deadline),
            remedy: format!("row-first-commit-{rung}"),
            args: json!({"row": c.id, "owner": c.owner, "project": c.project, "priority": c.priority, "title": c.title,
                         "start": c.start, "window_min": minutes(c.window_s), "rung": rung}),
            why: format!("{} ({}, {}) filed {} has no first commit: {rung} rung", c.id, c.priority, c.owner, clock_hm(c.start)),
            keep_breached: true,
            revisable: None,
            inputs: vec![Input::Job(TICK.into())],
            discharge: Box::new(move |_| {
                let guard = hold(&state);
                Ok(match guard.rows.get(&id) {
                    None => Some("off the clock: closed, past tasks.first_commit.horizon_hours, its priority has no window, or it waits".into()),
                    Some(cur) if cur.start != start => Some("its custody changed: a new clock runs for the new owner".into()),
                    Some(cur) => cur.started.clone(),
                })
            }),
        };
        self.opener.obligate(ob)
    }
}

/// Apply lane bindings and git commit citations from the bound checkout `repo` to unstarted entries of `next`.
fn apply_bound_repo_evidence(
    repo: &Path,
    next: &mut BTreeMap<String, Clocked>,
    git_max: usize,
) -> Result<(), String> {
    if !next.values().any(|c| c.started.is_none()) {
        return Ok(());
    }
    let bound = bound_rows(repo);
    apply_git_evidence(next, &[], &bound);
    let mut oldest = f64::INFINITY;
    let mut unstarted = BTreeSet::new();
    for (id, c) in next.iter().filter(|(_, c)| c.started.is_none()) {
        oldest = oldest.min(c.start);
        unstarted.insert(id.clone());
    }
    if unstarted.is_empty() || !oldest.is_finite() {
        return Ok(());
    }
    let commits = cited_commits_in(repo, &["--branches", "--remotes"], oldest - 60.0, git_max, &unstarted)?;
    apply_git_evidence(next, &commits, &BTreeSet::new());
    Ok(())
}

impl Body for Look {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let settings = values(&self.root);
        let k = self.knobs.clone().unwrap_or_else(|| Knobs::of(&settings));
        ctx.wake_in(super::safe_duration(k.look_s));
        if k.windows.is_empty() {
            let mut g = hold(&self.state);
            let moved = !g.rows.is_empty();
            g.rows.clear();
            g.unread = None;
            return if moved { Outcome::Changed } else { Outcome::Unchanged };
        }
        let rows = match (self.rows)() {
            Ok(r) => r,
            Err(why) => {
                hold(&self.state).unread = Some(format!("the task rows did not read ({why})"));
                return Outcome::Failed(format!("the task rows did not read ({why})"));
            }
        };
        // One union pass collects clocked rows and the oldest unstarted clock start git must cover.
        let mut next = clocked(&rows, &[], &BTreeSet::new(), now, &k);
        let finished = crate::finished::Finished::of(&self.root, rows.values().map(|r| &**r), now, Duration::from_secs(30), None);
        next.retain(|id, _| rows.get(id).is_none_or(|row| !finished.row(row)));
        weigh_named_shas(&mut next, &rows, &self.root, settings.get("tasks.fab_home").and_then(Value::as_str).unwrap_or(""), self.repo.as_deref());
        if let Some(repo) = &self.repo {
            if let Err(why) = apply_bound_repo_evidence(repo, &mut next, k.git_max) {
                hold(&self.state).unread = Some(why.clone());
                return Outcome::Failed(format!("UNKNOWN, nothing opens: {why}"));
            }
        }
        let registry = crate::lanes::projects(&self.root);
        let (per_checkout, unknown_rows) = project_reads(&self.root, self.repo.as_deref(), &next, registry.as_ref());
        let mut unread_rows: BTreeMap<String, String> = BTreeMap::new();
        for id in &unknown_rows {
            if let Some(c) = next.get_mut(id) {
                c.unknown = true;
            }
            let why = registry
                .as_ref()
                .err()
                .map_or_else(|| "no repository of its project read".to_owned(), |why| format!("the registry did not read ({why})"));
            unread_rows.insert(id.clone(), why);
        }
        let mut failed: BTreeMap<String, String> = BTreeMap::new();
        if !per_checkout.is_empty() {
            let mut bound = BTreeSet::new();
            for repo in per_checkout.keys() {
                bound.extend(bound_rows(repo));
            }
            apply_git_evidence(&mut next, &[], &bound);
            for (repo, (since, ids)) in &per_checkout {
                match cited_commits(repo, *since - 60.0, k.git_max, ids) {
                    Ok(commits) => apply_git_evidence(&mut next, &commits, &BTreeSet::new()),
                    Err(why) => {
                        for id in ids {
                            if let Some(c) = next.get_mut(id) {
                                c.unknown = true;
                            }
                            failed.insert(id.clone(), format!("{}: {why}", repo.display()));
                        }
                    }
                }
            }
        }
        let moved = {
            let mut g = hold(&self.state);
            g.unread = None;
            g.failed = (!failed.is_empty()).then_some(failed);
            g.failed.get_or_insert_with(BTreeMap::new).extend(unread_rows);
            let moved = g.rows != next;
            g.rows = next.clone();
            moved
        };
        let mut todo: Vec<&Clocked> = next.values().filter(|c| c.started.is_none() && c.landed.is_none() && !c.unknown).collect();
        todo.sort_by(|a, b| a.start.total_cmp(&b.start).then_with(|| a.id.cmp(&b.id)));
        let (mut budget, mut failed) = (k.per_look, Vec::new());
        for c in todo {
            let mut prior_closed: Option<f64> = None;
            for rung in RUNGS {
                if let Some(h) = self.opener.held(&obligation_id(c, rung)) {
                    if h.state == State::Breached {
                        prior_closed = h.closed_at.map(secs);
                        continue;
                    }
                    break;
                }
                let mut deadline = c.start + k.multiple(rung) * c.window_s;
                if rung != "owner" {
                    let Some(at) = prior_closed else { break };
                    deadline = deadline.max(at + c.window_s);
                }
                if deadline <= now {
                    if budget == 0 {
                        break;
                    }
                    budget -= 1;
                }
                if let Err(e) = self.open(c, rung, deadline) {
                    failed.push(format!("{}: {e}", c.id));
                }
                break;
            }
        }
        if !failed.is_empty() {
            return Outcome::Failed(failed.join("; "));
        }
        if moved { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// The remedy's guard: Some(answer) when the row must not be paged now (an UNKNOWN read retries; a started or gone
/// row is done).
fn settled(state: &Mutex<ClockState>, b: &Breach, look_s: f64) -> Option<Answer> {
    let g = hold(state);
    if let Some(why) = &g.unread {
        return Some(Answer::Retry { why: format!("UNKNOWN: {why}"), after: super::safe_duration(look_s) });
    }
    let row = b.args.get("row").and_then(Value::as_str).unwrap_or("");
    match g.rows.get(row) {
        None => Some(Answer::Done("not paged: the row left the clock".into())),
        Some(c) if c.started.is_some() => Some(Answer::Done(format!("not paged: started ({})", c.started.clone().unwrap_or_default()))),
        Some(c) if c.landed.is_some() => Some(Answer::Done(format!("not paged: it owes the look ({})", c.landed.clone().unwrap_or_default()))),
        Some(c) if c.unknown => Some(Answer::Retry {
            why: format!(
                "UNKNOWN: {}",
                g.failed.as_ref().and_then(|f| f.get(row)).map(String::as_str).unwrap_or("no repository of its project read")
            ),
            after: super::safe_duration(look_s),
        }),
        Some(_) => None,
    }
}

fn arg<'a>(b: &'a Breach, k: &str) -> &'a str {
    b.args.get(k).and_then(Value::as_str).unwrap_or("")
}

fn evidence_line(row: &str) -> String {
    format!("no commit on a lane or main names {row}, no lane is recorded on it, its next step names no commit git knows (whole, all 40 digits), and no comment of its owner carries one or a job id")
}

fn page_owner(tell: &Tell, b: &Breach) -> Answer {
    let (row, owner, prio, win) = (arg(b, "row"), arg(b, "owner"), arg(b, "priority"), arg(b, "window_min"));
    let start = b.args.get("start").and_then(Value::as_f64).unwrap_or(0.0);
    let text = format!(
        "[ACT] @{owner} your {prio} row {row} ({}) has no first commit {win} min after {}: {}. Start it (a commit naming {row}), or hand it off: fab task handoff {row} SEAT. The project lead hears next. fab task show {row}",
        arg(b, "title"), clock_hm(start), evidence_line(row)
    );
    match tell(owner, &text, &format!("bones/row-first-commit/{row}@{}/owner", start.floor() as i64)) {
        Ok(()) => Answer::Done(format!("paged @{owner}")),
        Err(why) => Answer::Done(format!("page undelivered: {why}")),
    }
}

fn page_lead(tell: &Tell, lead_of: &LeadOf, b: &Breach) -> Answer {
    let (row, owner, prio) = (arg(b, "row"), arg(b, "owner"), arg(b, "priority"));
    let start = b.args.get("start").and_then(Value::as_f64).unwrap_or(0.0);
    let project = arg(b, "project");
    if project.is_empty() {
        return Answer::Done("no lead paged: the row names no project".into());
    }
    let lead = match lead_of(project) {
        Ok(l) if !l.trim().is_empty() => l,
        Ok(_) => return Answer::Done(format!("no lead paged: {project} names no lead")),
        Err(why) => return Answer::Done(format!("no lead paged: {project}'s lead did not read ({why})")),
    };
    if lead.eq_ignore_ascii_case(owner) {
        return Answer::Done(format!("no second page: @{owner} is {project}'s lead and was paged"));
    }
    let text = format!(
        "[ACT] @{lead} {project}'s {prio} row {row} ({}) owned by @{owner} has no first commit since {}; @{owner} was paged and nothing moved: {}. Reassign it (fab task handoff {row} SEAT) or have @{owner} start it; a free seat is offered it next.",
        arg(b, "title"), clock_hm(start), evidence_line(row)
    );
    match tell(&lead, &text, &format!("bones/row-first-commit/{row}@{}/lead", start.floor() as i64)) {
        Ok(()) => Answer::Done(format!("paged lead @{lead}")),
        Err(why) => Answer::Done(format!("lead page undelivered: {why}")),
    }
}

fn offer(tell: &Tell, seats: &Seats, headroom: &Headroom, lead_of: &LeadOf, b: &Breach, look_s: f64) -> Answer {
    let (row, owner, prio) = (arg(b, "row"), arg(b, "owner"), arg(b, "priority"));
    let start = b.args.get("start").and_then(Value::as_f64).unwrap_or(0.0);
    let project = Some(arg(b, "project")).filter(|p| !p.is_empty());
    let lead = project.and_then(|p| lead_of(p).ok()).unwrap_or_default();
    let retry = |why: String| Answer::Retry { why, after: super::safe_duration(look_s) };
    let facts = match seats() {
        Ok(f) => f,
        Err(why) => return retry(format!("UNKNOWN: the seat register did not read ({why})")),
    };
    let room = match headroom() {
        Ok(r) => r,
        Err(why) => return retry(format!("UNKNOWN: the seats' headroom did not read ({why})")),
    };
    let Some(seat) = pick_free_seat(&facts, &room, project, &[owner, lead.as_str()]) else {
        return retry(format!("no Listening worker seat of {} shows a free lane", project.unwrap_or("any project")));
    };
    let asker = if lead.is_empty() { owner } else { lead.as_str() };
    let text = format!(
        "[ACT] @{seat} offer: {prio} row {row} ({}) has had no first commit since {}; its owner @{owner}{} was paged. You show a free lane: if you take it, say so on the row (fab task comment {row} 'taking it, lane/...') and ask @{asker} to hand it to you (fab task handoff {row} {seat}).",
        arg(b, "title"), clock_hm(start),
        if lead.is_empty() { String::new() } else { format!(" and its lead @{lead}") },
    );
    match tell(&seat, &text, &format!("bones/row-first-commit/{row}@{}/offer", start.floor() as i64)) {
        Ok(()) => Answer::Done(format!("offered to @{seat}")),
        Err(why) => Answer::Done(format!("offer undelivered: {why}")),
    }
}


/// Mount the tick and its three remedies.
pub fn mount(bones: &Bones, binds: Binds) -> Result<(), String> {
    let fixed = binds.knobs;
    let state: Arc<Mutex<ClockState>> = Arc::default();
    let root = bones.state_root().to_path_buf();
    let fixed_look_s = fixed.as_ref().map(|k| k.look_s);
    let look_s = move |root: &Path| fixed_look_s.unwrap_or_else(|| Knobs::of(&values(root)).look_s);
    {
        let (tell, st, r) = (Arc::clone(&binds.tell), Arc::clone(&state), root.clone());
        bones.remedy(REMEDY_OWNER, true, Box::new(move |b: &Breach| settled(&st, b, look_s(&r)).unwrap_or_else(|| page_owner(&tell, b))))?;
    }
    {
        let (tell, st, r, lead) = (Arc::clone(&binds.tell), Arc::clone(&state), root.clone(), Arc::clone(&binds.lead));
        bones.remedy(REMEDY_LEAD, true, Box::new(move |b: &Breach| settled(&st, b, look_s(&r)).unwrap_or_else(|| page_lead(&tell, &lead, b))))?;
    }
    {
        let (tell, st, r, lead) = (Arc::clone(&binds.tell), Arc::clone(&state), root.clone(), Arc::clone(&binds.lead));
        let (seats, headroom) = (Arc::clone(&binds.seats), Arc::clone(&binds.headroom));
        bones.remedy(REMEDY_OFFER, true, Box::new(move |b: &Breach| {
            let ls = look_s(&r);
            settled(&st, b, ls).unwrap_or_else(|| offer(&tell, &seats, &headroom, &lead, b, ls))
        }))?;
    }
    let k = fixed.clone().unwrap_or_else(|| Knobs::of(&values(&root)));
    bones.mount(
        TICK,
        Mount {
            inputs: Vec::new(),
            due_in: Some(super::safe_duration(k.look_s)),
            at_start: true,
            doc: "each open owned task row with no first commit past its priority's first-commit window pages its owner, then its project's lead, then offers it to a free seat, once each".into(),
            body: Box::new(Look { state, rows: binds.rows, repo: binds.repo, root, opener: bones.opener(), knobs: fixed }),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_read_words_and_refuse_junk() {
        let w = parse_windows(&["P0=30".into(), "p1=120".into(), "P2=x".into(), "P3=0".into(), "junk".into()]);
        assert_eq!(w, BTreeMap::from([("P0".to_owned(), 1800.0), ("P1".to_owned(), 7200.0)]));
        assert_eq!(Knobs::of(&Map::new()).windows.len(), 3, "default windows are P0/P1/P2");
        assert_eq!(Knobs::of(&Map::new()).windows.len(), 3, "the shipped default names P0, P1, P2");
    }

    #[test]
    fn a_row_id_is_cited_only_as_a_whole_token() {
        assert!(cites("feat(x): the clock (task/74080)", "task/74080"));
        assert!(!cites("feat(x): task/740801", "task/74080"));
        assert!(!cites("feat(x): task/74080", "task/7408"));
    }

    #[test]
    fn proof_is_a_sha_or_a_job_id_never_a_clock_time() {
        assert_eq!(proofs("green job_6f6b285a6d37f338c960cea8 tip").next(), Some("job_6f6b285a6d37f338c960cea8"));
        assert_eq!(proofs("tip a73c9c79fc").next(), Some("a73c9c79fc"));
        assert_eq!(proofs("started 20:27Z: lead helper re-evaluating each gate").next(), None);
    }

    #[test]
    fn indexed_git_evidence_preserves_first_commit_precedence_and_two_step_parity() {
        let now = 1_800_000_000.0;
        let k = Knobs::of(&Map::new());
        let make = |id: &str, refs: Value| {
            let Value::Object(m) = json!({
                "id": id, "kind": "task", "status": "open", "owner": "seat-a",
                "priority": "P1", "title": format!("title {id}"),
                "created": now - 100.0, "refs": refs
            }) else {
                unreachable!()
            };
            (id.to_owned(), Arc::new(m))
        };
        let rows: BTreeMap<String, Arc<Map<String, Value>>> = [
            make("task/1", json!(["lane/has-lane"])),
            make("task/2", json!([])),
            make("task/3", json!([])),
            make("task/4", json!([])),
            ("task/5".to_owned(), Arc::new(json!({"id": "task/5", "kind": "task", "status": "open", "owner": "seat-a",
                "priority": "P1", "title": "title task/5", "created": now - 100.0, "waits_for": "a person at the hub",
                "due": now + 3600.0}).as_object().unwrap().clone())),
            ("task/6".to_owned(), Arc::new(json!({"id": "task/6", "kind": "task", "status": "open", "owner": "seat-a",
                "priority": "P1", "title": "title task/6", "created": now - 100.0, "waits_for": "a person at the hub",
                "due": now - 3600.0}).as_object().unwrap().clone())),
        ]
        .into_iter()
        .collect();
        let commits = [
            ("111111111111aaaa".to_owned(), "fix: touch task/30 and task/3".to_owned()),
            ("222222222222bbbb".to_owned(), "later commit naming task/3 and task/2".to_owned()),
        ];
        let bound = BTreeSet::from(["task/2".to_owned()]);

        let single = clocked(&rows, &commits, &bound, now, &k);
        let mut two_step = clocked(&rows, &[], &BTreeSet::new(), now, &k);
        apply_git_evidence(&mut two_step, &commits, &bound);
        assert_eq!(single, two_step);
        assert_eq!(single["task/1"].started.as_deref(), Some("lane/has-lane recorded on the row"));
        assert_eq!(single["task/2"].started.as_deref(), Some("a lane is bound to it (fab work claim)"));
        assert_eq!(single["task/3"].started.as_deref(), Some("commit 111111111111 names it"));
        assert_eq!(single["task/4"].started, None);
        assert!(!single.contains_key("task/5"), "a row waiting until a due ahead is off the clock: {single:#?}");
        assert!(single.contains_key("task/6"), "a row whose due has come is asked as any other: {single:#?}");
    }

    // danger: refusal: a row whose code is already on main and only waits for a live look must not ring "no first commit".

    #[test]
    fn a_row_with_a_landing_on_main_owes_the_look_not_a_first_commit() {
        let (now, k) = (1_800_000_000.0, Knobs::of(&Map::new()));
        let row = |id: &str, landed: Value| {
            let mut m = json!({"id": id, "kind": "task", "status": "open", "owner": "seat-a", "priority": "P1", "title": id, "created": now - 100.0}).as_object().unwrap().clone();
            if !landed.is_null() { m.insert("landed".into(), landed); }
            (id.to_owned(), Arc::new(m))
        };
        let rows: BTreeMap<String, Arc<Map<String, Value>>> = [row("task/1", json!({"sha": "5e734a6b868a43c24533a2f839392a2e24b5e3ae", "ts": now - 50.0})), row("task/2", json!(null))].into_iter().collect();
        let single = clocked(&rows, &[], &BTreeSet::new(), now, &k);
        assert_eq!(single["task/1"].landed.as_deref(), Some("its landing record names 5e734a6b868a43c24533a2f839392a2e24b5e3ae"), "the landed row names its landing");
        assert_eq!(single["task/2"].landed, None, "a row with no landing owes a first commit as today");
        // The row the rung-open filter reads: only the unlanded row is still owed a first commit.
        let todo: Vec<&str> = single.values().filter(|c| c.landed.is_none()).map(|c| c.id.as_str()).collect();
        assert_eq!(todo, ["task/2"], "only the row with no landing opens a rung; the landed one owes the look");
    }

    /// danger: stuck: `Look::run` previously ran unfiltered `git log --branches --remotes` over the bound repo
    /// (~2.1 MiB/pass every 5 min) instead of filtering to still-unstarted row ids after `bound_rows`.
    #[test]
    fn row_first_commit_look_filters_bound_repo_git_log_to_unstarted_rows() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-rowclock-grep-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let ran = crate::git::Git { timeout: GIT_TIMEOUT }.call(
                &repo,
                args,
                crate::git::How {
                    env: &[
                        ("GIT_CONFIG_GLOBAL", "/dev/null"),
                        ("GIT_AUTHOR_NAME", "Tester"),
                        ("GIT_AUTHOR_EMAIL", "t@example.com"),
                        ("GIT_COMMITTER_NAME", "Tester"),
                        ("GIT_COMMITTER_EMAIL", "t@example.com"),
                    ],
                    ..crate::git::How::default()
                },
            );
            assert!(ran.ok(), "git {args:?} failed: {}", ran.err);
        };
        git(&["init", "-b", "main"]);
        let pad = "filler body line ".repeat(240);
        for i in 0..260 {
            let msg = format!("chore: unrelated commit {i}\n\n{pad}");
            git(&["commit", "--allow-empty", "-m", &msg]);
        }
        git(&["commit", "--allow-empty", "-m", "feat: cites task/9002 cleanly"]);
        git(&["commit", "--allow-empty", "-m", "feat: prefix collision task/90031 only"]);
        git(&["config", "branch.lane/bound-9001.fabTask", "task/9001"]);

        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let k = Knobs::of(&Map::new());
        let make = |id: &str| {
            let Value::Object(m) = json!({
                "id": id, "kind": "task", "status": "open", "owner": "seat-a",
                "priority": "P1", "title": format!("title {id}"), "created": now - 600.0,
            }) else { unreachable!() };
            (id.to_owned(), Arc::new(m))
        };
        let rows: BTreeMap<String, Arc<Map<String, Value>>> =
            [make("task/9001"), make("task/9002"), make("task/9003")].into_iter().collect();
        let mut next = clocked(&rows, &[], &BTreeSet::new(), now, &k);
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        apply_bound_repo_evidence(&repo, &mut next, k.git_max).unwrap();
        let read_mixed = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r0);
        assert_eq!(next["task/9001"].started.as_deref(), Some("a lane is bound to it (fab work claim)"));
        assert!(next["task/9002"].started.as_deref().is_some_and(|s| s.starts_with("commit ") && s.ends_with(" names it")));
        assert_eq!(next["task/9003"].started, None, "task/90031 must not match whole-token task/9003");
        assert!(read_mixed < 128 * 1024, "bound repo Look::run must filter git log to unstarted rows (< 128 KiB), read {read_mixed} B");

        // When all rows are already started by `bound_rows`, `git log` is skipped completely.
        let rows_bound: BTreeMap<String, Arc<Map<String, Value>>> = [make("task/9001")].into_iter().collect();
        let mut next_bound = clocked(&rows_bound, &[], &BTreeSet::new(), now, &k);
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap();
        apply_bound_repo_evidence(&repo, &mut next_bound, k.git_max).unwrap();
        let read_all_bound = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(r1);
        assert_eq!(next_bound["task/9001"].started.as_deref(), Some("a lane is bound to it (fab work claim)"));
        assert!(read_all_bound < 32 * 1024, "all-bound Look::run must skip git log (< 32 KiB), read {read_all_bound} B");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: refusal: one repository below a plain folder that does not read stops the clock for every project, and
    // a row whose project had no repository read is paged "no commit" as if the clock had looked.
    #[test]
    fn an_unread_repository_stops_only_its_own_rows_and_never_pages_a_row_no_repository_was_read_for() {
        let root = std::env::temp_dir().join(format!("g5-rowclock-16934-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            // As the suite's own git helper: the identity is set per command, and no user-global config is read.
            let ok = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap_or_else(|e| panic!("git {args:?} in {} could not run: {e}", dir.display()))
                .success();
            assert!(ok, "git {args:?} in {} failed", dir.display());
        };
        // The bound checkout: a repository of its own, holding no commit of these rows.
        let bound = root.join("bound");
        std::fs::create_dir_all(&bound).unwrap();
        git(&bound, &["init", "-q", "-b", "main"]);
        git(&bound, &["commit", "-q", "--allow-empty", "-m", "chore: the bound checkout's own tip"]);
        // A plain folder that is no git repository, registered as a project, holding a repository that names task/9601.
        let plain = root.join("plain");
        let reads = plain.join("reads");
        std::fs::create_dir_all(&reads).unwrap();
        git(&reads, &["init", "-q", "-b", "main"]);
        git(&reads, &["commit", "-q", "--allow-empty", "-m", "feat(x): the work (task/9601)"]);
        // A registered folder whose .git is no repository at all: `git log` in it fails.
        let torn = root.join("torn");
        std::fs::create_dir_all(torn.join(".git")).unwrap();
        // A registered repository that reads and names no commit of these rows.
        let quiet = root.join("quiet");
        std::fs::create_dir_all(&quiet).unwrap();
        git(&quiet, &["init", "-q", "-b", "main"]);
        git(&quiet, &["commit", "-q", "--allow-empty", "-m", "chore: an unrelated tip"]);
        // A registered folder that is gone: nothing was read there.
        std::fs::write(
            root.join("registry.json"),
            json!({"projects": {
                "bound": {"path": bound},
                "plain": {"path": plain},
                "reads": {"path": reads},
                "torn": {"path": torn},
                "quiet": {"path": quiet},
                "gone": {"path": root.join("gone")},
            }})
            .to_string(),
        )
        .unwrap();

        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let row = |id: &str, project: Value| {
            let rec = json!({
                "id": id, "kind": "task", "title": format!("row {id}"), "owner": "seat-o", "next": "do it",
                "due": t + 31.0 * 3600.0, "priority": "P1", "project": project, "about": project, "created": t - 4.0,
                "touched": t - 4.0, "state": "open", "rev": 1, "refs": [], "comments": []
            });
            let Value::Object(rec) = rec else { unreachable!() };
            (id.to_owned(), Arc::new(crate::union::task_row(&rec)))
        };
        let rows: BTreeMap<String, Arc<Map<String, Value>>> = [
            row("task/9601", json!("plain")),
            row("task/9602", json!("torn")),
            row("task/9603", json!("quiet")),
            row("task/9604", json!("gone")),
            row("task/9605", json!(Value::Null)),
        ]
        .into_iter()
        .collect();
        let arc_rows = Arc::new(rows);
        let said: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
        let mut k = Knobs::of(&Map::new());
        k.windows = parse_windows(&["P1=0.004".to_owned()]);
        k.look_s = 1.0;
        k.per_look = 50;
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let bones = {
            let (rows, said, knobs) = (Arc::clone(&arc_rows), Arc::clone(&said), k.clone());
            let bones = Bones::start(&root).unwrap();
            let mounts = mount(
                &bones,
                Binds {
                    rows: Arc::new(move || Ok(Arc::clone(&rows))),
                    repo: Some(bound),
                    lead: Arc::new(|_: &str| Err("no team".into())),
                    seats: Arc::new(|| {
                        Ok(BTreeMap::from([(
                            "seat-o".to_owned(),
                            crate::resident::idleseat::SeatFacts {
                                state: Ok("Listening".into()),
                                project: Some("plain".into()),
                                role: Some("worker".into()),
                            },
                        )]))
                    }),
                    headroom: Arc::new(|| {
                        Ok([("seat-o".to_owned(), crate::resident::idleseat::SeatHeadroom::lanes(Some(2)))].into_iter().collect())
                    }),
                    tell: Arc::new(move |seat, text, key| {
                        said.lock().unwrap().push((seat.to_owned(), text.to_owned(), key.to_owned()));
                        let _ = tx.send(());
                        Ok(())
                    }),
                    knobs: Some(knobs),
                },
            );
            assert!(mounts.is_ok(), "mount failed: {mounts:?}");
            bones
        };
        // The event that ends the wait is task/9603's own page, woken by the tell itself (the channel, never a sleep):
        // its project reads a repository and names no commit, so its owner must be paged. The UNKNOWN rows never page,
        // so nothing else may arrive for them.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let paged_9603 = loop {
            if said.lock().unwrap().iter().any(|(_, _, k)| k.contains("/task/9603@")) {
                break true;
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break false;
            }
            let _ = rx.recv_timeout(left);
        };
        assert!(paged_9603, "task/9603's project reads a repository and names no commit, so its owner is paged: {:?}", said.lock().unwrap());
        let looks = bones.job(TICK).map_or(0, |j| j.runs);
        assert!(looks >= 1, "{TICK} never ran a look");
        bones.stop();
        let s = said.lock().unwrap().clone();
        let paged = |id: &str| s.iter().filter(|(_, _, k)| k.contains(&format!("/{id}@"))).count();
        assert_eq!(paged("task/9601"), 0, "the commit in the registered repository below the plain folder starts it: {s:#?}");
        assert_eq!(paged("task/9603"), 1, "one torn repository below a plain folder stops only its own rows: {s:#?}");
        assert_eq!(paged("task/9604"), 0, "task/9604's registered folder is gone: no repository of it was read, so it is UNKNOWN and pages nobody: {s:#?}");
        assert_eq!(paged("task/9605"), 1, "a project the registry does not know keeps its page (task/9103): {s:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
