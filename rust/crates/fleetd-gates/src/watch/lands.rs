
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::land_passes::{lands_apply, median, pct, LandCommit, LandEvent, LandRow, LandsState};
use fleetd_bones::work_passes::clock_day_hm;
use fleetd_bones::Bones;
use fleetd_infra::seat_name::valid_name;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::{Conf, Held, TrunkRead};

#[derive(Clone, Debug, PartialEq)]
pub struct ProofJob {
    pub job_id: String,
    /// Commit SHA the job tested (`tip`).
    pub tip: Option<String>,
    pub serves_head: Option<String>,
    /// True when the job is a pre-push rung / land-gate job (`is_rung_job`).
    pub rung: bool,
    /// Submit timestamp in unix seconds (`created_at` / `created_ms`).
    pub created: Option<f64>,
    /// Execution start timestamp in unix seconds (attempt `payload_started_at` / `running_ms` / `started_ms` / `started_at`).
    pub started: Option<f64>,
    /// Finish timestamp in unix seconds (`finished_at` / `finished_ms`).
    pub finished: Option<f64>,
    /// True when `finished` was observation-estimated rather than recorded by fabd (`fin_src == "observed"`).
    pub observed_finish: bool,
    /// CPU-seconds recorded for this job (`cpu_s`), or None when the producer did not record it (never silently zeroed).
    pub cpu_s: Option<f64>,
}

/// Front-bound reader of bounded finished Fab TEST jobs since `since_unix_s` (fleetd-front/src/landfab.rs).
pub type ProofJobsRead = Arc<dyn Fn(f64) -> Result<Vec<ProofJob>, String> + Send + Sync>;

/// What `pass:landmeter` publishes into the shared `Land` fold so `fleet q lands` reads it with zero SQLite I/O on the query path.
#[derive(Clone, Debug)]
pub struct PublishedMeter {
    pub at: f64,
    pub jobs: Arc<Result<Vec<ProofJob>, String>>,
}

/// The land meter's proof-job state as `land_phases` sees it.
#[derive(Clone, Copy, Debug)]
pub enum MeterProof<'a> {
    /// No `pass:landmeter` is mounted on the clock (`Binds::meter` is None).
    NotMounted,
    /// `pass:landmeter` is mounted, but has not finished its first pass yet.
    Pending,
    /// `pass:landmeter` completed a pass and published its bounded Fab proof-job read.
    Published(&'a Result<Vec<ProofJob>, String>),
}

pub fn is_rung_job(argv: &[String], serves_head: Option<&str>) -> bool {
    if serves_head.is_some_and(|h| !h.trim().is_empty()) {
        return true;
    }
    if argv.len() > 2 && argv[0] == "bash" && argv[1] == "-c" {
        if argv[2..].iter().any(|w| w.contains("PUSH-START")) {
            return true;
        }
        if argv[2].contains("scripts/land-gate")
            && argv.get(3).is_some_and(|w| matches!(w.as_str(), "land-gate" | "land-preflight"))
        {
            return true;
        }
    }
    false
}

/// One trunk move's commits and whether it was a fast-forward, as `_trunk_entry_commits` reads them.
pub struct MoveCommits {
    pub commits: Vec<LandCommit>,
    pub forward: bool,
    pub lane: Option<String>,
}

fn git_bound(timeout_s: u64) -> Duration {
    Duration::from_secs(timeout_s.clamp(1, 300))
}

pub(crate) fn valid_session(s: &str) -> bool {
    let n = s.chars().count();
    (1..=160).contains(&n) && !s.chars().any(|c| c.is_whitespace() || matches!(c, '=' | ':' | ';' | ','))
}

pub(crate) fn valid_model(s: &str) -> bool {
    let Some((provider, model)) = s.split_once('/') else { return false };
    let provider_ok = (1..=64).contains(&provider.len()) && provider.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let core = model.strip_suffix("[1m]").unwrap_or(model);
    let model_ok = !core.is_empty()
        && core.len() <= 100
        && core.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && core.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'+' | b'-'));
    provider_ok && model_ok
}

fn known_committed(field: &str, valid: fn(&str) -> bool) -> (Option<String>, Vec<String>) {
    let mut unknown = false;
    let mut values = BTreeSet::new();
    for line in field.lines() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        for part in &parts {
            if *part == "UNKNOWN" {
                unknown = true;
            } else if !part.is_empty() && valid(part) {
                values.insert((*part).to_string());
            } else if !part.is_empty() {
                unknown = true;
            }
        }
        if parts.is_empty() || parts == [""] {
            unknown = true;
        }
    }
    let mut ordered: Vec<String> = values.iter().cloned().collect();
    if unknown {
        ordered.push("UNKNOWN".into());
    }
    let one = if !unknown && values.len() == 1 { values.iter().next().cloned() } else { None };
    (one, ordered)
}

type TipIdentities = (Option<String>, Vec<String>, Option<String>, Vec<String>);

fn recorded_tips(repo: &Path, shas: &[String]) -> BTreeMap<String, TipIdentities> {
    let mut out = BTreeMap::new();
    let wanted: BTreeSet<&str> = shas.iter().map(String::as_str).filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())).collect();
    if wanted.is_empty() {
        return out;
    }
    let Some(common) = crate::land::lander::common_gitdir(repo) else { return out };
    for tip in wanted {
        let path = common.join("fleet-commit-provenance").join(format!("{}.json", tip.to_lowercase()));
        let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&path, 131_072, false) else { continue };
        let Ok(record) = serde_json::from_slice::<Value>(&bytes) else { continue };
        if record.get("sha").and_then(Value::as_str) != Some(&tip.to_lowercase()) {
            continue;
        }
        let join = |key: &str| {
            record.get(key).and_then(Value::as_array).map(|xs| xs.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",\n")).unwrap_or_default()
        };
        let (session, sessions) = known_committed(&join("sessions"), valid_session);
        let (model, models) = known_committed(&join("models"), valid_model);
        out.insert(tip.to_lowercase(), (session, sessions, model, models));
    }
    out
}

fn raw_parts(repo: &Path, old: &str, new: &str, timeout_s: u64) -> Vec<CommitParts> {
    const FORMAT: &str = "--format=%H%x00%P%x00%at%x00%ct%x00%s%x00%(trailers:key=Fleet-Seat,valueonly)%x00%(trailers:key=Fleet-Session,key=Fleet-Sessions,valueonly)%x00%(trailers:key=Fleet-Model,key=Fleet-Models,valueonly)";
    let got = crate::land::git::run(repo, &["log", "--topo-order", "-z", FORMAT, new, &format!("^{old}")], git_bound(timeout_s), &[]);
    let mut commits = Vec::new();
    if !got.ok() {
        return commits;
    }
    let mut fields: Vec<&str> = got.out.split('\0').collect();
    if fields.last() == Some(&"") {
        fields.pop();
    }
    if fields.len() < 8 || !fields.len().is_multiple_of(8) {
        return commits;
    }
    for f in fields.as_chunks::<8>().0 {
        let sha = f[0].trim().to_string();
        if sha.len() != 40 || f[2].trim().parse::<f64>().is_err() {
            continue;
        }
        let parents: Vec<String> = f[1].split_whitespace().map(str::to_owned).collect();
        let author_at = f[2].trim().parse::<f64>().ok().filter(|t| t.is_finite() && *t > 0.0);
        let subject: String = f[4].chars().take(200).collect();
        let ct = f[3].trim().parse::<i64>().unwrap_or(0);
        let (session, sessions) = known_committed(f[6], valid_session);
        let (model, models) = known_committed(f[7], valid_model);
        commits.push(CommitParts {
            sha,
            author_at,
            subject,
            session_empty: f[6].trim().is_empty(),
            model_empty: f[7].trim().is_empty(),
            parents,
            ct,
            session,
            sessions,
            model,
            models,
        });
    }
    let pending: Vec<String> = commits.iter().filter(|c| c.session_empty || c.model_empty).map(|c| c.sha.clone()).collect();
    let recorded = recorded_tips(repo, &pending);
    for c in &mut commits {
        let key = c.sha.to_lowercase();
        if let Some((session, sessions, model, models)) = recorded.get(&key) {
            if c.session_empty && c.session.is_none() {
                c.session = session.clone();
                c.sessions = sessions.clone();
            }
            if c.model_empty && c.model.is_none() {
                c.model = model.clone();
                c.models = models.clone();
            }
        }
    }
    commits
}

fn forward_of(old: &str, new: &str, commits: &[CommitParts]) -> bool {
    commits.iter().any(|c| c.sha == new) && commits.iter().any(|c| c.parents.iter().any(|p| p == old))
}

fn finish_move(commits: Vec<CommitParts>, forward: bool) -> MoveCommits {
    let lane = fleetd_bones::land_passes::lane_of(&commits.iter().map(|c| c.subject.clone()).collect::<Vec<_>>());
    MoveCommits {
        commits: commits
            .into_iter()
            .map(|c| LandCommit { sha: c.sha, author_at: c.author_at, session: c.session, sessions: c.sessions, model: c.model, models: c.models })
            .collect(),
        forward,
        lane,
    }
}

pub fn move_commits(repo: &Path, old: &str, new: &str, timeout_s: u64) -> MoveCommits {
    let commits = raw_parts(repo, old, new, timeout_s);
    let forward = forward_of(old, new, &commits);
    finish_move(commits, forward)
}

fn chain_commits(repo: &Path, chain: &[(String, String)], timeout_s: u64) -> Option<BTreeMap<(String, String), MoveCommits>> {
    if chain.len() < 2 {
        return None;
    }
    let commits = raw_parts(repo, &chain[0].0, &chain[chain.len() - 1].1, timeout_s);
    if commits.is_empty() {
        return None;
    }
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in &commits {
        for parent in &c.parents {
            children.entry(parent.clone()).or_default().push(c.sha.clone());
        }
    }
    let mut label: BTreeMap<String, usize> = BTreeMap::new();
    for (i, (_old, new)) in chain.iter().enumerate() {
        label.entry(new.clone()).and_modify(|at| *at = (*at).min(i)).or_insert(i);
    }
    let mut by_move: BTreeMap<usize, Vec<CommitParts>> = BTreeMap::new();
    for c in commits {
        let mut best = label.get(&c.sha).copied();
        for child in children.get(&c.sha).into_iter().flatten() {
            if let Some(at) = label.get(child) {
                best = Some(best.map_or(*at, |b| b.min(*at)));
            }
        }
        let Some(best) = best else { continue };
        label.insert(c.sha.clone(), best);
        by_move.entry(best).or_default().push(c);
    }
    let mut found = BTreeMap::new();
    for (i, (old, new)) in chain.iter().enumerate() {
        let mut commits = by_move.remove(&i).unwrap_or_default();
        if !forward_of(old, new, &commits) {
            return None;
        }
        commits.sort_by_key(|c| -c.ct);
        let forward = forward_of(old, new, &commits);
        found.insert((old.clone(), new.clone()), finish_move(commits, forward));
    }
    Some(found)
}

pub fn moves_commits(repo: &Path, moves: &[(String, String)], timeout_s: u64) -> Vec<MoveCommits> {
    let mut found: BTreeMap<(String, String), MoveCommits> = BTreeMap::new();
    let mut chain: Vec<(String, String)> = Vec::new();
    let flush = |chain: &mut Vec<(String, String)>, found: &mut BTreeMap<(String, String), MoveCommits>| {
        if chain.len() > 1 {
            if let Some(batched) = chain_commits(repo, chain, timeout_s) {
                found.extend(batched);
            }
        } else if let Some((old, new)) = chain.first() {
            found.insert((old.clone(), new.clone()), move_commits(repo, old, new, timeout_s));
        }
        chain.clear();
    };
    for mv in moves {
        if chain.last().is_some_and(|(_, new)| new == &mv.0) || chain.is_empty() {
            chain.push(mv.clone());
        } else {
            flush(&mut chain, &mut found);
            chain.push(mv.clone());
        }
    }
    flush(&mut chain, &mut found);
    moves.iter()
        .map(|mv| found.remove(&(mv.0.clone(), mv.1.clone())).unwrap_or_else(|| move_commits(repo, &mv.0, &mv.1, timeout_s)))
        .collect()
}

#[derive(Clone)]
struct CommitParts {
    sha: String,
    author_at: Option<f64>,
    subject: String,
    session_empty: bool,
    model_empty: bool,
    parents: Vec<String>,
    ct: i64,
    session: Option<String>,
    sessions: Vec<String>,
    model: Option<String>,
    models: Vec<String>,
}

/// The projection body.
pub struct LandsProjection {
    land: Held,
    conf: Conf,
    records: PathBuf,
    /// The fleet home whose `_global/registry.json` names the projects `--project P|--all` reads.
    fleet_home: PathBuf,
    fab_home: PathBuf,
}

