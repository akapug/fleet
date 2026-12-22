//! ONCE PER ROW: each rung is a kernel obligation `row-first-commit/<row>@<start>/<rung>`; the kernel's outcome record
//! (bones-outcomes.jsonl, per obligation and remedy) answers "on record, not run again" across restarts. A rung opens
//! only after the one before it breached, due no sooner than one window after it. A row that starts, closes, leaves
//! `tasks.first_commit.horizon_hours`, or loses its priority's window discharges every rung.
//!
//! NO FIRST-MOUNT STORM: at most `tasks.first_commit.per_look` rungs already past due open in one look, oldest first;
//! the rest wait the next look. A checkout that does not read is UNKNOWN: nothing opens, and a due remedy retries.
//!
//! OFF: `tasks.first_commit_min` empty (the rollback). Rows outside the horizon are never read into the clock.

use super::idleseat::{Headroom, SeatFacts, SeatHeadroom, Seats};
use super::{secs, values, Rows, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::{Answer, Breach, Obligation, State};
use fleetd_bones::seat_passes::parse_ts_epoch;
use fleetd_bones::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const TICK: &str = "timer:kernel:tick:row-first-commit";
pub const REMEDY_OWNER: &str = "row-first-commit-owner";
pub const REMEDY_LEAD: &str = "row-first-commit-lead";
pub const REMEDY_OFFER: &str = "row-first-commit-offer";

/// The per-priority windows, words `P<n>=<minutes>`; empty is off.
pub const WINDOWS: &str = "tasks.first_commit_min";
pub const WINDOWS_DEFAULT: [&str; 3] = ["P0=30", "P1=120", "P2=480"];
pub const LEAD_X: &str = "tasks.first_commit.lead_x";
pub const LEAD_X_DEFAULT: f64 = 2.0;
pub const OFFER_X: &str = "tasks.first_commit.offer_x";
pub const OFFER_X_DEFAULT: f64 = 3.0;
pub const LOOK_S: &str = "tasks.first_commit.look_s";
pub const LOOK_S_DEFAULT: f64 = 300.0;
pub const HORIZON_H: &str = "tasks.first_commit.horizon_hours";
pub const HORIZON_H_DEFAULT: f64 = 24.0;
pub const PER_LOOK: &str = "tasks.first_commit.per_look";
pub const PER_LOOK_DEFAULT: f64 = 5.0;
pub const GIT_MAX: &str = "tasks.first_commit.git_max";
pub const GIT_MAX_DEFAULT: f64 = 5000.0;

const RUNGS: [&str; 3] = ["owner", "lead", "offer"];

/// The project's lead seat, or why none (`Tasks::project_lead`, planlead's `LeadOf`).
pub type LeadOf = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

pub struct Binds {
    /// Duty 8's task rows (the union view).
    pub rows: Rows,
    /// The checkout whose branches, remotes and lane bindings are read; None reads no commit and no binding.
    pub repo: Option<PathBuf>,
    pub lead: LeadOf,
    /// Duty 2's seat facts and duty 10's headroom, as the idle-seat wake reads them.
    pub seats: Seats,
    pub headroom: Headroom,
    pub tell: Tell,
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
}

impl Knobs {
    pub fn of(v: &Map<String, Value>) -> Self {
        let num = |k: &str, d: f64| v.get(k).and_then(Value::as_f64).filter(|x| x.is_finite()).unwrap_or(d);
        let words: Vec<String> = match v.get(WINDOWS) {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            Some(Value::String(s)) => s.split([',', ' ']).map(str::to_owned).collect(),
            Some(_) => Vec::new(),
            None => WINDOWS_DEFAULT.iter().map(|s| (*s).to_owned()).collect(),
        };
        Self {
            windows: parse_windows(&words),
            lead_x: num(LEAD_X, LEAD_X_DEFAULT).max(1.0),
            offer_x: num(OFFER_X, OFFER_X_DEFAULT).max(1.0),
            look_s: num(LOOK_S, LOOK_S_DEFAULT).max(1.0),
            horizon_s: num(HORIZON_H, HORIZON_H_DEFAULT).max(0.0) * 3600.0,
            per_look: num(PER_LOOK, PER_LOOK_DEFAULT).max(0.0) as usize,
            git_max: num(GIT_MAX, GIT_MAX_DEFAULT).max(1.0) as usize,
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

/// `P1=120` words to {priority: window seconds}; a word that does not read, or a window not above zero, is no window.
pub fn parse_windows(words: &[String]) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for w in words {
        let Some((p, m)) = w.trim().split_once('=') else { continue };
        let (p, m) = (p.trim().to_ascii_uppercase(), m.trim().parse::<f64>().ok());
        if let Some(m) = m.filter(|m| m.is_finite() && *m > 0.0) {
            if !p.is_empty() {
                out.insert(p, m * 60.0);
            }
        }
    }
    out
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
}

#[derive(Default)]
struct ClockState {
    rows: BTreeMap<String, Clocked>,
    /// Why the last look could not read the checkout or the rows (UNKNOWN: nothing pages).
    unread: Option<String>,
}

fn s<'a>(row: &'a Map<String, Value>, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).map(str::trim).unwrap_or("")
}

fn is_hex(t: &str) -> bool {
    t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A sha-shaped token (asks.rs `is_sha_token`: 7 to 40 lower hex with a digit and a letter) or a fab job id.
fn carries_proof(text: &str) -> Option<String> {
    for tok in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if let Some(rest) = tok.strip_prefix("job_") {
            if rest.len() >= 8 && is_hex(rest) {
                return Some(tok.to_owned());
            }
        }
        if (7..=40).contains(&tok.len()) && is_hex(tok) && tok.bytes().any(|b| b.is_ascii_digit()) && tok.bytes().any(|b| b.is_ascii_lowercase()) {
            return Some(tok.to_owned());
        }
    }
    None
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

/// The clock start: the filing, or the last custody change after it.
fn clock_start(row: &Map<String, Value>) -> Option<f64> {
    let filed = row.get("created").and_then(parse_ts_epoch).or_else(|| row.get("ts").and_then(parse_ts_epoch))?;
    let custody = [row.get("custody_updated").and_then(parse_ts_epoch), row.get("takeover").and_then(|t| t.get("ts")).and_then(parse_ts_epoch)];
    Some(custody.into_iter().flatten().fold(filed, f64::max))
}

/// Evidence on the row itself: a recorded lane, or an owner comment with a sha or job id.
fn row_evidence(row: &Map<String, Value>, owner_lower: &str) -> Option<String> {
    if let Some(lane) = crate::commitproof::row_lanes(row).into_iter().next() {
        return Some(format!("lane/{lane} recorded on the row"));
    }
    for c in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        let by = c.get("by").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
        if by != owner_lower {
            continue;
        }
        if let Some(proof) = c.get("text").and_then(Value::as_str).and_then(carries_proof) {
            return Some(format!("the owner's comment names {proof}"));
        }
    }
    None
}

/// The rows on the clock at `now`, pure: open owned rows whose priority has a window, filed inside the horizon.
/// `commits` is (sha, message) on any lane or main; `bound` the row ids a lane is bound to in the checkout's config.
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
        let owner = s(row, "owner");
        if owner.is_empty() || owner.eq_ignore_ascii_case("UNOWNED") {
            continue;
        }
        let priority = s(row, "priority").to_ascii_uppercase();
        let Some(&window_s) = k.windows.get(&priority) else { continue };
        let Some(start) = clock_start(row) else { continue };
        if now - start > k.horizon_s {
            continue;
        }
        let started = row_evidence(row, &owner.to_lowercase());
        let project = [s(row, "project"), s(row, "about")].into_iter().find(|p| !p.is_empty()).map(str::to_owned);
        let title: String = s(row, "title").chars().take(120).collect();
        out.insert(id.clone(), Clocked { id: id.clone(), owner: owner.to_owned(), project, priority, title, start, window_s, started });
    }
    apply_git_evidence(&mut out, commits, bound);
    out
}

