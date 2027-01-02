
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fleetd_infra::time::UtcTimestamp;
use fleetd_seats::openrows;
use serde_json::Value;

const HEAD: &str = "Your open lanes, read from git just now:";
const DETAILED_LANES: usize = 6;
const MORE: &str = "More open lanes: ";
const NAMES_MAX: usize = 8;
/// A lane whose lease ended this long ago at most is still named, when it holds work that is not on main.
const ENDED_S: f64 = 3.0 * 86_400.0;
/// What all reads together may take; a lane past it is named as not read.
const BUDGET: Duration = Duration::from_secs(3);

struct Lane { branch: String, dir: PathBuf, live: bool, task: String, ends: f64 }

fn git(dir: &Path, args: &[&str], until: Instant) -> Result<String, String> {
    let left = until.saturating_duration_since(Instant::now()).min(Duration::from_millis(1500));
    if left.is_zero() { return Err("no time left".into()); }
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT).args(["-c", "core.fsmonitor=false", "-C"]).arg(dir).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null");
    match fleetd_infra::child::capped(&mut cmd, None, left, 4 << 20) {
        Ok(o) if o.ok() => Ok(o.out_text()),
        Ok(_) => Err("git did not answer".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// The folder of each branch that is checked out somewhere in `repo`.
fn folders(repo: &Path, until: Instant) -> Result<BTreeMap<String, PathBuf>, String> {
    let (mut out, mut dir) = (BTreeMap::new(), None);
    for line in git(repo, &["worktree", "list", "--porcelain"], until)?.lines() {
        if let Some(path) = line.strip_prefix("worktree ") { dir = Some(PathBuf::from(path)); }
        if let (Some(branch), Some(at)) = (line.strip_prefix("branch refs/heads/"), &dir) { out.insert(branch.to_owned(), at.clone()); }
    }
    Ok(out)
}

/// The lanes of `seat`: its live leases in the book, and those git still notes as its own.
fn held(global: &Path, seat: &str, now: f64, until: Instant) -> Result<Vec<Lane>, String> {
    let settings = fleetd_tasks::settings::Settings::load(global)?;
    let mut grants = fleetd_tasks::custody::Book::open(global, &settings).read()?;
    grants.now = now;
    let front = global.join("fleetd-front");
    let seats = fleetd_seats::record::SameSeats::new(global, &front);
    let (mut repos, mut live) = (BTreeSet::new(), BTreeMap::new());
    for (resource, grant) in grants.all_live() {
        let word = |k: &str| grant.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let (Some(lane), repo) = (resource.strip_prefix("worktree:").and_then(|r| r.split_once(':')).map(|(_, l)| l), word("repo")) else { continue };
        if repo.is_empty() { continue; }
        if seats.same(&word("holder"), seat) { live.insert((repo.clone(), format!("lane/{lane}")), word("task")); }
        repos.insert(repo);
    }
    let mut out = Vec::new();
    for repo in repos {
        let at = Path::new(&repo);
        let dirs = match folders(at, until) {
            Ok(dirs) => dirs,
            Err(why) if live.keys().any(|(r, _)| *r == repo) => return Err(why),
            Err(_) => continue,
        };
        // `git config` answers 1 when no branch bears the note.
        let notes = git(at, &["config", "--get-regexp", r"^branch\..*\.fablease(holder|ends)$"], until).unwrap_or_default();
        let (mut mine, mut ends) = (BTreeSet::new(), BTreeMap::new());
        for line in notes.lines() {
            let Some((key, value)) = line.split_once(' ') else { continue };
            let Some((branch, note)) = key.strip_prefix("branch.").and_then(|k| k.rsplit_once('.')) else { continue };
            if note == "fableaseends" {
                if let Some(end) = UtcTimestamp::parse_iso_utc(value.trim()) { ends.insert(branch.to_owned(), end.as_unix_f64()); }
            } else if seats.same(value.trim(), seat) { mine.insert(branch.to_owned()); }
        }
        for (branch, dir) in dirs {
            let task = live.get(&(repo.clone(), branch.clone())).cloned();
            let end = ends.get(&branch).copied().unwrap_or(0.0);
            if task.is_none() && !(mine.contains(&branch) && now - end < ENDED_S) { continue; }
            out.push(Lane { branch, dir, live: task.is_some(), task: task.unwrap_or_default(), ends: end });
        }
    }
    out.sort_by(|a, b| b.live.cmp(&a.live).then(b.ends.total_cmp(&a.ends)));
    Ok(out)
}

/// One lane's line; None for an ended one that holds nothing of its own.
fn line(lane: &Lane, until: Instant) -> Option<String> {
    let name = lane.branch.strip_prefix("lane/").unwrap_or(&lane.branch);
    let task = if lane.task.is_empty() { String::new() } else { format!(" ({})", lane.task) };
    let ended = if lane.live { "" } else { ", its lease has ended: claim it again" };
    let head = format!("- {name}{task} in {}{ended}: ", lane.dir.display());
    let status = match git(&lane.dir, &["status", "--porcelain"], until) {
        Ok(status) => status,
        Err(why) => return Some(format!("{head}its state did not read ({why}); look with git status")),
    };
    let files: Vec<&str> = status.lines().filter(|l| l.len() > 3).map(|l| &l[3..]).collect();
    let own = git(&lane.dir, &["log", "--format=%h %s", "-n", "50", "origin/main..HEAD"], until).unwrap_or_default();
    let own: Vec<&str> = own.lines().collect();
    if !lane.live && files.is_empty() && own.is_empty() { return None; }
    let changed = match files.len() {
        0 => "nothing unsaved".to_owned(),
        n => format!("{n} changed and not committed: {}{}", files[..n.min(NAMES_MAX)].join(", "), if n > NAMES_MAX { format!(", +{}", n - NAMES_MAX) } else { String::new() }),
    };
    let commits = match own.first() {
        None => String::new(),
        Some(last) => format!("; {} commit(s) not on main, the last: {}", own.len(), last.chars().take(90).collect::<String>()),
    };
    Some(format!("{head}{changed}{commits}"))
}

/// The lanes of `seat`, one line each, "" when it holds none. What does not read is said, never left out.
pub(crate) fn block(global: &Path, seat: &str) -> String {
    snapshot(global, seat).0
}

/// Keep the identities from the same git read, BEFORE fitting the reply. Never infer a past lease from today's book.
pub(super) fn snapshot(global: &Path, seat: &str) -> (String, Option<Vec<String>>) {
    let seat = seat.trim();
    if seat.is_empty() { return (String::new(), None); }
    let until = Instant::now() + BUDGET;
    let now = UtcTimestamp::now().map_or(0.0, |t| t.as_unix_f64());
    let lanes = match held(global, seat, now, until) {
        Ok(lanes) => lanes,
        Err(why) => return (format!("Your open lanes did not read ({why}); look with: fab work list"), None),
    };
    let (names, mut lines): (Vec<_>, Vec<_>) = lanes.iter().filter_map(|lane| {
        let name = lane.branch.strip_prefix("lane/").unwrap_or(&lane.branch);
        line(lane, until).map(|text| (name.to_owned(), text))
    }).unzip();
    if lines.is_empty() { return (String::new(), Some(names)); }
    // Cap detail, not identity. Git refs cannot contain ASCII spaces. The byte fitter
    // keeps or drops this entire line; a dropped name still fails the receipt check.
    if names.len() > DETAILED_LANES {
        lines.truncate(DETAILED_LANES);
        lines.push(format!("{MORE}{}", names[DETAILED_LANES..].join(" ")));
    }
    (format!("{HEAD}\n{}", lines.join("\n")), Some(names))
}

/// Only lane entries, not references in the summary, file names, or an earlier carry quoted in a tool result.
pub(super) fn received(text: &str) -> Vec<&str> {
    let Some((_, block)) = text.rsplit_once(HEAD) else { return Vec::new() };
    let mut names = Vec::new();
    for line in block.trim_start().lines() {
        if let Some(more) = line.strip_prefix(MORE) {
            if !names.is_empty() { names.extend(more.split_ascii_whitespace()); }
            break;
        }
        let Some((name, rest)) = line.strip_prefix("- ").and_then(|s| s.split_once(' ')) else { break };
        if !(rest.starts_with("in ") || (rest.starts_with('(') && rest.contains(") in "))) { break; }
        names.push(name);
    }
    names
}

/// The lanes of `seat` in at most a quarter of `cap`, and the room that leaves (0: no bound).
pub(crate) fn reserved(global: &Path, seat: Option<&str>, cap: usize) -> (String, usize) {
    let lanes = seat.map_or_else(String::new, |s| block(global, s));
    if lanes.is_empty() || cap == 0 { return (lanes, cap); }
    let lanes = beside_rows(&lanes, &[], "", (cap / 4).max(1));
    let left = if lanes.is_empty() { cap } else { cap.saturating_sub(lanes.len() + 2).max(1) };
    (lanes, left)
}

/// The lanes, then the open P0/P1 rows, within `max` bytes (0: all). Unsaved work goes first: no other record holds it.
pub(crate) fn beside_rows(lanes: &str, rows: &[Value], seat: &str, max: usize) -> String {
    if max == 0 {
        return super::attach::join_blocks([lanes, openrows::p0_p1_block(rows, seat).as_str()]);
    }
    if lanes.len() > max {
        const CUT: &str = "Your open lanes did not fit here: fab work list";
        let end = lanes.char_indices().map(|(i, c)| i + c.len_utf8()).take_while(|n| n + CUT.len() + 1 <= max).last().unwrap_or(0);
        let kept = lanes[..end].rfind('\n').map_or("", |n| &lanes[..n]);
        return if kept.contains("\n- ") { format!("{kept}\n{CUT}") } else if CUT.len() <= max { CUT.to_owned() } else { String::new() };
    }
    let left = max - lanes.len();
    let rows = if lanes.is_empty() { openrows::p0_p1_block_within(rows, seat, max) } else if left > 2 { openrows::p0_p1_block_within(rows, seat, left - 2) } else { String::new() };
    super::attach::join_blocks([lanes, rows.as_str()])
}