impl Body for LandsProjection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let mut l = hold(&self.land);
        let mut changed = false;
        for e in ctx.events() {
            if e.etype != "release.flipped" {
                continue;
            }
            let commit = e.data.get("commit").and_then(Value::as_str).unwrap_or("");
            if commit.is_empty() {
                continue;
            }
            lands_apply(&mut l.lands, LandEvent::ReleaseFlipped {
                commit: commit.into(),
                at: secs(e.at),
                action: e.data.get("action").and_then(Value::as_str).map(str::to_owned),
            });
            changed = true;
        }
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }

    fn answer(&self, args: &[String]) -> Option<Result<Vec<String>, String>> {
        if super::projectlands::asks(args) && !asks_help(args) {
            let registry = super::projectlands::registry_path(&self.fleet_home);
            return Some(super::projectlands::answer(args, secs(SystemTime::now()), self.conf.project_lands_hours, &registry, &super::projectlands::fab_cli));
        }
        self.query(args).map(Ok)
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        if super::projectlands::asks(args) && !asks_help(args) {
            return self.answer(args).map(|r| r.unwrap_or_else(|why| vec![why]));
        }
        let (lands, where_, why, trunk_read, meter_mounted, meter_published) = {
            let l = hold(&self.land);
            (
                l.lands.clone(),
                l.where_.clone(),
                l.why.clone(),
                l.trunk_read.clone(),
                l.meter_mounted,
                l.meter_published.clone(),
            )
        };
        let meter = match (&meter_mounted, &meter_published) {
            (false, _) => MeterProof::NotMounted,
            (true, None) => MeterProof::Pending,
            (true, Some(pub_m)) => MeterProof::Published(pub_m.jobs.as_ref()),
        };
        Some(query_lands(
            LandsRead {
                state: &lands,
                where_: &where_,
                why: why.as_deref(),
                trunk_read: &trunk_read,
                conf: &self.conf,
                records: &self.records,
                fleet_home: &self.fleet_home,
                fab_home: &self.fab_home,
                meter,
            },
            args,
            secs(SystemTime::now()),
        ))
    }
}

fn asks_help(args: &[String]) -> bool {
    args.iter().any(|a| a == "--help" || a == "-h")
}

fn flag_f64(args: &[String], name: &str, default: f64) -> f64 {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(default)
}

fn fmt_num(x: Option<f64>) -> String {
    x.filter(|n| n.is_finite()).map_or_else(|| "UNKNOWN".into(), |n| format!("{n:.1}"))
}

pub(crate) fn fmt_g(x: f64) -> String {
    if (x - x.round()).abs() < 1e-12 {
        format!("{}", x.round() as i64)
    } else {
        let s = format!("{x:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn rows_window(rows: &[LandRow], since: f64, key: fn(&LandRow) -> Option<f64>) -> Vec<f64> {
    rows.iter().filter(|r| r.at >= since).filter_map(key).map(|v| v / 60.0).collect()
}

pub fn window_part(label: &str, rows: &[LandRow], since: f64) -> String {
    let window: Vec<&LandRow> = rows.iter().filter(|r| r.at >= since).collect();
    if window.is_empty() {
        return format!("; {label}: no lands yet");
    }
    let xs: Vec<f64> = window.iter().filter_map(|r| r.call_s).map(|v| v / 60.0).collect();
    format!("; {label}: p50 {} min ({} lands)", fmt_num(pct(&xs, 0.5)), window.len())
}

pub fn unread(why: Option<&str>, trunk_read: &TrunkRead, where_: &Option<super::Where>) -> Option<String> {
    if where_.is_none() {
        return Some(format!("the measured checkout is not found yet ({})", why.unwrap_or("resolving it")));
    }
    match trunk_read {
        TrunkRead::Read => None,
        TrunkRead::Never => Some("the trunk reflog has not been read yet".into()),
        TrunkRead::Absent => Some(format!("the trunk reflog is not there ({})", where_.as_ref().map(|w| w.reflog.display().to_string()).unwrap_or_else(|| "no trunk reflog source is mounted".into()))),
        TrunkRead::Unreadable(e) => Some(e.clone()),
    }
}

fn short_label(minutes: f64) -> String {
    let last = minutes as i64;
    if last % 60 == 0 {
        format!("{}h", last / 60)
    } else {
        format!("{last}m")
    }
}

fn head_lines(state: &LandsState, args: &[String], now: f64, conf: &Conf, read_why: Option<&str>) -> (Vec<String>, usize, usize) {
    let hours = flag_f64(args, "--hours", 24.0).max(0.0);
    let start = now - hours * 3600.0;
    let rows: Vec<&LandRow> = state.lands.iter().filter(|r| r.at >= start).collect();
    let n = rows.len();
    let call_minutes = rows_window(&state.lands, start, |r| r.call_s);
    let commit_minutes = rows_window(&state.lands, start, |r| r.latency_s);
    let calls = call_minutes.len();

    let mut recent: Vec<(String, f64)> = Vec::new();
    if let Some(rel) = &state.release {
        let head: String = rel.commit.chars().take(6).collect();
        recent.push((format!("since {head}"), rel.at));
    }
    recent.push((short_label(conf.meter_last_min), now - conf.meter_last_min * 60.0));

    if let Some(why) = read_why {
        let parts: String = recent.iter().map(|(label, _)| format!("; {label}: p50 UNKNOWN min (UNKNOWN lands)")).collect();
        let head = format!(
            "lands over {}h: UNKNOWN ({why}); land-call-to-main p50 UNKNOWN min, p90 UNKNOWN min{parts}",
            fmt_g(hours),
        );
        let commit = format!("  commit-to-main p50 UNKNOWN min, p90 UNKNOWN min ({why})");
        return (vec![head, commit], n, calls);
    }
    let parts: String = recent.iter().map(|(label, since)| window_part(label, &state.lands, *since)).collect();
    (
        vec![
            format!(
                "lands over {}h: {}; land-call-to-main p50 {} min, p90 {} min ({} with a land call){}",
                fmt_g(hours),
                n,
                fmt_num(pct(&call_minutes, 0.5)),
                fmt_num(pct(&call_minutes, 0.9)),
                calls,
                parts,
            ),
            format!(
                "  commit-to-main p50 {} min, p90 {} min (from each lane's first commit, its build time included; not the land meter)",
                fmt_num(pct(&commit_minutes, 0.5)),
                fmt_num(pct(&commit_minutes, 0.9)),
            ),
        ],
        n,
        calls,
    )
}

fn fnum(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|x| x.is_finite())
}

fn strv<'a>(v: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn obj<'a>(v: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    v.get(key).and_then(Value::as_object)
}

fn read_runs(path: &Path, tail_bytes: u64) -> Result<(Vec<Value>, bool), String> {
    // Stat-keyed tail (filecache): `fleet q lands` on an unchanged record moves 0 read bytes; a
    // landed row's append re-reads only the bounded window, never the whole ledger.
    let (buf, start) = fleetd_infra::filecache::read_tail(path, tail_bytes)
        .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { "the run record does not read".to_string() } else { format!("the run record could not be read ({e})") })?;
    let truncated = start > 0;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        if let Some(nl) = text.find('\n') {
            text.drain(..=nl);
        } else {
            text.clear();
        }
    }
    let mut rows = Vec::new();
    for line in text.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        if row.get("kind").and_then(Value::as_str).unwrap_or("land") != "land" {
            continue;
        }
        rows.push(row);
    }
    rows.sort_by_key(|r| r.get("ts").and_then(Value::as_f64).map(f64::to_bits));
    Ok((rows, truncated))
}

const PHASES: [&str; 10] = [
    "build",
    "fab_job_time_inside_build",
    "review_wait",
    "rest_of_build",
    "own_tests",
    "refusals",
    "node_wait",
    "rung_run",
    "lost_races",
    "push_hook",
];

struct PhaseValues {
    values: Vec<BTreeMap<&'static str, Option<f64>>>,
    rung_cpu: Vec<Option<f64>>,
    modules: BTreeMap<String, usize>,
    whys: BTreeMap<&'static str, String>,
}

fn ts_of(row: &Value) -> f64 {
    fnum(row.get("ts")).unwrap_or(0.0)
}

fn outcome(row: &Value) -> &str {
    row.get("outcome").and_then(Value::as_str).unwrap_or("")
}

fn landed_run<'a>(runs: &[&'a Value], land: &LandRow) -> Option<&'a Value> {
    let hits: Vec<&Value> = runs
        .iter()
        .copied()
        .filter(|r| {
            r.get("pushed").and_then(Value::as_str) == Some(land.new.as_str())
                || r.get("head").and_then(Value::as_str) == Some(land.new.as_str())
        })
        .collect();
    let landed: Vec<&Value> = hits.iter().copied().filter(|r| outcome(r) == "landed").collect();
    landed.last().copied().or_else(|| hits.last().copied())
}

fn expand_path(raw: &str, global: &Path) -> PathBuf {
    let text = raw.replace("{global}", &global.to_string_lossy());
    if let Some(rest) = text.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(text)
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `scripts/land` may append gate notes to `detail`. Only tickets predating the
/// typed push receipt use that field as the main commit. Never parse a prefix.
pub(crate) fn driver_main(row: &Map<String, Value>) -> Option<&str> {
    let Some(push) = row.get("pushed") else { return row.get("detail")?.as_str() };
    if push.get("ref")?.as_str()? != "refs/heads/main" || push.get("repo")?.as_str()?.trim().is_empty() {
        return None;
    }
    push.get("sha")?.as_str().filter(|s| crate::land::git::is_oid(s))
}

pub fn current_driver_row(row: &Value) -> Option<Value> {
    let obj = row.as_object()?;
    // A backfill may know the exact pushed commit but no longer have its branch. Keep its
    // clock for SHA matching, without grouping unrelated unknowns under a synthetic lane.
    let lane = match obj.get("lane")? {
        Value::String(name) if !name.is_empty() => Value::String(name.clone()),
        Value::Null if obj.get("lane_unknown").and_then(Value::as_str).is_some_and(|why| !why.is_empty())
            && obj.get("tip").and_then(Value::as_str).is_some_and(is_hex40) => Value::Null,
        _ => return None,
    };
    let end_ts = obj.get("ts").and_then(Value::as_str).and_then(fleetd_infra::time::parse_ts_epoch)?;
    let wall = fnum(obj.get("wall_s")).filter(|w| *w >= 0.0);
    let call_ts = match wall.or_else(|| fnum(obj.get("door_wait_s")).filter(|w| *w >= 0.0)) {
        Some(w) => end_ts - w,
        None => end_ts,
    };
    let raw_outcome = obj.get("outcome").and_then(Value::as_str).unwrap_or("");
    let norm_outcome = if raw_outcome == "pushed" { "landed" } else { raw_outcome };
    let mut out = Map::new();
    out.insert("kind".into(), Value::String("land".into()));
    out.insert("ts".into(), json_f64(call_ts));
    out.insert("lane".into(), lane);
    out.insert("outcome".into(), Value::String(norm_outcome.to_owned()));
    if raw_outcome == "pushed" {
        if let Some(main) = driver_main(obj).filter(|s| is_hex40(s)) {
            out.insert("pushed".into(), Value::String(main.to_owned()));
        } else if obj.contains_key("pushed") {
            // land_call otherwise falls back to the attempted tip for a malformed receipt.
            return None;
        }
    }
    if let Some(tip) = obj.get("tip").and_then(Value::as_str).filter(|s| is_hex40(s)) {
        out.insert("head".into(), Value::String(tip.to_owned()));
    }
    if let Some(w) = wall {
        out.insert("wall_s".into(), json_f64(w));
    }
    if let Some(phases) = obj.get("phases").and_then(Value::as_object) {
        let kept: Map<String, Value> = phases.iter().filter(|(_, v)| fnum(Some(v)).is_some_and(|x| x >= 0.0)).map(|(k, v)| (k.clone(), v.clone())).collect();
        out.insert("phases".into(), Value::Object(kept));
    }
    for key in ["preflight_job", "pregate_job", "train_job"] {
        if let Some(job) = obj.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            out.insert(key.into(), Value::String(job.to_owned()));
        }
    }
    out.insert("current_driver".into(), Value::Bool(true));
    Some(Value::Object(out))
}

fn read_current_driver_runs(path: &Path, tail_bytes: u64) -> Result<(Vec<Value>, bool), String> {
    let (buf, start) = fleetd_infra::filecache::read_tail(path, tail_bytes)
        .map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { "the run record does not read".to_string() } else { format!("the run record could not be read ({e})") })?;
    let truncated = start > 0;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        if let Some(nl) = text.find('\n') {
            text.drain(..=nl);
        } else {
            text.clear();
        }
    }
    let mut rows: Vec<Value> = text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).filter_map(|row| current_driver_row(&row)).collect();
    rows.sort_by_key(|r| r.get("ts").and_then(Value::as_f64).map(f64::to_bits));
    Ok((rows, truncated))
}

/// The extra ledger for the meter and the trunk fold. Never count the measured checkout's own ledger twice.
pub fn current_runs_path(land_runs: &Path, repo: &Path, fleet_home: &Path, fab_home: &Path) -> Option<PathBuf> {
    followed_runs_path(repo, fleet_home, fab_home).filter(|p| p != land_runs)
}