fn git_out(repo: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0");
    let got = fleetd_infra::child::capped(&mut cmd, None, GIT_TIMEOUT, GIT_OUTPUT_MAX)
        .map_err(|e| format!("git did not run in {}: {e}", repo.display()))?;
    let verb = args.first().copied().unwrap_or("");
    let Some(status) = got.status else {
        return Err(format!(
            "git {verb} in {} ran past {}s",
            repo.display(),
            GIT_TIMEOUT.as_secs()
        ));
    };
    if !status.success() {
        let err = got.err_text();
        return Err(format!(
            "git {verb} in {}: {}",
            repo.display(),
            err.lines().next().unwrap_or("failed")
        ));
    }
    if got.out.len() >= GIT_OUTPUT_MAX {
        return Err(format!(
            "git {verb} in {} exceeded {} byte output cap",
            repo.display(),
            GIT_OUTPUT_MAX
        ));
    }
    Ok(got.out_text())
}

/// One read of the checkout: (sha, message) of every commit on a branch or remote since `since`, at most `max`.
fn commits_since(repo: &Path, since: f64, max: usize) -> Result<Vec<(String, String)>, String> {
    let since = format!("--since=@{}", since.floor() as i64);
    let n = format!("-n{max}");
    let text = git_out(repo, &["log", "--branches", "--remotes", &since, &n, "--format=%H%x1f%B%x1e"])?;
    Ok(text
        .split('\x1e')
        .filter_map(|rec| {
            let (sha, msg) = rec.trim_start_matches('\n').split_once('\x1f')?;
            (!sha.is_empty()).then(|| (sha.to_owned(), msg.to_owned()))
        })
        .collect())
}

/// The row ids a lane is bound to in the checkout's config (`branch.lane/<name>.fabTask`).
fn bound_rows(repo: &Path) -> BTreeSet<String> {
    let Some((_, common)) = crate::vcs::common_of(repo) else { return BTreeSet::new() };
    crate::paused::lane_bindings(&common).into_iter().map(|(_, task)| task).collect()
}

fn obligation_id(c: &Clocked, rung: &str) -> String {
    format!("row-first-commit/{}@{}/{rung}", c.id, c.start.floor() as i64)
}