/// The resident's ledger and its sibling gate claims belong only to the followed project.
fn followed_runs_path(repo: &Path, fleet_home: &Path, fab_home: &Path) -> Option<PathBuf> {
    let global = fleet_home.join("_global");
    let fleet = fleetd_store::settings::products::Product::fleet(
        &global,
        Some(fab_home),
        fleetd_store::settings::catalog::Catalog::shipped_fleet_arc(),
    );
    let lookup_path = |key: &str| {
        fleet
            .lookup(key, None)
            .and_then(|(v, _)| v.as_str().map(str::to_owned))
            .filter(|s| !s.trim().is_empty())
            .map(|s| expand_path(&s, &global))
    };
    let (followed, current_path) = (lookup_path("release.follow.repo")?, lookup_path("release.follow.land_runs")?);
    (crate::land::lander::project_identity(&crate::land::lander::project_root(&followed))
        == crate::land::lander::project_identity(&crate::land::lander::project_root(repo)))
    .then_some(current_path)
}

/// Read the measured checkout's `land_runs.jsonl` plus the resident's record if distinct.
fn read_all_runs(land_runs: &Path, tail_bytes: u64, driver: Option<&Path>) -> Result<(Vec<Value>, bool), String> {
    let primary = read_runs(land_runs, tail_bytes);
    let current_extra = driver.filter(|p| *p != land_runs).and_then(|p| read_current_driver_runs(p, tail_bytes).ok());
    match (primary, current_extra) {
        (Ok((mut rows, trunc)), Some((extra, extra_trunc))) => {
            rows.extend(extra);
            rows.sort_by_key(|r| r.get("ts").and_then(Value::as_f64).map(f64::to_bits));
            Ok((rows, trunc || extra_trunc))
        }
        (Ok(got), None) => Ok(got),
        (Err(_), Some(got)) => Ok(got),
        (Err(why), None) => Err(why),
    }
}

fn union_s(intervals: &[(f64, f64)]) -> f64 {
    let mut sorted: Vec<(f64, f64)> = intervals
        .iter()
        .copied()
        .filter(|(a, b)| a.is_finite() && b.is_finite() && *b > *a)
        .collect();
    sorted.sort_by(|x, y| x.0.total_cmp(&y.0).then_with(|| x.1.total_cmp(&y.1)));
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for (a, b) in sorted {
        if let Some(last) = merged.last_mut() {
            if a <= last.1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        merged.push((a, b));
    }
    merged.into_iter().map(|(a, b)| b - a).sum()
}

fn sha12(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let end = trimmed.char_indices().nth(12).map_or(trimmed.len(), |(i, _)| i);
    Some(&trimmed[..end])
}

fn attribute_jobs<'a>(rows: &[LandRow], jobs: &'a [ProofJob]) -> BTreeMap<String, Vec<&'a ProofJob>> {
    let mut owner: BTreeMap<String, &str> = BTreeMap::new();
    let mut landed_at: BTreeMap<String, f64> = BTreeMap::new();
    for land in rows {
        if let Some(k) = sha12(&land.new) {
            owner.entry(k.to_owned()).or_insert(land.new.as_str());
            landed_at.entry(k.to_owned()).and_modify(|t| *t = t.min(land.at)).or_insert(land.at);
        }
        for c in &land.commits {
            if let Some(k) = sha12(&c.sha) {
                owner.entry(k.to_owned()).or_insert(land.new.as_str());
                landed_at.entry(k.to_owned()).and_modify(|t| *t = t.min(land.at)).or_insert(land.at);
            }
        }
    }
    let mut proof: BTreeMap<String, Vec<&'a ProofJob>> = BTreeMap::new();
    for job in jobs {
        if let Some(named) = job.serves_head.as_deref().and_then(sha12) {
            if let Some(land_new) = owner.get(named) {
                proof.entry((*land_new).to_owned()).or_default().push(job);
            }
            continue;
        }
        if let Some(tip) = job.tip.as_deref().and_then(sha12) {
            if let (Some(land_new), Some(at), Some(created)) = (owner.get(tip), landed_at.get(tip), job.created.filter(|c| c.is_finite())) {
                if created < *at {
                    proof.entry((*land_new).to_owned()).or_default().push(job);
                }
            }
        }
    }
    proof
}

fn build_job_parts(start: Option<f64>, end: Option<f64>, jobs: &[&ProofJob], job_fault: Option<&str>) -> (Option<f64>, Option<f64>, Option<String>) {
    let (Some(start), Some(end)) = (start.filter(|x| x.is_finite()), end.filter(|x| x.is_finite())) else {
        return (None, None, Some("BUILD endpoints are UNKNOWN or reversed".into()));
    };
    if end < start {
        return (None, None, Some("BUILD endpoints are UNKNOWN or reversed".into()));
    }
    let build = end - start;
    if let Some(why) = job_fault {
        return (None, None, Some(why.to_owned()));
    }
    if jobs.is_empty() {
        return (None, None, Some("no attributed proof jobs".into()));
    }
    let mut intervals = Vec::new();
    for job in jobs {
        if let Some(a) = job.created.filter(|x| x.is_finite()) {
            if a >= end {
                continue;
            }
        }
        let (Some(a), Some(b)) = (job.created.filter(|x| x.is_finite()), job.finished.filter(|x| x.is_finite())) else {
            return (None, None, Some("a proof job's recorded submit/finish is UNKNOWN or reversed".into()));
        };
        if b < a || job.observed_finish {
            return (None, None, Some("a proof job's recorded submit/finish is UNKNOWN or reversed".into()));
        }
        if b > start {
            intervals.push((start.max(a), end.min(b)));
        }
    }
    let fab_in = union_s(&intervals);
    (Some(fab_in), Some((build - fab_in).max(0.0)), None)
}

fn own_tests_seconds(own: &[&ProofJob]) -> Option<f64> {
    let mut total = 0.0;
    let mut any = false;
    for j in own {
        if let (Some(a), Some(b)) = (j.created.filter(|x| x.is_finite()), j.finished.filter(|x| x.is_finite())) {
            if b >= a {
                total += b - a;
                any = true;
            }
        }
    }
    any.then_some(total)
}

fn rung_spans(rung: &[&ProofJob]) -> (Option<f64>, Option<f64>) {
    let mut run = Vec::new();
    let mut queued = Vec::new();
    for j in rung {
        if let (Some(s), Some(f)) = (j.started.filter(|x| x.is_finite()), j.finished.filter(|x| x.is_finite())) {
            if f >= s {
                run.push((s, f));
            }
        }
        if let (Some(c), Some(s)) = (j.created.filter(|x| x.is_finite()), j.started.filter(|x| x.is_finite())) {
            if s >= c {
                queued.push((c, s));
            }
        }
    }
    let run_u = union_s(&run);
    let rung_run = (!run.is_empty()).then_some(run_u);
    let node_wait = (!queued.is_empty()).then(|| {
        let mut both = queued;
        both.extend_from_slice(&run);
        (union_s(&both) - run_u).max(0.0)
    });
    (node_wait, rung_run)
}

fn job_cpu(rung: &[&ProofJob]) -> Option<f64> {
    let mut total = 0.0;
    let mut any = false;
    for j in rung {
        if let Some(c) = j.cpu_s.filter(|x| x.is_finite() && *x >= 0.0) {
            total += c;
            any = true;
        }
    }
    any.then_some(total)
}

fn is_current_driver_row(run: &Value) -> bool {
    run.get("current_driver").and_then(Value::as_bool) == Some(true)
}

fn land_phases(rows: &[LandRow], runs: &[Value], truncated: bool, meter: MeterProof<'_>) -> PhaseValues {
    let refs: Vec<&Value> = runs.iter().collect();
    let mut by_lane: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for r in &refs {
        if let Some(lane) = r.get("lane").and_then(Value::as_str) {
            if outcome(r) != "dry-run" {
                by_lane.entry(lane.to_string()).or_default().push(*r);
            }
        }
    }
    let first_run_ts = refs.first().map(|r| ts_of(r)).unwrap_or(0.0);
    let mut whys: BTreeMap<&'static str, String> = BTreeMap::new();
    whys.insert("review_wait", "no cached send/verdict record".into());
    let (proof_map, job_fault): (Option<BTreeMap<String, Vec<&ProofJob>>>, Option<String>) = match meter {
        MeterProof::NotMounted => (None, Some("the land meter is not mounted".into())),
        MeterProof::Pending => (None, Some("the land meter has not completed a pass yet".into())),
        MeterProof::Published(Err(why)) => (None, Some(why.clone())),
        MeterProof::Published(Ok(jobs)) => (Some(attribute_jobs(rows, jobs)), None),
    };
    if let Some(why) = &job_fault {
        whys.insert("jobs", why.clone());
    }
    let mut values = Vec::new();
    let mut rung_cpu = Vec::new();
    let mut any_attributed = false;
    let mut any_rung = false;
    let mut any_own = false;
    for land in rows {
        let mut v: BTreeMap<&'static str, Option<f64>> = PHASES.iter().map(|p| (*p, None)).collect();
        let run = landed_run(&refs, land);
        let lane = land.lane.clone().or_else(|| run.and_then(|r| r.get("lane").and_then(Value::as_str)).map(str::to_owned));
        let mut first_call: Option<f64> = None;
        if let (Some(lane), Some(first_at)) = (lane.as_deref(), land.first_at) {
            if let Some(lane_runs) = by_lane.get(lane) {
                if !lane_runs.is_empty() {
                    let first_ts = lane_runs.iter().map(|r| ts_of(r)).fold(f64::INFINITY, f64::min);
                    let edge = truncated && lane_runs.first().is_some_and(|r| ts_of(r) == first_run_ts);
                    let build = first_ts - first_at;
                    if build >= 0.0 && !edge {
                        v.insert("build", Some(build));
                        first_call = Some(first_ts);
                    } else if build < 0.0 {
                        whys.entry("build").or_insert_with(|| "a land's first commit postdates the lane's first run".into());
                    } else if edge {
                        whys.entry("build").or_insert_with(|| "the lane's first land call is UNKNOWN or outside the run tail".into());
                    }
                }
            }
        }
        if v.get("build").copied().flatten().is_none() {
            whys.entry("build").or_insert_with(|| "the lane's first land call is UNKNOWN or outside the run tail".into());
        }
        let jobs_for_land: &[&ProofJob] = proof_map
            .as_ref()
            .and_then(|m| m.get(&land.new))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if !jobs_for_land.is_empty() {
            any_attributed = true;
        }
        let build_why = if first_call.is_none() && job_fault.is_none() {
            Some("the lane's first land call is UNKNOWN or outside the run tail")
        } else {
            job_fault.as_deref()
        };
        let (fab_in, rest_in, parts_why) = build_job_parts(land.first_at, first_call, jobs_for_land, build_why);
        v.insert("fab_job_time_inside_build", fab_in);
        v.insert("rest_of_build", rest_in);
        if let Some(why) = parts_why {
            whys.entry("fab_job_time_inside_build").or_insert_with(|| why.clone());
            whys.entry("rest_of_build").or_insert_with(|| why);
        }

        let is_driver = run.is_some_and(is_current_driver_row);
        if let (Some(lane), Some(run)) = (lane.as_deref(), run) {
            if !is_driver {
                let run_ts = ts_of(run);
                let refused: f64 = by_lane
                    .get(lane)
                    .into_iter()
                    .flatten()
                    .filter(|r| !is_current_driver_row(r) && outcome(r).starts_with("refused") && ts_of(r) <= run_ts)
                    .map(|r| fnum(r.get("wall_s")).unwrap_or(0.0))
                    .fold(0.0, |acc, x| acc + x);
                v.insert("refusals", Some(refused));
            } else {
                whys.entry("refusals").or_insert_with(|| "the land run record carries no refused-run wall_s".into());
            }
        } else {
            whys.entry("refusals").or_insert_with(|| "no matching land run record in the window".into());
        }
        if let Some(run) = run {
            if !is_driver {
                let lost = obj(run, "phases").and_then(|p| fnum(p.get("requalify"))).unwrap_or(0.0);
                v.insert("lost_races", Some(lost));
            } else {
                whys.entry("lost_races").or_insert_with(|| "the land run record carries no phases wall split".into());
            }
        } else {
            whys.entry("lost_races").or_insert_with(|| "no matching land run record in the window".into());
        }

        let mut row_rung_cpu = run
            .and_then(|r| fnum(r.get("rung_cpu_s")))
            .filter(|c| *c >= 0.0);
        if proof_map.is_some() {
            let rung: Vec<&ProofJob> = jobs_for_land.iter().copied().filter(|j| j.rung).collect();
            let own: Vec<&ProofJob> = jobs_for_land.iter().copied().filter(|j| !j.rung).collect();
            if !rung.is_empty() {
                any_rung = true;
            }
            if !own.is_empty() {
                any_own = true;
            }
            v.insert("own_tests", own_tests_seconds(&own));
            let (nw, rr) = rung_spans(&rung);
            v.insert("node_wait", nw);
            v.insert("rung_run", rr);
            if let Some(cpu) = job_cpu(&rung) {
                row_rung_cpu = Some(cpu);
            }
            if let Some(run) = run {
                if !is_driver {
                    let reproved = obj(run, "train")
                        .and_then(|t| t.get("reproved"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if reproved == 0 {
                        let phases = obj(run, "phases");
                        let push_wall: f64 = ["train", "push", "requalify"]
                            .iter()
                            .map(|k| phases.and_then(|p| fnum(p.get(*k))).unwrap_or(0.0))
                            .sum();
                        if let (Some(nw), Some(rr)) = (nw, rr) {
                            let hook = push_wall - (nw + rr);
                            if hook >= 0.0 {
                                v.insert("push_hook", Some(hook));
                            } else {
                                whys.entry("push_hook").or_insert_with(|| "attributed rung wall exceeded recorded push wall".into());
                            }
                        } else {
                            whys.entry("push_hook").or_insert_with(|| "no rung job queue/run span to subtract from push wall".into());
                        }
                    } else {
                        whys.entry("push_hook").or_insert_with(|| "reproved train land carries a lost pair outside attributed proof".into());
                    }
                } else {
                    whys.entry("push_hook").or_insert_with(|| "the land run record carries no phases wall split".into());
                }
            } else {
                whys.entry("push_hook").or_insert_with(|| "no matching land run record in the window".into());
            }
        }
        values.push(v);
        rung_cpu.push(row_rung_cpu);
    }
    if proof_map.is_some() && !rows.is_empty() {
        if !any_attributed {
            whys.entry("jobs").or_insert_with(|| "no proof jobs attributed to these lands".into());
        } else {
            if !any_own {
                whys.entry("own_tests").or_insert_with(|| "no non-rung proof jobs attributed to these lands".into());
            }
            if !any_rung {
                whys.entry("node_wait").or_insert_with(|| "no rung jobs attributed to these lands".into());
                whys.entry("rung_run").or_insert_with(|| "no rung jobs attributed to these lands".into());
                whys.entry("rung_cpu").or_insert_with(|| "no rung jobs attributed to these lands".into());
            } else {
                whys.entry("node_wait").or_insert_with(|| "no rung job carried recorded queue/start timestamps".into());
                whys.entry("rung_run").or_insert_with(|| "no rung job carried recorded start/finish timestamps".into());
                whys.entry("rung_cpu").or_insert_with(|| "no rung job carried a CPU reading".into());
            }
        }
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in runs {
        if outcome(r) != "landed" {
            continue;
        }
        let text = r
            .get("rung")
            .and_then(Value::as_array)
            .map(|xs| xs.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default();
        for m in module_tokens(&text).into_iter().collect::<BTreeSet<_>>() {
            *counts.entry(m).or_insert(0) += 1;
        }
    }
    PhaseValues { values, rung_cpu, modules: counts, whys }
}

fn module_tokens(script: &str) -> Vec<String> {
    const ROOTS: [&str; 8] = ["tests", "fleetd", "fabd", "land", "client", "scripts", "tools", "staging"];
    let b = script.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if i > 0 && word(b[i - 1]) {
            i += 1;
            continue;
        }
        let mut hit = None;
        for root in ROOTS {
            if b[i..].starts_with(root.as_bytes()) {
                let at = i + root.len();
                if b.get(at) == Some(&b'.') && b.get(at + 1).is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') {
                    hit = Some(at + 1);
                    break;
                }
            }
        }
        if let Some(mut end) = hit {
            while b.get(end).is_some_and(|c| word(*c) || *c == b'.') {
                end += 1;
            }
            out.push(script[i..end].trim_end_matches('.').to_string());
            i = end;
        } else {
            i += 1;
        }
    }
    out.retain(|x| !x.is_empty());
    out
}

fn summarize_phases(got: PhaseValues, top_modules: usize) -> Vec<String> {
    let lands_n = got.values.len();
    let mut bits = Vec::new();
    for name in PHASES {
        let xs: Vec<f64> = got.values.iter().filter_map(|v| v.get(name).copied().flatten()).collect();
        let known = xs.len();
        if known == 0 {
            let job_derived = !matches!(name, "build" | "refusals" | "lost_races");
            let reason = got
                .whys
                .get(name)
                .or_else(|| job_derived.then(|| got.whys.get("jobs")).flatten())
                .cloned()
                .unwrap_or_else(|| "no land in the window answered it".into());
            bits.push(format!("{} UNKNOWN ({reason})", name.replace('_', "-")));
            continue;
        }
        let tail = if known == lands_n { String::new() } else { format!(" ({known}/{lands_n} lands)") };
        let fmt_min = |x: f64| {
            let m = x / 60.0;
            format!("{:.1}", if m == 0.0 { 0.0 } else { m })
        };
        bits.push(format!(
            "{} {}/{} min{}",
            name.replace('_', "-"),
            median(&xs).map_or_else(|| "UNKNOWN".into(), fmt_min),
            pct(&xs, 0.9).map_or_else(|| "UNKNOWN".into(), fmt_min),
            tail,
        ));
    }
    let cpus: Vec<f64> = got.rung_cpu.into_iter().flatten().collect();
    if cpus.is_empty() {
        let reason = got
            .whys
            .get("rung_cpu")
            .or_else(|| got.whys.get("jobs"))
            .cloned()
            .unwrap_or_else(|| "no rung job carried a CPU reading".into());
        bits.push(format!("rung-cpu UNKNOWN ({reason})"));
    } else {
        bits.push(format!(
            "rung-cpu {:.0}/{:.0} s per land ({}/{})",
            median(&cpus).unwrap_or(0.0),
            pct(&cpus, 0.9).unwrap_or(0.0),
            cpus.len(),
            lands_n,
        ));
    }
    let mut modules: Vec<(String, usize)> = got.modules.into_iter().collect();
    modules.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let named: Vec<String> = modules.iter().take(top_modules.max(1)).map(|(m, n)| format!("{m}×{n}")).collect();
    if !named.is_empty() {
        bits.push(format!("top rung modules by selection: {}", named.join(", ")));
    }
    vec![format!("  phases over {} lands: {}", lands_n, bits.join("; "))]
}

fn phases_lines(rows: &[LandRow], runs: &[Value], truncated: bool, meter: MeterProof<'_>, top_modules: usize) -> Vec<String> {
    summarize_phases(land_phases(rows, runs, truncated, meter), top_modules)
}

pub(crate) fn model_id(s: &str) -> bool {
    let core = s.strip_suffix("[1m]").unwrap_or(s);
    !core.is_empty()
        && core.len() <= 100
        && core.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && core.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'+' | b'-'))
}

pub fn session_models(records: &Path) -> BTreeMap<String, String> {
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Ok(entries) = fs::read_dir(records) else { return BTreeMap::new() };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        let Some(seat) = name.strip_suffix(".json") else { continue };
        if !valid_name(seat) {
            continue;
        }
        let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&ent.path(), 1_048_576, false) else { continue };
        let Ok(record) = serde_json::from_slice::<Value>(&bytes) else { continue };
        if record.get("seat").and_then(Value::as_str) != Some(seat) {
            continue;
        }
        let Some(session) = record.get("session").and_then(Value::as_str).filter(|s| valid_session(s) && *s != "UNKNOWN") else { continue };
        let model_key = if record.get("harness").and_then(Value::as_str) == Some("claude-proxy") { "upstream_model" } else { "model" };
        let Some(model) = record.get(model_key).and_then(Value::as_str).filter(|m| model_id(m)) else { continue };
        let provider = record.get("provider").and_then(Value::as_str).filter(|p| valid_name(p));
        let shown = provider.map_or_else(|| model.to_string(), |p| crate::commitguard::provenance::format_fleet_model(p, model));
        found.entry(session.to_string()).or_default().insert(shown);
    }
    found.into_iter().filter_map(|(s, ms)| (ms.len() == 1).then(|| (s, ms.into_iter().next().unwrap()))).collect()
}

pub fn commit_models_exact(c: &LandCommit, known: &BTreeMap<String, String>) -> (BTreeSet<String>, Option<&'static str>) {
    let mut own: Vec<&str> = c.models.iter().map(String::as_str).collect();
    if let Some(m) = &c.model {
        own.push(m);
    }
    let mut models: BTreeSet<String> = own.iter().filter(|m| **m != "UNKNOWN").map(|s| (*s).to_string()).collect();
    if !own.is_empty() && !own.contains(&"UNKNOWN") {
        return (models, None);
    }
    let mut sessions: BTreeSet<&str> = c.sessions.iter().map(String::as_str).collect();
    if let Some(s) = &c.session {
        sessions.insert(s);
    }
    sessions.remove("UNKNOWN");
    if sessions.is_empty() {
        return (models, Some("no session trailer"));
    }
    let mut missing = false;
    for s in sessions {
        if let Some(m) = known.get(s) {
            models.insert(m.clone());
        } else {
            missing = true;
        }
    }
    (models, missing.then_some("no session record"))
}

pub fn shown_attribution(r: &LandRow, known: &BTreeMap<String, String>) -> String {
    let mut models = BTreeSet::new();
    let mut whys = BTreeSet::new();
    for c in &r.commits {
        let (got, why) = commit_models_exact(c, known);
        models.extend(got);
        if let Some(w) = why {
            whys.insert(w);
        }
    }
    let mut shown: Vec<String> = models.into_iter().collect();
    shown.extend(whys.iter().map(|w| format!("UNKNOWN({w})")));
    if r.commits.is_empty() {
        shown = vec!["UNKNOWN(no commits read)".into()];
    }
    let sessions: Vec<String> = r.sessions.iter().map(|s| if s == "UNKNOWN" { "UNKNOWN(no session trailer)".into() } else { s.clone() }).collect();
    if let Some(one) = &r.session {
        return format!(" session={} models={}", one, shown.join("+"));
    }
    format!(" sessions={} models={}", if sessions.is_empty() { "UNKNOWN(no session trailer)".into() } else { sessions.join(",") }, shown.join("+"))
}

fn rows_lines(rows: &[&LandRow], known: &BTreeMap<String, String>) -> Vec<String> {
    rows.iter()
        .map(|r| {
            format!(
                "  {} {} {:<6} {:3} commit(s) call {:>7} min  commit {:>7} min  {}{}",
                clock_day_hm(Some(r.at)),
                r.new.chars().take(10).collect::<String>(),
                r.kind,
                r.n,
                fmt_num(r.call_s.map(|v| v / 60.0)),
                fmt_num(r.latency_s.map(|v| v / 60.0)),
                r.lane.as_deref().unwrap_or("-"),
                shown_attribution(r, known),
            )
        })
        .collect()
}

#[derive(Clone)]
struct Flight {
    lane: String,
    state: String,
    age_s: Option<f64>,
    wait_s: Option<f64>,
    run_s: Option<f64>,
    runs: usize,
    pids: Vec<u32>,
    driving: Option<Value>,
    first: Option<String>,
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fleetd_infra::fs::read_no_follow(path, 65_536, false).ok()?.0).ok()
}

fn pid_start(pid: u32) -> Option<f64> {
    let bytes = fleetd_infra::fs::read_no_follow(Path::new(&format!("/proc/{pid}/stat")), 16_384, false).ok()?.0;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let rp = text.rfind(')')?;
    text[rp + 2..].split_whitespace().nth(19)?.parse::<f64>().ok()
}

fn pid_alive(pid: u32, started: Option<f64>) -> bool {
    pid_start(pid).is_some_and(|now| started.is_none_or(|marked| now == marked))
}

fn marker_flights(dir: &Path, now: f64) -> std::io::Result<Vec<(String, Flight)>> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for ent in entries.flatten() {
        if ent.path().extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Some(row) = read_json(&ent.path()).and_then(|v| v.as_object().cloned()) else { continue };
        let Some(pid) = fnum(row.get("pid")).filter(|p| *p > 0.0) else { continue };
        let pid = pid as u32;
        if !pid_alive(pid, fnum(row.get("pid_start"))) {
            continue;
        }
        let running = fnum(row.get("running_at"));
        let run = fnum(row.get("ran_s")).unwrap_or(0.0) + running.map(|at| (now - at).max(0.0)).unwrap_or(0.0);
        let started = fnum(row.get("started")).unwrap_or(now);
        let age = (now - started).max(0.0);
        let phase = strv(&row, "phase").unwrap_or("unknown");
        let mut state = if phase == "push" { if running.is_some() { "running" } else { "queued" } } else { phase }.to_string();
        let jobs: Vec<String> = row.get("jobs").and_then(Value::as_array).map(|xs| xs.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
        let mut driving = row.get("driving").filter(|v| v.is_object()).cloned();
        if let Some(d) = &driving {
            let mut d = d.as_object().cloned().unwrap_or_default();
            d.insert("phase".into(), Value::String(phase.into()));
            d.insert("rung_s".into(), running.map(|at| json_f64((now - at).max(0.0))).unwrap_or(Value::Null));
            d.insert("jobs".into(), Value::Array(jobs.iter().map(|j| Value::String(j.clone())).collect()));
            driving = Some(Value::Object(d));
            state = "driving".into();
        }
        let where_ = strv(&row, "where").unwrap_or("?").to_string();
        let first = strv(&row, "first").filter(|s| !s.is_empty()).map(str::to_owned);
        out.push((where_, Flight {
            lane: strv(&row, "lane").unwrap_or("").into(),
            state,
            age_s: Some(age),
            wait_s: Some((age - run).max(0.0)),
            run_s: Some(run),
            runs: 1,
            pids: vec![pid],
            driving,
            first,
        }));
    }
    Ok(out)
}