fn hm(epoch: f64) -> String {
    let rem = (epoch.floor() as i64).rem_euclid(86_400);
    format!("{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60)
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
            why: format!("{} ({}, {}) filed {} has no first commit: {rung} rung", c.id, c.priority, c.owner, hm(c.start)),
            keep_breached: true,
            revisable: None,
            inputs: vec![Input::Job(TICK.into())],
            discharge: Box::new(move |_| {
                let guard = hold(&state);
                Ok(match guard.rows.get(&id) {
                    None => Some("off the clock: closed, past tasks.first_commit.horizon_hours, or its priority has no window".into()),
                    Some(cur) if cur.start != start => Some("its custody changed: a new clock runs for the new owner".into()),
                    Some(cur) => cur.started.clone(),
                })
            }),
        };
        self.opener.obligate(ob)
    }
}

impl Body for Look {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let k = Knobs::of(&values(&self.root));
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
        let oldest = next.values().filter(|c| c.started.is_none()).map(|c| c.start).fold(f64::INFINITY, f64::min);
        if let (Some(repo), true) = (&self.repo, oldest.is_finite()) {
            match commits_since(repo, oldest - 60.0, k.git_max) {
                Ok(commits) => {
                    let bound = bound_rows(repo);
                    apply_git_evidence(&mut next, &commits, &bound);
                }
                Err(why) => {
                    hold(&self.state).unread = Some(why.clone());
                    return Outcome::Failed(format!("UNKNOWN, nothing opens: {why}"));
                }
            }
        }
        let moved = {
            let mut g = hold(&self.state);
            g.unread = None;
            let moved = g.rows != next;
            g.rows = next.clone();
            moved
        };
        // Open each unstarted row's next rung, oldest first; at most per_look rungs already past due in one look.
        let mut todo: Vec<&Clocked> = next.values().filter(|c| c.started.is_none()).collect();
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
        Some(_) => None,
    }
}

fn arg<'a>(b: &'a Breach, k: &str) -> &'a str {
    b.args.get(k).and_then(Value::as_str).unwrap_or("")
}

fn evidence_line(row: &str) -> String {
    format!("no commit on a lane or main names {row}, no lane is recorded on it, and no comment of its owner carries a sha or job id")
}

fn page_owner(tell: &Tell, b: &Breach) -> Answer {
    let (row, owner, prio, win) = (arg(b, "row"), arg(b, "owner"), arg(b, "priority"), arg(b, "window_min"));
    let start = b.args.get("start").and_then(Value::as_f64).unwrap_or(0.0);
    let text = format!(
        "[ACT] @{owner} your {prio} row {row} ({}) has no first commit {win} min after {}: {}. Start it (a commit naming {row}), or hand it off: fab task handoff {row} SEAT. The project lead hears next. fab task show {row}",
        arg(b, "title"), hm(start), evidence_line(row)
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
        arg(b, "title"), hm(start), evidence_line(row)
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
        arg(b, "title"), hm(start),
        if lead.is_empty() { String::new() } else { format!(" and its lead @{lead}") },
    );
    match tell(&seat, &text, &format!("bones/row-first-commit/{row}@{}/offer", start.floor() as i64)) {
        Ok(()) => Answer::Done(format!("offered to @{seat}")),
        Err(why) => Answer::Done(format!("offer undelivered: {why}")),
    }
}

/// Mount the tick and its three remedies.
pub fn mount(bones: &Bones, binds: Binds) -> Result<(), String> {
    let state: Arc<Mutex<ClockState>> = Arc::default();
    let root = bones.state_root().to_path_buf();
    let look_s = |root: &Path| Knobs::of(&values(root)).look_s;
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
    let k = Knobs::of(&values(&root));
    bones.mount(
        TICK,
        Mount {
            inputs: Vec::new(),
            due_in: Some(super::safe_duration(k.look_s)),
            at_start: true,
            doc: "each open owned task row with no first commit past its priority's tasks.first_commit_min pages its owner, then its project's lead, then offers it to a free seat, once each".into(),
            body: Box::new(Look { state, rows: binds.rows, repo: binds.repo, root, opener: bones.opener() }),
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
        assert!(Knobs::of(&Map::from_iter([(WINDOWS.to_owned(), json!([]))])).windows.is_empty(), "empty is off");
        assert_eq!(Knobs::of(&Map::new()).windows.len(), 3, "the shipped default names P0, P1, P2");
    }

    #[test]
    fn a_row_id_is_cited_only_as_a_whole_token() {
        assert!(cites("feat(x): the clock", "task/24080"));
        assert!(!cites("feat(x): task/140801", "task/24080"));
        assert!(!cites("feat(x): task/24080", "task/1408"));
    }

    #[test]
    fn proof_is_a_sha_or_a_job_id_never_a_clock_time() {
        assert_eq!(carries_proof("green job_6f6b285a6d37f338c960cea8 tip"), Some("job_6f6b285a6d37f338c960cea8".into()));
        assert_eq!(carries_proof("tip a73c9c79fc"), Some("a73c9c79fc".into()));
        assert_eq!(carries_proof("started 20:27Z: lead helper re-evaluating each gate"), None);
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
    }
}