fn json_f64(x: f64) -> Value {
    serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number)
}

fn uptime() -> Option<f64> {
    String::from_utf8_lossy(&fleetd_infra::fs::read_no_follow(Path::new("/proc/uptime"), 4096, false).ok()?.0).split_whitespace().next()?.parse::<f64>().ok()
}

fn in_project(repo: &Path, cwd: &Path) -> bool {
    let root = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let w = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    if w == root {
        return true;
    }
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&w.join(".git"), 65_536, false) else { return false };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let Some(rest) = text.trim().strip_prefix("gitdir:").map(str::trim) else { return false };
    let gd = if Path::new(rest).is_absolute() { PathBuf::from(rest) } else { w.join(rest) };
    let gd = gd.canonicalize().unwrap_or(gd);
    gd.starts_with(root.join(".git"))
}

fn realpath(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn lander_worktree(argv: &[String], cwd: &Path) -> Option<PathBuf> {
    let at = argv.iter().position(|a| Path::new(a).file_name().and_then(|x| x.to_str()) == Some("lander.py"))?;
    let rest = &argv[at + 1..];
    if !rest.iter().any(|a| a == "--apply") || rest.iter().any(|a| matches!(a.as_str(), "report" | "meter" | "revert")) {
        return None;
    }
    let repo = rest.iter().position(|a| a == "--repo").and_then(|i| rest.get(i + 1));
    Some(realpath(&repo.map_or_else(|| cwd.to_path_buf(), |r| cwd.join(r))))
}

fn process_flights(repo: &Path) -> Vec<(String, Flight)> {
    let mut out = Vec::new();
    let up = uptime();
    let Ok(entries) = fs::read_dir("/proc") else { return out };
    for ent in entries.flatten() {
        let Some(pid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok((cmd, _)) = fleetd_infra::fs::read_no_follow(Path::new(&format!("/proc/{pid}/cmdline")), 65_536, false) else { continue };
        let argv: Vec<String> = cmd.split(|b| *b == 0).filter(|x| !x.is_empty()).map(|x| String::from_utf8_lossy(x).into_owned()).collect();
        let Ok(cwd) = fs::read_link(format!("/proc/{pid}/cwd")) else { continue };
        let Some(where_) = lander_worktree(&argv, &cwd) else { continue };
        if !in_project(repo, &where_) {
            continue;
        }
        let age = pid_start(pid).and_then(|start| up.map(|u| (u - start / 100.0).max(0.0)));
        out.push((where_.to_string_lossy().into_owned(), Flight {
            lane: where_.file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| "?".into()),
            state: "unmarked".into(),
            age_s: age,
            wait_s: None,
            run_s: None,
            runs: 1,
            pids: vec![pid],
            driving: None,
            first: None,
        }));
    }
    out
}

fn merge_flight(lanes: &mut BTreeMap<String, Flight>, where_: String, got: Flight) {
    let Some(row) = lanes.get_mut(&where_) else {
        let mut got = got;
        if got.lane.is_empty() {
            got.lane = Path::new(&where_).file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| "?".into());
        }
        lanes.insert(where_, got);
        return;
    };
    row.runs += 1;
    row.pids.extend(got.pids.iter().copied());
    if got.age_s.unwrap_or(0.0) > row.age_s.unwrap_or(0.0) {
        let runs = row.runs;
        let pids = row.pids.clone();
        let lane = if got.lane.is_empty() { row.lane.clone() } else { got.lane.clone() };
        *row = got;
        row.lane = lane;
        row.runs = runs;
        row.pids = pids;
    }
}

/// scripts/land can hand over while an older driver still holds gates. Join each live driver's
/// claims to the door's published, unsettled tickets. Neither a claim nor enqueue time is a job clock.
fn resident_flights(queue: &Path, now: f64) -> Result<BTreeMap<String, Flight>, String> {
    fn entries(path: &Path) -> Result<impl Iterator<Item = std::io::Result<fs::DirEntry>>, String> {
        let entries = match fs::read_dir(path) {
            Ok(dir) => Some(dir),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None, // idle or just released
            Err(e) => return Err(e.to_string()),
        };
        Ok(entries.into_iter().flatten())
    }
    let mut holds = BTreeMap::new();
    for driver in entries(&queue.join("inflight"))? {
        let driver = driver.map_err(|e| e.to_string())?;
        let Some(pid) = driver.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if !driver.file_type().is_ok_and(|t| t.is_dir()) || !fleetd_infra::proc::pid_alive(pid) { continue; }
        for claim in entries(&driver.path())? {
            let claim = claim.map_err(|e| e.to_string())?;
            let Ok(name) = claim.file_name().into_string() else { continue };
            let Some((kind @ ("train" | "pregate"), ticket)) = name.split_once('.') else { continue };
            if !claim.file_type().is_ok_and(|t| t.is_file()) { continue; }
            // Train wins over a simultaneous pre-gate, both for this ticket and for a retry on its lane.
            let hold = holds.entry(ticket.to_owned()).or_insert((kind == "train", pid));
            if kind == "train" { *hold = (true, pid); }
        }
    }
    let mut lanes = BTreeMap::new();
    if holds.is_empty() { return Ok(lanes); }
    for ticket in crate::land::door::shadow::pending_tickets(queue)? {
        let Some((train, pid)) = holds.remove(&ticket.ticket_id) else { continue };
        let Some(lane) = ticket.lane else { continue };
        if !train && lanes.contains_key(&lane) { continue; }
        // A train's own clock is its train_start (or train_end/push) stamp: the ticket's since_ns while its stage is
        // train or push. Any other stage, or no stamp, leaves the age UNKNOWN ('?'); wait and run are never invented.
        let age_s = if train && matches!(ticket.stage.as_deref(), Some("train" | "push")) {
            ticket.since_ns.map(|ns| (now - ns as f64 / 1e9).max(0.0))
        } else {
            None
        };
        lanes.insert(lane.clone(), Flight {
            lane, state: if train { "train" } else { "pre-gate" }.into(),
            age_s, wait_s: None, run_s: None, runs: 1, pids: vec![pid], driving: None, first: None,
        });
    }
    Ok(lanes)
}

fn in_flight(repo: &Path, dir: &Path, queue: Option<&Path>, now: f64) -> Result<Vec<Flight>, String> {
    let mut lanes = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for (where_, f) in marker_flights(dir, now).unwrap_or_default() {
        seen.extend(f.pids.iter().copied());
        merge_flight(&mut lanes, where_, f);
    }
    for (where_, f) in process_flights(repo) {
        if f.pids.iter().any(|p| seen.contains(p)) {
            continue;
        }
        merge_flight(&mut lanes, where_, f);
    }
    let mut rows: Vec<Flight> = lanes.into_values().collect();
    if let Some(queue) = queue {
        let mut claimed = resident_flights(queue, now)?;
        // A checkout marker already reporting this lane carries richer phase and timing evidence.
        for row in &rows { claimed.remove(&row.lane); }
        rows.extend(claimed.into_values());
    }
    rows.sort_by(|a, b| b.age_s.unwrap_or(0.0).total_cmp(&a.age_s.unwrap_or(0.0)));
    Ok(rows)
}

pub fn wait_markers(land: &Held, now: f64) -> Result<Vec<Value>, String> {
    let where_ = hold(land).where_.clone()
        .ok_or("the measured checkout is not found, so no land marker is read")?;
    let dir = where_.land_runs.parent().unwrap_or(&where_.repo).join("inflight");
    let mut lanes = BTreeMap::new();
    for (where_, flight) in marker_flights(&dir, now).map_err(|e| format!("the land in-flight record did not read ({e})"))? {
        merge_flight(&mut lanes, where_, flight);
    }
    Ok(lanes.into_values().map(|f| serde_json::json!({"lane": f.lane, "state": f.state, "age_s": f.age_s})).collect())
}

fn minutes(x: Option<f64>) -> String {
    x.filter(|v| v.is_finite()).map_or_else(|| "?".into(), |v| format!("{:.1}", v / 60.0))
}

fn flight_summary(rows: &[Flight]) -> String {
    let mut states: BTreeMap<&str, usize> = BTreeMap::new();
    let order = ["driving", "train", "pre-gate", "queued", "running", "other", "unmarked"];
    for r in rows {
        let key = if order.contains(&r.state.as_str()) { r.state.as_str() } else { "other" };
        *states.entry(key).or_insert(0) += 1;
    }
    let mut parts = Vec::new();
    for k in order {
        if let Some(n) = states.get(k) {
            parts.push(format!("{n} {k}"));
        }
    }
    let dup: usize = rows.iter().map(|r| r.runs.saturating_sub(1)).sum();
    format!(
        "in flight {} land{}{}{}",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" },
        if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(", ")) },
        if dup == 0 { String::new() } else { format!(", {dup} duplicate run(s) of a lane") },
    )
}

fn clock_hm(at: f64) -> String {
    let secs = at.floor() as i64;
    let rest = secs.rem_euclid(86_400);
    format!("{:02}:{:02}Z", rest / 3600, rest % 3600 / 60)
}

fn driving_line(d: &Value, pids: &[u32]) -> String {
    let rung = if let Some(x) = fnum(d.get("rung_s")) {
        format!("rung RUNNING {} min", minutes(Some(x)))
    } else if d.get("phase").and_then(Value::as_str) == Some("push") {
        "rung not on a node yet".into()
    } else {
        format!("phase {}", d.get("phase").and_then(Value::as_str).unwrap_or("?"))
    };
    let lanes: Vec<&str> = d.get("lanes").and_then(Value::as_array).map(|xs| xs.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let jobs: Vec<&str> = d.get("jobs").and_then(Value::as_array).map(|xs| xs.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    format!(
        "      pid {} drives a train of {} lane(s) on {} since {}: {}{}; lanes {}",
        pids.first().copied().unwrap_or(0),
        lanes.len(),
        d.get("base").and_then(Value::as_str).unwrap_or("").chars().take(12).collect::<String>(),
        fnum(d.get("since")).map(clock_hm).unwrap_or_else(|| clock_hm(0.0)),
        rung,
        if jobs.is_empty() { String::new() } else { format!(" (jobs {})", jobs.join(", ")) },
        lanes.join(", "),
    )
}

fn inflight_lines(rows: &[Flight]) -> Vec<String> {
    let unmarked = rows.iter().any(|r| r.state == "unmarked");
    let mut out = vec![format!(
        "{} (one per lane; wait = not yet on a node, run = the rung's job RUNNING{})",
        flight_summary(rows),
        if unmarked { "; unmarked = started by an older release, its phase unsaid" } else { "" },
    )];
    for r in rows {
        out.push(format!(
            "  {:<34} {:<10} age {:>6} min  wait {:>6} min  run {:>6} min{}{}",
            r.lane.chars().take(34).collect::<String>(),
            r.state.chars().take(10).collect::<String>(),
            minutes(r.age_s),
            minutes(r.wait_s),
            minutes(r.run_s),
            if r.runs > 1 { format!("  x{} runs (pids {})", r.runs, r.pids.iter().map(u32::to_string).collect::<Vec<_>>().join(" ")) } else { String::new() },
            match r.first.as_deref() {
                Some(f) if !f.is_empty() => format!("  FIRST: {f}"),
                _ => String::new(),
            },
        ));
        if let Some(d) = &r.driving {
            out.push(driving_line(d, &r.pids));
        }
    }
    out
}

struct LandsRead<'a> {
    state: &'a LandsState,
    where_: &'a Option<super::Where>,
    why: Option<&'a str>,
    trunk_read: &'a TrunkRead,
    conf: &'a Conf,
    records: &'a Path,
    fleet_home: &'a Path,
    fab_home: &'a Path,
    meter: MeterProof<'a>,
}

struct RecoveryReading {
    status: &'static str,
    p50_min: Option<f64>,
    p90_min: Option<f64>,
    red_episodes: Option<usize>,
    completed_episodes: Option<usize>,
    open_episodes: Option<usize>,
    open_elapsed_min: Option<f64>,
    newly_red_lands: Option<usize>,
    judged_lands: Option<usize>,
    newly_red_share: Option<f64>,
    newly_red_pct: Option<f64>,
    source: Option<String>,
    why: Option<String>,
}

impl RecoveryReading {
    fn unknown(source: Option<&Path>, why: impl Into<String>) -> Self {
        Self {
            status: "unknown",
            p50_min: None,
            p90_min: None,
            red_episodes: None,
            completed_episodes: None,
            open_episodes: None,
            open_elapsed_min: None,
            newly_red_lands: None,
            judged_lands: None,
            newly_red_share: None,
            newly_red_pct: None,
            source: source.map(|p| p.display().to_string()),
            why: Some(why.into()),
        }
    }

    fn to_json(&self) -> Value {
        serde_json::json!({
            "status": self.status,
            "p50_min": self.p50_min,
            "p90_min": self.p90_min,
            "red_episodes": self.red_episodes,
            "completed_episodes": self.completed_episodes,
            "open_episodes": self.open_episodes,
            "open_elapsed_min": self.open_elapsed_min,
            "newly_red_lands": self.newly_red_lands,
            "judged_lands": self.judged_lands,
            "newly_red_share": self.newly_red_share,
            "newly_red_pct": self.newly_red_pct,
            "source": self.source,
            "why": self.why,
        })
    }
}

pub(crate) struct VerdictSample {
    pub(crate) at: f64,
    pub(crate) seq: usize,
    pub(crate) sha: String,
    pub(crate) colour: String,
    pub(crate) prov: String,
    pub(crate) modules: Option<u64>,
    pub(crate) red_c: u64,
    pub(crate) unread_c: u64,
    pub(crate) new_n: Option<u64>,
    pub(crate) why: Option<String>,
}

pub(crate) enum VerdictLedgerErr {
    Absent,
    Unreadable(String),
    Corrupt(String),
}

/// Shared bounded reader for the trunk keeper's appended verdict ledger (`trunk-keeper.verdicts.jsonl` beside
/// `trunk-keeper.json`), used by both `recovery_from_verdicts` and `watch::Land::seed_verdicts`.
pub(crate) fn read_verdict_samples(
    keeper_record: &Path,
    tail_bytes: u64,
    now: f64,
) -> Result<(PathBuf, Vec<VerdictSample>), (PathBuf, VerdictLedgerErr)> {
    let path = keeper_record.with_file_name("trunk-keeper.verdicts.jsonl");
    let (buf, truncated) = match fleetd_infra::fs::read_no_follow(&path, tail_bytes, true) {
        Ok(got) => got,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err((path, VerdictLedgerErr::Absent)),
        Err(e) => return Err((path, VerdictLedgerErr::Unreadable(e.to_string()))),
    };
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        if let Some(nl) = text.find('\n') {
            text.drain(..=nl);
        } else {
            text.clear();
        }
    }
    let mut parsed: Vec<VerdictSample> = Vec::new();
    for (seq, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: Value = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) if v.is_object() => v,
            Ok(_) => return Err((path, VerdictLedgerErr::Corrupt("non-object row".into()))),
            Err(e) => return Err((path, VerdictLedgerErr::Corrupt(e.to_string()))),
        };
        match row.get("current").and_then(Value::as_bool) {
            Some(false) => continue,
            Some(true) => {}
            None => return Err((path, VerdictLedgerErr::Corrupt("missing current flag".into()))),
        }
        let at_val = row.get("published_at").or_else(|| row.get("at"));
        let Some(at) = at_val.filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0) else {
            return Err((path, VerdictLedgerErr::Corrupt("invalid publication time".into())));
        };
        let Some(sha) = row.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err((path, VerdictLedgerErr::Corrupt("missing sha".into())));
        };
        let Some(colour) = row.get("verdict").and_then(Value::as_str) else {
            return Err((path, VerdictLedgerErr::Corrupt("missing verdict".into())));
        };
        let Some((red_c, unread_c)) = crate::land::lander::redcap::ledger_charge(&row, colour) else {
            return Err((path, VerdictLedgerErr::Corrupt("unreadable verdict counts".into())));
        };
        if at > now {
            continue;
        }
        let prov = row.get("provenance").and_then(Value::as_str).unwrap_or("").to_string();
        let modules = row.get("modules").and_then(Value::as_u64);
        let new_n = row.get("new").and_then(Value::as_u64);
        let why = row.get("why").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        parsed.push(VerdictSample { at, seq, sha: sha.to_string(), colour: colour.to_string(), prov, modules, red_c, unread_c, new_n, why });
    }
    parsed.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.seq.cmp(&b.seq)));
    Ok((path, parsed))
}

/// Gate 5 recovery p50/p90 and newly red-causing lands share from the trunk keeper's appended verdict ledger
/// (`trunk-keeper.verdicts.jsonl` beside `trunk-keeper.json`). Fails closed as `unknown` when the ledger is
/// absent, unreadable, corrupt, empty, or carries no whole-suite verdicts inside `[start, now]`.
fn recovery_from_verdicts(where_: &Option<super::Where>, tail_bytes: u64, start: f64, now: f64) -> RecoveryReading {
    let Some(w) = where_.as_ref() else {
        return RecoveryReading::unknown(None, "the measured checkout is not found yet");
    };
    let (path, parsed) = match read_verdict_samples(&w.keeper_record, tail_bytes, now) {
        Ok(got) => got,
        Err((path, VerdictLedgerErr::Absent)) => {
            return RecoveryReading::unknown(Some(&path), format!("keeper verdict ledger absent ({})", path.display()));
        }
        Err((path, VerdictLedgerErr::Unreadable(e))) => {
            return RecoveryReading::unknown(Some(&path), format!("keeper verdict ledger unreadable ({e})"));
        }
        Err((path, VerdictLedgerErr::Corrupt(why))) => {
            return RecoveryReading::unknown(Some(&path), format!("keeper verdict ledger corrupt ({why})"));
        }
    };
    if parsed.is_empty() {
        return RecoveryReading::unknown(Some(&path), "no current keeper verdict in ledger");
    }

    let mut open_ep_start: Option<f64> = None;
    let mut seen_green = false;
    let mut completed_min: Vec<f64> = Vec::new();
    let mut judged_shas: BTreeSet<String> = BTreeSet::new();
    let mut newly_red_shas: BTreeSet<String> = BTreeSet::new();
    for s in parsed {
        let is_red = s.red_c > 0;
        let is_whole_green = s.colour == "GREEN" && s.red_c == 0 && s.unread_c == 0 && s.prov != "incremental";
        let is_whole_verdict = is_whole_green || (s.colour == "RED" && s.prov != "incremental");
        if s.at >= start && (is_whole_verdict || is_red) {
            judged_shas.insert(s.sha.clone());
        }
        if is_red {
            let newly_red = match s.new_n {
                Some(n) => n > 0,
                None => seen_green && open_ep_start.is_none(),
            };
            if s.at >= start && newly_red {
                newly_red_shas.insert(s.sha);
            }
            if open_ep_start.is_none() {
                open_ep_start = Some(s.at);
            }
        } else if is_whole_green {
            seen_green = true;
            if let Some(ep_start) = open_ep_start.take() {
                if s.at >= start {
                    completed_min.push((s.at - ep_start).max(0.0) / 60.0);
                }
            }
        }
    }

    let open_elapsed_min = open_ep_start.map(|ep_start| (now - ep_start).max(0.0) / 60.0);
    let open_episodes = usize::from(open_elapsed_min.is_some());
    let completed_episodes = completed_min.len();
    let red_episodes = completed_episodes + open_episodes;
    if judged_shas.is_empty() && red_episodes == 0 {
        return RecoveryReading::unknown(Some(&path), "no whole-suite keeper verdict in window");
    }
    let judged_lands = judged_shas.len();
    let newly_red_lands = newly_red_shas.len();
    let (newly_red_share, newly_red_pct) = if judged_lands > 0 {
        let share = newly_red_lands as f64 / judged_lands as f64;
        (Some(share), Some(share * 100.0))
    } else {
        (None, None)
    };
    RecoveryReading {
        status: "ok",
        p50_min: pct(&completed_min, 0.5),
        p90_min: pct(&completed_min, 0.9),
        red_episodes: Some(red_episodes),
        completed_episodes: Some(completed_episodes),
        open_episodes: Some(open_episodes),
        open_elapsed_min,
        newly_red_lands: Some(newly_red_lands),
        judged_lands: Some(judged_lands),
        newly_red_share,
        newly_red_pct,
        source: Some(path.display().to_string()),
        why: None,
    }
}

fn recovery_line(r: &RecoveryReading) -> String {
    if r.status != "ok" {
        return format!(
            "  recovery p50 UNKNOWN min, p90 UNKNOWN min; newly red-causing lands UNKNOWN ({})",
            r.why.as_deref().unwrap_or("unreadable"),
        );
    }
    let rec_part = if r.red_episodes == Some(0) {
        "recovery p50 n/a, p90 n/a (0 red episodes)".to_string()
    } else {
        let p50 = r.p50_min.map_or_else(|| "n/a".into(), |v| format!("{v:.1} min"));
        let p90 = r.p90_min.map_or_else(|| "n/a".into(), |v| format!("{v:.1} min"));
        let open = r.open_elapsed_min.map_or_else(String::new, |m| format!(", 1 open {m:.1} min"));
        format!("recovery p50 {p50}, p90 {p90} ({} completed red episode(s){open})", r.completed_episodes.unwrap_or(0))
    };
    let share_part = match (r.newly_red_pct, r.newly_red_lands, r.judged_lands) {
        (Some(pct_v), Some(nr), Some(jl)) => format!("newly red-causing lands {pct_v:.1}% ({nr}/{jl} judged lands)"),
        _ => "newly red-causing lands UNKNOWN (no judged lands in window)".to_string(),
    };
    format!("  {rec_part}; {share_part}")
}

fn query_lands(read: LandsRead<'_>, args: &[String], now: f64) -> Vec<String> {
    let LandsRead { state, where_, why, trunk_read, conf, records, fleet_home, fab_home, meter } = read;
    if asks_help(args) {
        return vec!["usage: fleet q lands [--hours H] [--lane L] [--json] | --project P [--hours H] | --all [--hours H]".into()];
    }
    let hours = flag_f64(args, "--hours", 24.0).max(0.0);
    let start = now - hours * 3600.0;
    let read_why = unread(why, trunk_read, where_);
    let rows: Vec<&LandRow> = state.lands.iter().filter(|r| r.at >= start).collect();
    let recovery = recovery_from_verdicts(where_, conf.phases_run_tail_bytes, start, now);
    if args.iter().any(|a| a == "--json") {
        // The JSON is a projection of the same words the text path serves: `--lane L` scopes it, as it scopes the body
        // below. Without this, `fleet q lands --lane L --json` reported the whole window's lands and percentiles.
        let lane = args.iter().position(|a| a == "--lane").and_then(|i| args.get(i + 1));
        let scoped: Vec<&LandRow> = rows.iter().copied().filter(|r| lane.is_none_or(|l| r.lane.as_deref() == Some(l))).collect();
        let call_minutes: Vec<f64> = scoped.iter().filter_map(|r| r.call_s).map(|v| v / 60.0).collect();
        let commit_minutes: Vec<f64> = scoped.iter().filter_map(|r| r.latency_s).map(|v| v / 60.0).collect();
        let doc = serde_json::json!({
            "hours": hours,
            "lands": if read_why.is_some() { Value::Null } else { serde_json::json!(scoped.len()) },
            "unread_why": read_why,
            "land_call_to_main": {
                "p50_min": if read_why.is_some() { None } else { pct(&call_minutes, 0.5) },
                "p90_min": if read_why.is_some() { None } else { pct(&call_minutes, 0.9) },
                "samples": if read_why.is_some() { 0 } else { call_minutes.len() },
            },
            "commit_to_main": {
                "p50_min": if read_why.is_some() { None } else { pct(&commit_minutes, 0.5) },
                "p90_min": if read_why.is_some() { None } else { pct(&commit_minutes, 0.9) },
                "samples": if read_why.is_some() { 0 } else { commit_minutes.len() },
            },
            "recovery": recovery.to_json(),
        });
        return vec![doc.to_string()];
    }
    let (mut out, _n, _calls) = head_lines(state, args, now, conf, read_why.as_deref());
    out.push(recovery_line(&recovery));

    if let Some(w) = where_ {
        let driver = followed_runs_path(&w.repo, fleet_home, fab_home);
        match read_all_runs(&w.land_runs, conf.phases_run_tail_bytes, driver.as_deref()) {
            Ok((runs, truncated)) => {
                out.extend(phases_lines(&rows.iter().copied().cloned().collect::<Vec<_>>(), &runs, truncated, meter, conf.phases_top_modules));
                out.push(fleetd_bones::land_passes::call_phases_line(&fleetd_bones::land_passes::call_phases(&runs, start, None)));
            }
            Err(why) => {
                out.push(format!("  phases over {} lands: UNKNOWN ({why})", rows.len()));
            }
        }
        let inflight_dir = w.land_runs.parent().unwrap_or(&w.repo).join("inflight");
        match in_flight(&w.repo, &inflight_dir, driver.as_deref().and_then(Path::parent), now) {
            Ok(rows) => out.extend(inflight_lines(&rows)),
            Err(why) => out.push(format!("in flight: UNKNOWN (resident gate claims: {why})")),
        }
    } else {
        out.push(format!("  phases over {} lands: UNKNOWN (the measured checkout is not found yet)", rows.len()));
        out.push("in flight: UNKNOWN (the measured checkout is not found yet)".into());
    }

    let lane = args.iter().position(|a| a == "--lane").and_then(|i| args.get(i + 1));
    let body: Vec<&LandRow> = rows.iter().copied().filter(|r| lane.is_none_or(|l| r.lane.as_deref() == Some(l))).collect();
    let known = session_models(records);
    out.extend(rows_lines(&body[body.len().saturating_sub(40)..], &known));
    out
}

/// Mount the q projection. It subscribes only to release flips: the reflog and run-record events are already folded by
/// the source jobs into the same `Land` this reads, so the q path never opens a second cursor on either record.
pub fn mount_projection(bones: &Bones, land: &Held, conf: &Conf, records: &Path, fleet_home: &Path, fab_home: &Path) -> Result<(), String> {
    bones.project(
        "lands",
        4,
        Mount {
            inputs: vec![Input::Event("release.flipped".into())],
            due_in: None,
            at_start: false,
            doc: "lands on main: land-call-to-main and commit-to-main medians, build phases, in-flight rows; --project P|--all reads another project's lands from fab job records".into(),
            body: Box::new(LandsProjection {
                land: std::sync::Arc::clone(land),
                conf: conf.clone(),
                records: records.to_path_buf(),
                fleet_home: fleet_home.to_path_buf(),
                fab_home: fab_home.to_path_buf(),
            }),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("lands-test-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(&self.0)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The register's records are keyed by the one seat-name rule: `..json` (seat `.`) names no seat and is skipped;
    /// a real name with a leading dot or dash is read.
    #[test]
    fn session_models_skips_a_record_that_names_no_seat() {
        let s = Scratch::new();
        for (seat, sid) in [(".", "s-dot"), (".hidden-ok", "s-hidden"), ("-x", "s-dash")] {
            fs::write(s.0.join(format!("{seat}.json")), serde_json::json!({"seat": seat, "session": sid, "model": "opus"}).to_string()).unwrap();
        }
        let got = session_models(&s.0);
        assert!(!got.contains_key("s-dot"), "{got:?}");
        assert_eq!(got.get("s-hidden").map(String::as_str), Some("opus"), "{got:?}");
        assert_eq!(got.get("s-dash").map(String::as_str), Some("opus"), "{got:?}");
    }

    #[test]
    fn chained_moves_partition_the_span_by_their_own_tip() {
        let scratch = Scratch::new();
        scratch.git(&["init", "-q"]);
        scratch.git(&["config", "user.name", "Test"]);
        scratch.git(&["config", "user.email", "test@example.com"]);
        fs::write(scratch.0.join("f"), "0").unwrap();
        scratch.git(&["add", "f"]);
        scratch.git(&["commit", "-q", "-m", "base"]);
        let base = scratch.git(&["rev-parse", "HEAD"]);
        fs::write(scratch.0.join("f"), "1").unwrap();
        scratch.git(&["add", "f"]);
        scratch.git(&["commit", "-q", "-m", "merge into lane/test: one\n\nFleet-Session: sess-a\nFleet-Model: devin/swe-2-1-medium"]);
        let one = scratch.git(&["rev-parse", "HEAD"]);
        fs::write(scratch.0.join("f"), "2").unwrap();
        scratch.git(&["add", "f"]);
        scratch.git(&["commit", "-q", "-m", "lane/test: two"]);
        let two = scratch.git(&["rev-parse", "HEAD"]);

        let got = moves_commits(&scratch.0, &[(base.clone(), one.clone()), (one.clone(), two.clone())], 10);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].commits.iter().map(|c| c.sha.as_str()).collect::<Vec<_>>(), vec![one.as_str()]);
        assert_eq!(got[1].commits.iter().map(|c| c.sha.as_str()).collect::<Vec<_>>(), vec![two.as_str()]);
        assert!(got[0].forward && got[1].forward);
        assert_eq!(got[0].lane.as_deref(), Some("lane/test"));
        assert_eq!(got[0].commits[0].session.as_deref(), Some("sess-a"));
        assert_eq!(got[0].commits[0].model.as_deref(), Some("devin/swe-2-1-medium"));
        assert!(got[1].commits[0].sessions.is_empty());
    }

    #[test]
    fn invalid_nonempty_trailer_evidence_is_unknown_not_discarded() {
        let (session, sessions) = known_committed("good,not a session", valid_session);
        assert_eq!(session, None);
        assert_eq!(sessions, vec!["good", "UNKNOWN"]);
    }

    #[test]
    fn project_flag_reads_that_project_not_the_measured_trunk() {
        let scratch = Scratch::new();
        let global = scratch.0.join("_global");
        fs::create_dir_all(&global).unwrap();
        fs::write(global.join("registry.json"), serde_json::json!({"version": 1, "projects": {"other": {"kind": "git", "path": "/nonexistent/other"}}}).to_string()).unwrap();
        let body = LandsProjection {
            land: std::sync::Arc::new(std::sync::Mutex::new(super::super::Land::default())),
            conf: Conf::read(&|_| None),
            records: scratch.0.join("seats"),
            fleet_home: scratch.0.clone(),
            fab_home: scratch.0.join("fab"),
        };
        let words = |w: &[&str]| w.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let got = body.answer(&words(&["--project", "fleet"])).expect("lands is a projection");
        assert_eq!(got, Ok(vec!["lands over 24h for fleet: UNKNOWN (no registered git checkout)".to_string()]));
        let hours = body.answer(&words(&["--project", "fleet", "--hours", "2"])).expect("lands is a projection").unwrap();
        assert_eq!(hours, vec!["lands over 2h for fleet: UNKNOWN (no registered git checkout)".to_string()]);
        let trunk = body.answer(&words(&[])).expect("lands is a projection").unwrap();
        assert!(trunk[0].starts_with("lands over 24h: "), "no flag still reads the measured trunk: {trunk:?}");
        fs::remove_file(global.join("registry.json")).unwrap();
        let refused = body.answer(&words(&["--project", "fleet"])).expect("lands is a projection");
        assert_eq!(refused, Err(format!("lands --project: the project registry did not read ({}: not there)", global.join("registry.json").display())));
    }

    #[test]
    fn lands_counts_live_resident_gate_lanes_only_for_the_followed_project() {
        let s = Scratch::new();
        let repo = s.0.join("repo");
        let queue = s.0.join("queue");
        let local = s.0.join("local");
        let pid = std::process::id();
        let live = queue.join("inflight").join(pid.to_string());
        let stale = queue.join("inflight").join(u32::MAX.to_string());
        for dir in [&live, &stale, &queue.join("tickets"), &queue.join("results"), &s.0.join("_global"), &local.join("inflight")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(s.0.join("_global/settings.json"), serde_json::json!({
            "release.follow.repo": repo, "release.follow.land_runs": queue.join("land_runs.jsonl")
        }).to_string()).unwrap();
        for (id, lane) in [("a", "a"), ("b", "b"), ("c", "c"), ("retry", "b"), ("dead", "dead"), ("done", "done"), ("waiting", "waiting")] {
            fs::write(queue.join("tickets").join(id), format!("tip {}\nlane lane/{lane}\n", "a".repeat(40))).unwrap();
        }
        for claim in ["train.a", "pregate.a", "train.b", "pregate.retry", "pregate.c", "train.done", "train.missing", "other.waiting"] {
            fs::write(live.join(claim), "").unwrap();
        }
        fs::write(stale.join("train.dead"), "").unwrap();
        fs::write(queue.join("results/done"), "pushed").unwrap();
        let query = |project: &Path| {
            let land = super::super::Land {
                where_: Some(super::super::Where {
                    repo: project.to_owned(), land_runs: local.join("land_runs.jsonl"), trunk_ref: String::new(),
                    reflog: local.join("log"), keeper_record: local.join("keeper"),
                }),
                ..Default::default()
            };
            let body = LandsProjection {
                land: std::sync::Arc::new(std::sync::Mutex::new(land)), conf: Conf::read(&|_| None),
                records: s.0.join("seats"), fleet_home: s.0.clone(), fab_home: s.0.join("fab"),
            };
            body.answer(&[]).unwrap().unwrap().into_iter().skip_while(|l| !l.starts_with("in flight")).collect::<Vec<_>>()
        };
        let got = query(&repo);
        assert!(got[0].starts_with("in flight 3 lands (2 train, 1 pre-gate)"), "{got:?}");
        for (lane, phase) in [("lane/a", "train"), ("lane/b", "train"), ("lane/c", "pre-gate")] {
            let row = got.iter().find(|l| l.trim_start().starts_with(lane)).expect("claimed lane");
            assert_eq!(row.split_whitespace().collect::<Vec<_>>(), [lane, phase, "age", "?", "min", "wait", "?", "min", "run", "?", "min"]);
        }
        assert!(query(&s.0.join("elsewhere"))[0].starts_with("in flight 0 lands"));
        for lane in ["a", "extra"] {
            fs::write(local.join(format!("inflight/{lane}.json")), serde_json::json!({
                "where": format!("/wt/{lane}"), "lane": format!("lane/{lane}"), "pid": pid, "phase": "push", "first": "kept"
            }).to_string()).unwrap();
        }
        let both = query(&repo);
        assert!(both[0].starts_with("in flight 4 lands"), "{both:?}");
        assert_eq!(both.iter().filter(|l| l.ends_with("FIRST: kept")).count(), 2);
    }

    /// fleet q lands printed '?' for age on every resident train: resident_flights set age_s None on purpose. The
    /// train_start (or train_end/push) stamp IS the train's clock, so a train hold under that stage prints its age
    /// (now - since_ns); a pre-gate hold, an earlier stage or no stamp still prints '?' and wait/run stay '?'.
    #[test]
    fn resident_flights_a_train_hold_prints_its_age_from_the_train_start_stamp_and_no_stamp_prints_unknown() {
        let s = Scratch::new();
        let queue = s.0.join("queue");
        let live = queue.join("inflight").join(std::process::id().to_string());
        for dir in [&live, &queue.join("tickets"), &queue.join("stamps")] {
            fs::create_dir_all(dir).unwrap();
        }
        let tip = "a".repeat(40);
        for (id, lane) in [("t1", "t1"), ("t2", "t2"), ("t3", "t3"), ("p1", "p1")] {
            fs::write(queue.join("tickets").join(id), format!("tip {tip}\nlane lane/{lane}\n")).unwrap();
        }
        for claim in ["train.t1", "train.t2", "train.t3", "pregate.p1"] {
            fs::write(live.join(claim), "").unwrap();
        }
        let t = 1_797_773_300.0_f64;
        fs::write(queue.join("stamps/t1"), format!("queued {}\ntrain_start {t:.3}\n", t - 60.0)).unwrap();
        fs::write(queue.join("stamps/t2"), format!("train_start {t:.3}\ntrain_end {:.3} job_x\n", t + 10.0)).unwrap();
        fs::write(queue.join("stamps/t3"), format!("pregate_start {t:.3}\n")).unwrap();
        fs::write(queue.join("stamps/p1"), format!("train_start {t:.3}\n")).unwrap();
        let now = t + 600.0;
        let got = resident_flights(&queue, now).unwrap();
        let f = |lane: &str| got.get(&format!("lane/{lane}")).unwrap_or_else(|| panic!("no hold for {lane}"));
        let secs = |x: Option<f64>| x.map(|v| v.round() as i64);
        assert_eq!((f("t1").state.as_str(), secs(f("t1").age_s), f("t1").wait_s, f("t1").run_s), ("train", Some(600), None, None));
        assert_eq!((f("t2").state.as_str(), secs(f("t2").age_s)), ("train", Some(590)), "the push stage's stamp is the train's clock too");
        assert_eq!((f("t3").state.as_str(), f("t3").age_s), ("train", None), "a pre-gate stage is not the train's clock");
        assert_eq!((f("p1").state.as_str(), f("p1").age_s), ("pre-gate", None), "a pre-gate hold keeps its unknown age");
        // Through the row printer: t1 reads a real age in minutes, t3 and p1 still read '?'.
        let lines = inflight_lines(&got.into_values().collect::<Vec<_>>());
        let row = |lane: &str| lines.iter().find(|l| l.trim_start().starts_with(lane)).unwrap_or_else(|| panic!("no row {lane}")).clone();
        assert!(row("lane/t1").contains("age   10.0 min  wait      ? min  run      ? min"), "{}", row("lane/t1"));
        assert!(row("lane/t3").contains("age      ? min"), "{}", row("lane/t3"));
        assert!(row("lane/p1").contains("age      ? min"), "{}", row("lane/p1"));
    }

    #[test]
    fn is_rung_job_recognizes_prior_and_current_gate_shapes() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert!(is_rung_job(&s(&["cargo", "test"]), Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")));
        assert!(is_rung_job(&s(&["bash", "-c", "echo PUSH-START m 0"]), None));
        assert!(is_rung_job(
            &s(&["bash", "-c", "exec bash scripts/land-gate --base \"$1\"", "land-gate", "abc"]),
            None
        ));
        assert!(is_rung_job(
            &s(&["bash", "-c", "LAND_GATE_ONLY=$2 exec bash scripts/land-gate --base \"$1\"", "land-preflight", "abc"]),
            None
        ));
        assert!(!is_rung_job(&s(&["bash", "-lc", "cd rust && cargo test -p fleetd-gates"]), None));
    }

    #[test]
    fn land_phases_computes_all_meter_and_run_phases_from_proof_jobs() {
        let tip = "a".repeat(40);
        let commit_sha = "b".repeat(40);
        let land = LandRow {
            at: 2000.0,
            landed_at: 2000.0,
            old: Some("0".repeat(40)),
            new: tip.clone(),
            kind: "push".into(),
            ref_name: Some("refs/remotes/origin/main".into()),
            forward: Some(true),
            n: 1,
            first_at: Some(1000.0),
            latency_s: Some(1000.0),
            call_at: Some(1600.0),
            call_s: Some(400.0),
            lane: Some("lane/demo".into()),
            session: None,
            sessions: Vec::new(),
            model: None,
            models: Vec::new(),
            commits: vec![LandCommit {
                sha: commit_sha.clone(),
                author_at: Some(1000.0),
                session: None,
                sessions: Vec::new(),
                model: None,
                models: Vec::new(),
            }],
        };
        let runs = vec![
            serde_json::json!({"kind": "land", "outcome": "refused:red", "lane": "lane/demo", "ts": 1540.0, "wall_s": 60.0}),
            serde_json::json!({
                "kind": "land", "outcome": "landed", "lane": "lane/demo", "pushed": tip, "head": tip,
                "ts": 1600.0, "wall_s": 400.0,
                "phases": {"train": 210.0, "push": 60.0, "requalify": 30.0},
                "rung": ["PUSH-END 0 12 tests.test_alpha"]
            }),
        ];
        // BUILD is [1000.0, 1540.0] = 540 s (9.0 min). Two overlapping own-test jobs inside BUILD cover [1100, 1280] = 180 s (3.0 min).
        // Rest of BUILD = 540 - 180 = 360 s (6.0 min).
        // Own-tests submit-to-finish sum = (1220-1100) + (1280-1160) = 120 + 120 = 240 s (4.0 min).
        // Rung pair: job1 queued [1600, 1660], run [1660, 1780]; job2 queued [1600, 1690], run [1690, 1810].
        // Union(run) = [1660, 1810] = 150 s (2.5 min); Union(queued+run)-Union(run) = [1600, 1660] = 60 s (1.0 min).
        // push_wall = 210 + 60 + 30 = 300 s -> push_hook = 300 - (60 + 150) = 90 s (1.5 min).
        // rung_cpu = 40.0 + 25.0 = 65.0 s.
        let jobs = Ok(vec![
            ProofJob {
                job_id: "j_own1".into(), tip: Some(commit_sha.clone()), serves_head: None, rung: false,
                created: Some(1100.0), started: Some(1105.0), finished: Some(1220.0), observed_finish: false, cpu_s: Some(10.0),
            },
            ProofJob {
                job_id: "j_own2".into(), tip: Some(commit_sha), serves_head: None, rung: false,
                created: Some(1160.0), started: Some(1165.0), finished: Some(1280.0), observed_finish: false, cpu_s: Some(10.0),
            },
            ProofJob {
                job_id: "j_rung1".into(), tip: None, serves_head: Some(tip.clone()), rung: true,
                created: Some(1600.0), started: Some(1660.0), finished: Some(1780.0), observed_finish: false, cpu_s: Some(40.0),
            },
            ProofJob {
                job_id: "j_rung2".into(), tip: None, serves_head: Some(tip), rung: true,
                created: Some(1600.0), started: Some(1690.0), finished: Some(1810.0), observed_finish: false, cpu_s: Some(25.0),
            },
        ]);
        let line = summarize_phases(land_phases(&[land], &runs, false, MeterProof::Published(&jobs)), 5).join("\n");
        assert!(!line.contains("the land meter is not mounted"), "{line}");
        assert!(line.contains("build 9.0/9.0 min"), "{line}");
        assert!(line.contains("fab-job-time-inside-build 3.0/3.0 min"), "{line}");
        assert!(line.contains("rest-of-build 6.0/6.0 min"), "{line}");
        assert!(line.contains("own-tests 4.0/4.0 min"), "{line}");
        assert!(line.contains("refusals 1.0/1.0 min"), "{line}");
        assert!(line.contains("node-wait 1.0/1.0 min"), "{line}");
        assert!(line.contains("rung-run 2.5/2.5 min"), "{line}");
        assert!(line.contains("lost-races 0.5/0.5 min"), "{line}");
        assert!(line.contains("push-hook 1.5/1.5 min"), "{line}");
        assert!(line.contains("rung-cpu 65/65 s per land (1/1)"), "{line}");
        assert!(line.contains("top rung modules by selection: tests.test_alpha×1"), "{line}");
    }

    #[test]
    fn land_phases_distinguishes_missing_producer_evidence_from_unmounted_meter() {
        let tip = "c".repeat(40);
        let land = LandRow {
            at: 2000.0,
            landed_at: 2000.0,
            old: Some("0".repeat(40)),
            new: tip.clone(),
            kind: "fetch".into(),
            ref_name: Some("refs/remotes/origin/main".into()),
            forward: Some(true),
            n: 1,
            first_at: Some(1000.0),
            latency_s: Some(1000.0),
            call_at: None,
            call_s: None,
            lane: Some("lane/current".into()),
            session: None,
            sessions: Vec::new(),
            model: None,
            models: Vec::new(),
            commits: vec![LandCommit {
                sha: tip.clone(),
                author_at: Some(1000.0),
                session: None,
                sessions: Vec::new(),
                model: None,
                models: Vec::new(),
            }],
        };
        let runs = vec![serde_json::json!({
            "kind": "land", "outcome": "landed", "lane": "lane/current", "pushed": tip, "head": tip,
            "ts": 1600.0, "current_driver": true
        })];
        let jobs = Ok(vec![
            ProofJob {
                job_id: "j_own".into(), tip: Some(tip.clone()), serves_head: None, rung: false,
                created: Some(1200.0), started: Some(1205.0), finished: Some(1320.0), observed_finish: false, cpu_s: None,
            },
            ProofJob {
                job_id: "j_gate".into(), tip: Some(tip), serves_head: None, rung: true,
                created: Some(1610.0), started: Some(1640.0), finished: Some(1820.0), observed_finish: false, cpu_s: None,
            },
        ]);
        let line = summarize_phases(land_phases(std::slice::from_ref(&land), &runs, false, MeterProof::Published(&jobs)), 5).join("\n");
        assert!(!line.contains("the land meter is not mounted"), "{line}");
        assert!(line.contains("build 10.0/10.0 min"), "{line}");
        assert!(line.contains("fab-job-time-inside-build 2.0/2.0 min"), "{line}");
        assert!(line.contains("rest-of-build 8.0/8.0 min"), "{line}");
        assert!(line.contains("own-tests 2.0/2.0 min"), "{line}");
        assert!(line.contains("node-wait 0.5/0.5 min"), "{line}");
        assert!(line.contains("rung-run 3.0/3.0 min"), "{line}");
        assert!(line.contains("rung-cpu UNKNOWN (no rung job carried a CPU reading)"), "{line}");
        assert!(line.contains("refusals UNKNOWN (the land run record carries no refused-run wall_s)"), "{line}");
        assert!(line.contains("lost-races UNKNOWN (the land run record carries no phases wall split)"), "{line}");
        assert!(line.contains("push-hook UNKNOWN (the land run record carries no phases wall split)"), "{line}");

        // Unmounted meter must NOT bleed "the land meter is not mounted" into run-record phases (build/refusals/lost-races).
        let unmounted = summarize_phases(land_phases(std::slice::from_ref(&land), &[], false, MeterProof::NotMounted), 5).join("\n");
        assert!(unmounted.contains("build UNKNOWN (the lane's first land call is UNKNOWN or outside the run tail)"), "{unmounted}");
        assert!(unmounted.contains("refusals UNKNOWN (no matching land run record in the window)"), "{unmounted}");
        assert!(unmounted.contains("lost-races UNKNOWN (no matching land run record in the window)"), "{unmounted}");
        assert!(unmounted.contains("own-tests UNKNOWN (the land meter is not mounted)"), "{unmounted}");
        assert!(unmounted.contains("rung-cpu UNKNOWN (the land meter is not mounted)"), "{unmounted}");

        // Pending meter (mounted, before first pass finishes) reports pending rather than not mounted.
        let pending = summarize_phases(land_phases(&[land], &[], false, MeterProof::Pending), 5).join("\n");
        assert!(pending.contains("own-tests UNKNOWN (the land meter has not completed a pass yet)"), "{pending}");
        assert!(!pending.contains("the land meter is not mounted"), "{pending}");
    }

    #[test]
    fn prior_aaa8f18df546_named_land_marker_prints_first_on_q_lands_row() {
        let dir = std::env::temp_dir().join(format!("fleet-inflight-first-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let started_tick = pid_start(pid).expect("current pid stat");
        let now = 1_797_300_000.0;
        let first_val = "priority (land.run.train_priority lane/p@2026-12-05T19:40Z)";
        fs::write(
            dir.join("named.json"),
            serde_json::to_vec(&serde_json::json!({
                "pid": pid,
                "pid_start": started_tick,
                "where": "/tmp/wt-named",
                "lane": "lane/p",
                "phase": "train",
                "started": now - 60.0,
                "ran_s": 0.0,
                "first": first_val
            })).unwrap(),
        ).unwrap();
        fs::write(
            dir.join("plain.json"),
            serde_json::to_vec(&serde_json::json!({
                "pid": pid,
                "pid_start": started_tick,
                "where": "/tmp/wt-plain",
                "lane": "lane/q",
                "phase": "train",
                "started": now - 30.0,
                "ran_s": 0.0
            })).unwrap(),
        ).unwrap();
        let flights = marker_flights(&dir, now).expect("marker_flights reads");
        let mut lanes = BTreeMap::new();
        for (w, f) in flights {
            merge_flight(&mut lanes, w, f);
        }
        let mut rows: Vec<Flight> = lanes.into_values().collect();
        rows.sort_by(|a, b| a.lane.cmp(&b.lane));
        let rendered = inflight_lines(&rows);
        assert!(rendered[1].ends_with(&format!("  FIRST: {first_val}")), "named land must show FIRST: {rendered:?}");
        assert!(!rendered[2].contains("FIRST"), "plain land must not show FIRST: {rendered:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Gate-2 fleetd-body read rate: `fleet q lands`' run-record reads are stat-keyed — the second
    /// `read_all_runs` on an unchanged record moves ~0 rchar bytes (was the whole tail window every
    /// call), and an append re-reads only the bounded window, never the record's head.
    #[test]
    fn read_all_runs_holds_by_stamp_and_reads_only_the_window_on_growth() {
        fn rchar() -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar line")
        }
        let scratch = Scratch::new();
        let land_runs = scratch.0.join("land_runs.jsonl");
        // ~300 KiB of landed rows: over any small-file threshold, under the 8 MiB phases window.
        let mut body = String::new();
        for i in 0..4000 {
            body.push_str(&serde_json::json!({"kind": "land", "outcome": "landed", "lane": "lane/t", "ts": 1_700_000_000.0 + i as f64, "tip": format!("{:040x}", i)}).to_string());
            body.push('\n');
        }
        fs::write(&land_runs, &body).unwrap();
        // Shift the test clock past the filecache 2 s racy window so both stamps settle deterministically without sleeping.
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        let driver = || followed_runs_path(&scratch.0.join("repo"), &scratch.0, &scratch.0.join("fab"));
        // A 256 KiB window over the ~460 KiB record: the append's re-read is the window, not the file.
        let window = 256u64 << 10;
        let first = read_all_runs(&land_runs, window, driver().as_deref());
        assert!(first.is_ok(), "{first:?}");
        let before = rchar();
        let second = read_all_runs(&land_runs, window, driver().as_deref());
        assert!(second.is_ok(), "{second:?}");
        let held = rchar() - before;
        assert!(held < 64 << 10, "an unchanged record's second read moved {held} rchar bytes");

        // One appended row moves the stamp: the next read pays the bounded window once, never the head.
        let mut grown = body;
        grown.push_str(&serde_json::json!({"kind": "land", "outcome": "landed", "lane": "lane/t", "ts": 1_700_100_000.0, "tip": format!("{:040x}", 99999)}).to_string());
        grown.push('\n');
        fs::write(&land_runs, &grown).unwrap();
        let before = rchar();
        let third = read_all_runs(&land_runs, window, driver().as_deref());
        assert!(third.is_ok(), "{third:?}");
        let paid = rchar() - before;
        assert!(paid < grown.len() as u64, "the append's read moved {paid} bytes for a {}-byte record", grown.len());
        assert!(paid <= window + (64 << 10), "the append's read stayed inside the {window}-byte window plus slack: {paid}");
    }
}
