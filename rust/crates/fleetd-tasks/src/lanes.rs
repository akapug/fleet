
use crate::git::{Git, How, Ran};
use crate::kept::Kept;
use crate::record::{self, RankKey};
use crate::settings::Settings;
use crate::text;
use crate::vcs::{trunk_ref_full, Repo};
use crate::Tasks;
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use fleetd_infra::json::truthy;

const SCHEMA: i64 = 1;
const LANE_REFS: &str = "refs/heads/lane/";
const ORDER_MEANING: &str = "visible newest snapshot; not historical integrity or fsync acknowledgment";
const NO_TASK: &str = "no task is recorded for this work or named by it";
pub const USAGE: &str = "usage: fleet lanes [read] [--project NAME] [--all] [--json]
       fleet lanes set <seat> [task/N | [project:]lane/<name> ...]
       fleet lanes check <task/N | COMMIT> [--project NAME]
       fleet lanes blame <path> <line> [--rev REV] [--project NAME] [--json]
Every registered project's lane branches, each joined to the task it serves and grouped by that task's owner seat. The default view keeps open tasks and tips from the last lanes.recent_days days; --all keeps every lane. `set` orders a seat's lanes ahead of task priority: your own seat, a project you lead, or any seat when lanes.order_writers names you. `check` answers, read-only and in one line, whether a row's work is ALREADY ON MAIN before a seat opens a lane: YES (exit 0), NO (exit 1: a readable trunk says this work is not on it) or UNKNOWN (exit 3: no readable trunk, not a git repo, an unreadable commit, or a source that would not read). UNKNOWN is never NO. `blame` answers who wrote one line: the commit git blame names, the lane that carried it (the land door's own record first, the branch's first-parent line next), the task that lane serves, and the land receipt (the trunk merge and the landing log's row at its tip). Read-only; a part that cannot be proven reads UNKNOWN and is named.";
const LANDED: &str = "YES";
const NOT_LANDED: &str = "NO";
const LANDED_UNKNOWN: &str = "UNKNOWN";
const UNKNOWN_RC: i32 = 3;
const DEADLINE: &str = "project lane reading deadline exceeded";
const SEAT_BYTES: usize = 80;
const RECORD_KINDS: [&str; 4] = ["fabtask", "fleettask", "fabtaskcorrection", "fleettaskcorrection"];
const RECORD_PATTERN: &str = r"^branch\.lane/(.+)\.(fabtask|fleettask|fabtaskcorrection|fleettaskcorrection)$";
const INVENTORY: [&str; 3] = ["for-each-ref", "--format=%(refname)%09%(objectname)%09%(committerdate:unix)", LANE_REFS];

fn label(s: &str) -> String {
    text::clip(text::scrub(s).trim(), SEAT_BYTES)
}

fn now() -> f64 {
    crate::clock::now()
}

// A seat as the order ledger keys it: the one seat-name rule.
use fleetd_seats::record::valid_name as seat_ok;

use fleetd_infra::crypto::is_full_sha as full_id;

fn lane_name(branch: &str) -> &str {
    let name = branch.trim();
    let name = name.strip_prefix("refs/heads/").unwrap_or(name);
    name.strip_prefix("lane/").unwrap_or(name)
}

fn cited(text: &str) -> Vec<String> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let lower = text.to_lowercase();
    let mut nums = BTreeSet::new();
    for (at, _) in lower.match_indices("task") {
        if lower[..at].chars().next_back().is_some_and(word) {
            continue;
        }
        let rest = &lower[at + 4..];
        let Some(rest) = rest.strip_prefix('/').or_else(|| rest.strip_prefix('-')) else { continue };
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if (1..=6).contains(&digits) && !rest[digits..].chars().next().is_some_and(word) {
            nums.insert(rest[..digits].parse::<u64>().unwrap_or(0));
        }
    }
    nums.into_iter().map(|n| format!("task/{n}")).collect()
}

/// Python's realpath: symlinks resolved through the part of the path that exists, the rest kept as spelled.
fn realpath(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let mut tail = Vec::new();
    let mut at = path.to_path_buf();
    while let Some(name) = at.file_name().map(|n| n.to_owned()) {
        tail.push(name);
        if !at.pop() {
            break;
        }
        if let Ok(mut real) = std::fs::canonicalize(&at) {
            real.extend(tail.iter().rev());
            return real;
        }
    }
    path.to_path_buf()
}

// ---- the sources one call reads ------------------------------------------------------------------------------------

struct Expired;

/// One project's git budget (`lanes.git_timeout_s`): past it the project's reading is UNKNOWN.
struct Budget(Instant);

impl Budget {
    fn new(st: &Settings) -> Budget {
        Budget(Instant::now() + st.lanes.git_timeout)
    }

    fn left(&self) -> Result<Duration, Expired> {
        let left = self.0.saturating_duration_since(Instant::now());
        if left.is_zero() { Err(Expired) } else { Ok(left) }
    }
}

/// The resident's sources for one call.
struct Source<'a> {
    tasks: &'a Tasks,
    st: &'a Settings,
    kept: &'a mut Kept,
    lens: fleetd_store::ProjectLens,
}

/// Every task row of both records by id (`Tasks::task_rows`), or why it did not read.
type Known = std::sync::Arc<crate::union::View>;

impl Source<'_> {
    fn root(&self) -> &Path {
        self.tasks.root()
    }

    /// One git read in `root` within `budget`: through the kept answers once the repository's common dir is known.
    fn git(&mut self, root: &Path, common: Option<&Path>, budget: &Budget, args: &[&str]) -> Result<Ran, Expired> {
        let git = Git { timeout: budget.left()? };
        let ran = match common {
            Some(common) => {
                let mut repo = self.repo(&git, root, common);
                repo.text(args)
            }
            None => git.call(root, args, How { read: true, ..How::default() }),
        };
        if ran.code == -1 && ran.err.contains("did not finish") {
            return Err(Expired);
        }
        Ok(ran)
    }

    fn repo<'b>(&'b mut self, git: &'b Git, root: &Path, common: &Path) -> Repo<'b> {
        let b = &self.st.board;
        let caps = crate::vcs::CAPS;
        Repo::new(self.kept, git, git, root.to_path_buf(), common.to_path_buf(), caps, b.watch_max)
    }

    fn trunk(&mut self, root: &Path, common: &Path, budget: &Budget) -> Result<(Value, Option<String>), Expired> {
        let git = Git { timeout: budget.left()? };
        let reference = self.repo(&git, root, common).trunk_ref().map(|r| trunk_ref_full(&r).unwrap_or(r));
        let reference = match reference {
            Ok(r) => r,
            Err(why) => return Ok((json!({"ref": null, "tip": null}), Some(format!("integration source unavailable: {why}")))),
        };
        let got = self.git(root, Some(common), budget, &["show-ref", "--verify", "--hash", &reference])?;
        if !got.ok() || !full_id(&got.out) {
            let why = if got.err.is_empty() { reference.clone() } else { got.err };
            return Ok((json!({"ref": reference, "tip": null}), Some(format!("integration source unavailable: {why}"))));
        }
        Ok((json!({"ref": reference, "tip": got.out}), None))
    }

    fn projects(&self) -> Result<Map<String, Value>, String> {
        projects(self.root())
    }

    fn tasks(&self) -> Result<Known, String> {
        self.tasks.task_rows(self.st)
    }

    fn roster(&self) -> (Map<String, Value>, bool) {
        let store = self.tasks.chat_store();
        fleetd_chat::roster::roster_checked(&store)
    }

    fn actors(&self) -> Result<Value, String> {
        let path = self.root().join(".state").join("actors.json");
        let doc: Value = match fleetd_infra::fs::shared_target(&path)
            .and_then(|target| fleetd_infra::fs::read_regular(&target))
        {
            Ok(bytes) => fleetd_infra::json::decode(&bytes).map_err(|_| "the actor store is UNREADABLE (JSONDecodeError)".to_owned())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({"actors": {}, "by_name": {}})),
            Err(_) => return Err("the actor store is UNREADABLE (OSError)".into()),
        };
        if !doc.get("actors").is_some_and(Value::is_object) || !doc.get("by_name").is_some_and(Value::is_object) {
            return Err("the actor store is MALFORMED".into());
        }
        Ok(doc)
    }

    fn lead(&self, project: &str, population: &Map<String, Value>) -> Option<String> {
        lead_of(self.root(), project, population, &self.st.lanes).ok()
    }
}

/// The registry's projects under `root`; a home with no registry yet is an empty population.
pub fn projects(root: &Path) -> Result<Map<String, Value>, String> {
    let path = root.join("registry.json");
    let doc: Value = match fleetd_infra::fs::shared_target(&path)
        .and_then(|target| fleetd_infra::fs::read_regular(&target))
    {
        Ok(bytes) => fleetd_infra::json::decode(&bytes).map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(text::strerror(&e)),
    };
    match doc.get("projects") {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(p)) => Ok(p.clone()),
        Some(_) => Err("project population is not a mapping".into()),
    }
}

pub fn lead_of(root: &Path, project: &str, population: &Map<String, Value>, lanes: &crate::settings::Lanes) -> Result<String, String> {
    let named = |project: &str| population.iter().find(|(k, r)| r.get("name").and_then(Value::as_str).unwrap_or(k) == project);
    let (key, rec) = named(project)
        .or_else(|| named(crate::custodyserve::Today::of(root).name(project)))
        .ok_or_else(|| format!("project {project} is not in the registry"))?;
    let path = rec.get("path").and_then(Value::as_str).ok_or_else(|| format!("project {project} names no path"))?;
    let malformed = || format!("project {project}'s authored team is malformed");
    let (share_min, share_max) = (
        i64::try_from(lanes.share_min).map_err(|_| malformed())?,
        i64::try_from(lanes.share_max).map_err(|_| malformed())?,
    );
    if share_min > share_max {
        return Err(malformed());
    }
    let policy = fleetd_seats::team::Policy { share_min, share_max, roles: lanes.team_roles.clone() };
    let team = fleetd_seats::team::team_at(root, key, path, &policy)?
        .ok_or_else(|| format!("project {project} has no authored team"))?;
    fleetd_seats::team::Team::lead(&team)
        .ok_or_else(|| format!("project {project}'s team names other than one lead"))
}

// ---- retirement and locations --------------------------------------------------------------------------------------

/// The most of one objects/info/alternates file the retirement read takes: a few paths, never 64 KiB of them.
const BORROW_READ_BYTES: usize = 65_536;

fn object_alternates(objects: &Path) -> Result<Vec<PathBuf>, String> {
    let path = objects.join("info").join("alternates");
    let file = match fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(Vec::new()),
        Err(_) => return Err(format!("{} cannot be read", path.display())),
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mut blob = Vec::new();
    use std::io::Read;
    file.take(BORROW_READ_BYTES as u64 + 1).read_to_end(&mut blob).map_err(|_| format!("{} cannot be read", path.display()))?;
    if blob.len() > BORROW_READ_BYTES {
        return Err(format!("{} is longer than the {BORROW_READ_BYTES}-byte read cap", path.display()));
    }
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&blob).split('\n') {
        let entry = line.trim_end_matches('\r');
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        let entry = if entry.starts_with('"') {
            unquote(entry).ok_or_else(|| format!("{} holds malformed quoted alternate entry", path.display()))?
        } else {
            entry.to_owned()
        };
        if entry.is_empty() || entry.contains('\0') {
            return Err(format!("{} holds empty or NUL alternate entry", path.display()));
        }
        out.push(realpath(&objects.join(entry)));
    }
    Ok(out)
}

fn unquote(entry: &str) -> Option<String> {
    let b = entry.as_bytes();
    let (mut out, mut i) = (Vec::new(), 1);
    while i < b.len() {
        match b[i] {
            b'"' => return (i == b.len() - 1).then(|| String::from_utf8_lossy(&out).into_owned()),
            b'\\' => {
                let next = b.get(i + 1).copied();
                let esc = match next {
                    Some(b'a') => Some(7),
                    Some(b'b') => Some(8),
                    Some(b'f') => Some(12),
                    Some(b'n') => Some(b'\n'),
                    Some(b'r') => Some(b'\r'),
                    Some(b't') => Some(b'\t'),
                    Some(b'v') => Some(11),
                    Some(b'\\') => Some(b'\\'),
                    Some(b'"') => Some(b'"'),
                    _ => None,
                };
                if let Some(c) = esc {
                    out.push(c);
                    i += 2;
                } else if b.len() >= i + 4 && b[i + 1..i + 4].iter().all(|d| (b'0'..=b'7').contains(d)) {
                    out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 4]).ok()?, 8).ok()?);
                    i += 4;
                } else {
                    return None;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    None
}

fn retired_names(projects: &Map<String, Value>, lens: &fleetd_store::ProjectLens) -> BTreeSet<String> {
    let name_of = |k: &String, r: &Value| r.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_owned).unwrap_or_else(|| k.clone());
    let mut retired: BTreeSet<String> = BTreeSet::new();
    for (key, rec) in projects {
        if rec.get("retired").is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false))) {
            retired.insert(key.clone());
            retired.insert(name_of(key, rec));
        }
    }
    for (key, rec) in projects {
        if retired.contains(key) || !rec.is_object() {
            continue;
        }
        let Some(path) = rec.get("path").and_then(Value::as_str).map(Path::new).filter(|p| p.is_dir()) else { continue };
        let objects = if path.join(".git").is_dir() { path.join(".git").join("objects") } else { path.join("objects") };
        if !objects.is_dir() {
            continue;
        }
        let Ok(alternates) = object_alternates(&objects) else { continue };
        for alternate in alternates {
            let inherited = match std::fs::metadata(&alternate) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => continue,
                Ok(_) => lens.project_for_cwd(&alternate.display().to_string()).is_some_and(|p| retired.contains(&p)),
            };
            if inherited {
                retired.insert(key.clone());
                retired.insert(name_of(key, rec));
                break;
            }
        }
    }
    retired
}

struct Locations {
    paths: BTreeMap<String, BTreeSet<String>>,
    physical: BTreeMap<String, PathBuf>,
    owners: HashMap<PathBuf, BTreeSet<String>>,
}

impl Locations {
    fn new(projects: &Map<String, Value>) -> Locations {
        let mut paths: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (key, rec) in projects {
            if let Some(path) = rec.get("path").and_then(Value::as_str) {
                let name = rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key);
                paths.entry(path.to_owned()).or_default().insert(name.to_owned());
            }
        }
        let physical: BTreeMap<String, PathBuf> = paths.keys().map(|p| (p.clone(), realpath(Path::new(p)))).collect();
        let mut owners: HashMap<PathBuf, BTreeSet<String>> = HashMap::new();
        for (path, real) in &physical {
            owners.entry(real.clone()).or_default().extend(paths[path].iter().cloned());
        }
        Locations { paths, physical, owners }
    }

    fn exact(&self, root: &Path) -> BTreeSet<String> {
        self.owners.get(&realpath(root)).cloned().unwrap_or_default()
    }

    fn changed(&self) -> BTreeSet<String> {
        let mut changed = BTreeSet::new();
        for (path, before) in &self.physical {
            let after = realpath(Path::new(path));
            if &after == before {
                continue;
            }
            changed.extend(self.paths[path].iter().cloned());
            changed.extend(self.owners.get(before).into_iter().flatten().cloned());
            changed.extend(self.owners.get(&after).into_iter().flatten().cloned());
        }
        changed
    }
}

fn worktree_root(path: &Path) -> Option<PathBuf> {
    let mut top = realpath(path);
    loop {
        if top.join(".git").symlink_metadata().is_ok() {
            return Some(top);
        }
        if !top.pop() {
            return None;
        }
    }
}

fn checkout_member(dot: &Path, common: &Path) -> bool {
    let Ok(meta) = dot.symlink_metadata() else { return false };
    if meta.file_type().is_symlink() {
        return false;
    }
    let common = realpath(common);
    if meta.is_file() {
        let Ok(bytes) = fleetd_infra::fs::read_regular(dot) else { return false };
        let Ok(line) = String::from_utf8(bytes) else { return false };
        let Some(target) = line.lines().next().and_then(|l| l.strip_prefix("gitdir:")).map(str::trim).filter(|t| !t.is_empty()) else {
            return false;
        };
        let gitdir = realpath(&dot.parent().unwrap_or(Path::new("/")).join(target));
        let worktrees = common.join("worktrees");
        if !gitdir.starts_with(&worktrees) {
            return false;
        }
        return fleetd_infra::fs::read_regular(&gitdir.join("gitdir"))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .is_some_and(|back| realpath(&gitdir.join(back.trim())) == realpath(dot));
    }
    if meta.is_dir() {
        let claim = match fleetd_infra::fs::read_regular(&dot.join("commondir")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => realpath(dot),
            Err(_) => return false,
            Ok(bytes) => {
                let Ok(rel) = String::from_utf8(bytes) else { return false };
                match rel.lines().next().map(str::trim).filter(|r| !r.is_empty()) {
                    Some(rel) => realpath(&dot.join(rel)),
                    None => return false,
                }
            }
        };
        return claim == realpath(dot) && claim == common;
    }
    false
}

// ---- one project's lanes -------------------------------------------------------------------------------------------

#[derive(Clone)]
struct Lane {
    lane: String,
    branch: String,
    tip: String,
    committed_at: Option<i64>,
    membership: &'static str,
    state: Option<&'static str>,
    project: String,
    task: Option<String>,
    task_status: Option<String>,
    task_project: Option<Value>,
    title: Value,
    task_via: Option<&'static str>,
    reason: Option<String>,
    git_reason: Option<String>,
    age_s: Option<f64>,
    order_source: &'static str,
    task_unknown: bool,
    rank: Option<RankKey>,
    order: Option<Value>,
}

impl Lane {
    fn value(&self) -> Value {
        let mut v = json!({
            "lane": self.lane, "branch": self.branch, "tip": self.tip, "committed_at": self.committed_at,
            "membership": self.membership, "state": self.state.unwrap_or("unknown"), "project": self.project,
            "task": self.task, "task_status": self.task_status, "task_project": self.task_project, "title": self.title,
            "task_via": self.task_via, "reason": self.reason, "git_reason": self.git_reason, "age_s": self.age_s,
            "order_source": self.order_source, "task_unknown": self.task_unknown,
        });
        if let (Some(Value::Object(order)), Value::Object(m)) = (&self.order, &mut v) {
            m.extend(order.clone());
        }
        v
    }

    fn entry(&self) -> Value {
        json!({"project": self.project, "ref": format!("refs/heads/{}", self.branch), "task": self.task})
    }

    fn eligible(&self) -> bool {
        self.task.is_some()
            && !self.task_unknown
            && self.reason.is_none()
            && self.membership == "present"
            && self.task_project.as_ref().and_then(Value::as_str) == Some(self.project.as_str())
    }
}

fn branch_rows(text: &str) -> Result<Vec<Lane>, String> {
    let (mut rows, mut seen) = (Vec::new(), HashSet::new());
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 3 || !f[0].starts_with(LANE_REFS) || !full_id(f[1]) || !seen.insert(f[0]) {
            return Err("Git returned malformed lane facts".into());
        }
        let epoch: i64 = f[2].parse().map_err(|_| "Git returned a lane without a commit timestamp".to_owned())?;
        rows.push(Lane {
            lane: f[0][LANE_REFS.len()..].to_owned(),
            branch: f[0]["refs/heads/".len()..].to_owned(),
            tip: f[1].to_owned(),
            committed_at: Some(epoch),
            membership: "unknown",
            state: None,
            project: String::new(),
            task: None,
            task_status: None,
            task_project: None,
            title: Value::Null,
            task_via: None,
            reason: None,
            git_reason: None,
            age_s: None,
            order_source: "unassigned-branch",
            task_unknown: false,
            rank: None,
            order: None,
        });
    }
    Ok(rows)
}

type Records = HashMap<String, BTreeSet<String>>;
type Sourced = (Option<(PathBuf, PathBuf)>, Value, Option<String>);
/// One project's git reading: its lanes, why the grade is short, its task and correction records, why those did not read.
type Reading = (Vec<Lane>, Option<String>, Records, Records, Option<String>);
/// A check's sources: (name, root) for each readable one, and the names that could not be opened.
type Roots = (Vec<(String, PathBuf)>, Vec<String>);
/// One commit graded in one repository: (trunk ref, verdict, why).
type Graded = (Option<String>, Grade, Option<String>);

fn join(branch: &str, records: &Records, corrections: &Records, known: &Known) -> (Option<String>, Option<&'static str>, Option<String>) {
    let name = lane_name(branch);
    if corrections.get(name).is_some_and(|c| !c.is_empty()) {
        return (None, None, Some(format!("lane {name}'s task association was corrected; no task or completion is claimed; new work needs a new lane")));
    }
    let mut by_task: BTreeMap<String, String> = BTreeMap::new();
    for value in records.get(name).into_iter().flatten() {
        let Some(tid) = record::row_id(value) else {
            return (None, None, Some(format!("lane {name}'s record holds {}, which is not a task id", text::repr(value))));
        };
        by_task.entry(tid).or_insert_with(|| format!("lane {name}'s record"));
    }
    if by_task.len() > 1 {
        let said: Vec<String> = by_task.iter().map(|(t, s)| format!("{s} records {t}")).collect();
        return (None, None, Some(format!("contradictory: {}", said.join("; "))));
    }
    if let Some(tid) = by_task.into_keys().next() {
        return (Some(tid), Some("stored"), None);
    }
    let named = cited(branch);
    if named.len() > 1 {
        return (None, None, Some(format!("the work names {} tasks ({}), so which one it serves is ambiguous", named.len(), named.join(", "))));
    }
    match named.into_iter().next() {
        None => (None, None, Some(NO_TASK.into())),
        Some(t) if !known.contains_key(&t) => (None, None, Some(format!("the work names {t}, which is not in the task ledger"))),
        Some(t) => (Some(t), Some("literal"), None),
    }
}

/// What one read holds beside the repositories.
struct Read<'a> {
    population: &'a Map<String, Value>,
    locations: &'a Locations,
    retired: &'a BTreeSet<String>,
    known: &'a Known,
    task_bad: Option<&'a str>,
    now: f64,
    measured: HashSet<(String, PathBuf)>,
}

impl Source<'_> {
    fn source(&mut self, root: &Path, read: &Read, budget: &Budget) -> Result<Sourced, Expired> {
        let mut facts = json!({"worktree": null, "common_dir": null, "canonical_project": null});
        let dot = root.join(".git");
        let kept = dot.is_dir().then_some(dot.as_path());
        let got = self.git(root, kept, budget, &["rev-parse", "--path-format=absolute", "--git-common-dir", "--show-toplevel"])?;
        let fields: Vec<&str> = if got.ok() { got.out.split('\n').collect() } else { Vec::new() };
        if fields.len() != 2 || !fields.iter().all(|f| f.starts_with('/')) {
            let why = if got.err.is_empty() { root.display().to_string() } else { got.err.clone() };
            return Ok((None, facts, Some(format!("Git repository identity unavailable: {why}"))));
        }
        let (common, top) = (PathBuf::from(fields[0]), PathBuf::from(fields[1]));
        facts["worktree"] = json!(fields[1]);
        facts["common_dir"] = json!(fields[0]);
        if realpath(&top) != realpath(root) {
            return Ok((None, facts, Some("registered source is not a Git worktree root".into())));
        }
        let member = worktree_root(root).is_some_and(|w| checkout_member(&w.join(".git"), &common));
        if common.file_name().is_none_or(|n| n != ".git") || !member {
            return Ok((None, facts, Some("canonical Git main root unavailable".into())));
        }
        let main = common.parent().unwrap_or(Path::new("/")).to_path_buf();
        let owner = self.lens.project_for_cwd(&main.display().to_string());
        let exact = read.locations.exact(&main);
        if exact.len() != 1 || !owner.as_ref().is_some_and(|o| exact.contains(o)) {
            return Ok((None, facts, Some("canonical repository project attribution unavailable or ambiguous".into())));
        }
        facts["canonical_project"] = json!(owner);
        Ok((Some((main, common)), facts, None))
    }

    fn rows(&mut self, root: &Path, common: &Path, budget: &Budget) -> Result<(Vec<Lane>, Value, Option<String>), Expired> {
        let got = self.git(root, Some(common), budget, &INVENTORY)?;
        if !got.ok() {
            return Ok((Vec::new(), Value::Null, Some(format!("Git branch inventory unavailable: {}", if got.err.is_empty() { got.code.to_string() } else { got.err }))));
        }
        let mut rows = match branch_rows(&got.out) {
            Ok(rows) => rows,
            Err(why) => return Ok((Vec::new(), Value::Null, Some(why))),
        };
        if rows.is_empty() {
            return Ok((rows, Value::Null, None));
        }
        let (trunk, mut why) = self.trunk(root, common, budget)?;
        if let Some(tip) = trunk["tip"].as_str() {
            let merged = self.git(root, Some(common), budget, &["for-each-ref", "--format=%(refname)%09%(objectname)", &format!("--merged={tip}"), LANE_REFS])?;
            if !merged.ok() {
                why = Some(format!("Git integration inventory unavailable: {}", if merged.err.is_empty() { merged.code.to_string() } else { merged.err }));
            } else {
                let within: HashSet<&str> = merged.out.lines().collect();
                for row in &mut rows {
                    let pair = format!("refs/heads/{}\t{}", row.branch, row.tip);
                    row.state = Some(if within.contains(pair.as_str()) { "integrated" } else { "unintegrated" });
                }
            }
        }
        let current = self.git(root, Some(common), budget, &INVENTORY)?;
        let mut err = current.err.clone();
        let membership: Option<HashSet<String>> = if current.ok() {
            match branch_rows(&current.out) {
                Ok(now) => Some(now.into_iter().map(|r| r.branch).collect()),
                Err(e) => {
                    err = e;
                    None
                }
            }
        } else {
            None
        };
        for row in &mut rows {
            row.membership = match &membership {
                None => "unknown",
                Some(m) if m.contains(&row.branch) => "present",
                Some(_) => "absent",
            };
        }
        if membership.is_none() || current.out != got.out {
            for row in &mut rows {
                row.state = None;
            }
            let movement = if membership.is_none() {
                format!("lane branch membership unavailable: {}", if err.is_empty() { current.code.to_string() } else { err })
            } else {
                "lane branches changed during reading".to_owned()
            };
            let both: Vec<String> = why.into_iter().chain([movement]).collect();
            return Ok((rows, trunk, Some(both.join("; "))));
        }
        Ok((rows, trunk, why))
    }

    fn bindings(&mut self, root: &Path, common: &Path, live: &HashSet<String>, budget: &Budget) -> Result<(Records, Records, Option<String>), Expired> {
        let config = root.join(".git").join("config");
        let got = self.git(root, Some(common), budget, &["config", "--file", &config.display().to_string(), "--get-regexp", RECORD_PATTERN])?;
        if got.code != 0 && got.code != 1 {
            let why = if got.err.is_empty() { format!("rc {}", got.code) } else { got.err };
            return Ok((Records::new(), Records::new(), Some(format!("{} could not be read ({why})", config.display()))));
        }
        let (mut tasks, mut corrections) = (Records::new(), Records::new());
        for line in got.out.lines().filter(|_| got.code == 0) {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            let Some(rest) = key.strip_prefix("branch.lane/") else { continue };
            let Some((name, kind)) = rest.rsplit_once('.') else { continue };
            if name.is_empty() || !RECORD_KINDS.contains(&kind) || !live.contains(name) {
                continue;
            }
            let into = if kind.ends_with("correction") { &mut corrections } else { &mut tasks };
            into.entry(name.to_owned()).or_default().insert(value.trim().to_owned());
        }
        Ok((tasks, corrections, None))
    }

    fn project(&mut self, key: &str, rec: &Value, read: &mut Read) -> (Value, Vec<(String, Lane)>) {
        let mut info = json!({"project": key, "unavailable": null, "trunk": null, "lanes": null});
        if rec.get("retired").is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false))) || read.retired.contains(key) {
            info["retired"] = json!(true);
            return (info, Vec::new());
        }
        if rec.get("kind").is_some_and(|k| !matches!(k, Value::Null) && k != "git" && k != "") {
            return (info, Vec::new());
        }
        let Some(root) = rec.get("path").and_then(Value::as_str).filter(|p| !p.is_empty() && Path::new(p).is_dir()) else {
            info["unavailable"] = json!("registered project source unavailable on this host");
            return (info, Vec::new());
        };
        let root = Path::new(root);
        let budget = Budget::new(self.st);
        let mut read_git = |this: &mut Self, info: &mut Value| -> Result<Option<Reading>, Expired> {
            let (canonical, facts, why) = this.source(root, read, &budget)?;
            let owner = facts["canonical_project"].as_str().map(str::to_owned);
            info["source"] = facts;
            let Some((main, common)) = canonical.filter(|_| why.is_none() && owner.as_deref() == Some(key)) else {
                info["unavailable"] = json!(why.unwrap_or_else(|| format!("registered source belongs to canonical project {}", owner.unwrap_or_else(|| "None".into()))));
                return Ok(None);
            };
            let identity = (key.to_owned(), realpath(&common));
            if read.measured.contains(&identity) {
                info["lanes"] = json!(0);
                info["alias_of"] = json!(key);
                return Ok(None);
            }
            read.measured.insert(identity);
            let (rows, trunk, why) = this.rows(&main, &common, &budget)?;
            info["trunk"] = trunk;
            info["unavailable"] = json!(why);
            info["lanes"] = if !rows.is_empty() || why.is_none() { json!(rows.len()) } else { Value::Null };
            let (records, corrections, binding_bad) = if rows.is_empty() {
                (Records::new(), Records::new(), None)
            } else {
                let live: HashSet<String> = rows.iter().map(|r| r.lane.clone()).collect();
                this.bindings(&main, &common, &live, &budget)?
            };
            if let Some(bad) = &binding_bad {
                info["unavailable"] = json!(bad);
            }
            Ok(Some((rows, why, records, corrections, binding_bad)))
        };
        let (rows, why, records, corrections, binding_bad) = match read_git(self, &mut info) {
            Ok(Some(got)) => got,
            Ok(None) => return (info, Vec::new()),
            Err(Expired) => {
                info["unavailable"] = json!(format!("project lane reading unavailable: {DEADLINE}"));
                return (info, Vec::new());
            }
        };
        let mut out = Vec::new();
        for mut row in rows {
            let mut reason = binding_bad.clone().or(read.task_bad.map(str::to_owned));
            let (mut tid, mut via) = (None, None);
            if reason.is_none() {
                (tid, via, reason) = join(&row.branch, &records, &corrections, read.known);
            }
            let task = tid.as_ref().and_then(|t| read.known.get(t));
            if tid.is_some() && task.is_none() {
                reason = Some("recorded task is absent from the task ledger".into());
            }
            let owner = task.map(|t| record::owner_of(t).to_owned()).unwrap_or_default();
            row.project = key.to_owned();
            row.task_unknown = task.is_none()
                && (tid.is_some()
                    || binding_bad.is_some()
                    || read.task_bad.is_some()
                    || (reason.as_deref() != Some(NO_TASK) && corrections.get(&row.lane).is_none_or(BTreeSet::is_empty)));
            row.task = tid;
            row.task_via = via;
            row.git_reason = why.clone();
            row.age_s = row.committed_at.map(|c| (read.now - c as f64).max(0.0));
            if let Some(task) = task {
                row.task_status = Some(record::status(task).to_owned());
                row.task_project = task.get("project").cloned();
                row.title = task.get("title").cloned().unwrap_or(Value::Null);
                row.order_source = "task-priority";
                row.rank = Some(record::rank_key(task, &self.st.labels));
                let project = record::s(task, "project");
                if !project.is_empty() && project != key {
                    reason = Some(format!("task belongs to another registered project: {project}"));
                }
            } else {
                row.task_project = Some(Value::Null);
            }
            row.reason = reason;
            out.push((owner, row));
        }
        (info, out)
    }
}

// ---- the board -----------------------------------------------------------------------------------------------------

struct Seat {
    seat: Option<String>,
    rostered: Value,
    lanes: Vec<Lane>,
    total: usize,
    omitted: usize,
    inapplicable: Option<usize>,
}

struct Board {
    project: Option<String>,
    measured_at: f64,
    all: bool,
    recent_days: u64,
    unavailable: Vec<String>,
    projects: Vec<Value>,
    seats: Vec<Seat>,
    ordering: Value,
    elapsed_s: f64,
}

impl Board {
    fn value(&self) -> Value {
        json!({
            "schema": SCHEMA, "project": self.project, "measured_at": self.measured_at,
            "view": {"all": self.all, "recent_days": self.recent_days, "meaning": "open task or recent tip; not worker liveness"},
            "unavailable": self.unavailable, "projects": self.projects, "ordering": self.ordering, "elapsed_s": self.elapsed_s,
            "seats": self.seats.iter().map(|s| {
                let mut v = json!({
                    "seat": s.seat.as_deref().map(label), "canonical_seat": s.seat, "rostered": s.rostered,
                    "total_lanes": s.total, "omitted_lanes": s.omitted, "lanes": s.lanes.iter().map(Lane::value).collect::<Vec<_>>(),
                });
                if let Some(n) = s.inapplicable {
                    v["inapplicable_preferences"] = json!(n);
                }
                v
            }).collect::<Vec<_>>(),
        })
    }
}

/// The order ledger's latest event and the actors it was judged with.
struct Order {
    record: Option<Value>,
    why: Option<String>,
    observation: Value,
    actors: Option<Value>,
}

impl Source<'_> {
    fn snapshot(&mut self, project: Option<&str>, all: bool, ordering: bool) -> Board {
        let (start, now) = (Instant::now(), now());
        let mut board = Board {
            project: project.map(str::to_owned),
            measured_at: now,
            all,
            recent_days: self.st.lanes.recent_days,
            unavailable: Vec::new(),
            projects: Vec::new(),
            seats: Vec::new(),
            ordering: json!({"revision": null, "unavailable": "ordering not acquired", "observation": null, "meaning": ORDER_MEANING}),
            elapsed_s: 0.0,
        };
        let population = match self.projects() {
            Ok(p) => p,
            Err(why) => {
                board.unavailable.push(format!("project registry unreadable: {why}"));
                board.ordering["unavailable"] = json!(format!("{}; ordering not acquired", board.unavailable[0]));
                board.elapsed_s = start.elapsed().as_secs_f64();
                return board;
            }
        };
        let name_of = |k: &String, r: &Value| r.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_owned).unwrap_or_else(|| k.clone());
        let mut selected: Vec<(String, String, &Value)> = population.iter().filter(|(_, r)| r.is_object()).map(|(k, r)| (k.clone(), name_of(k, r), r)).collect();
        if selected.len() != population.len() {
            board.unavailable.push("registry contains malformed project records".into());
        }
        if let Some(p) = project {
            selected.retain(|(key, name, _)| key == p || name == p);
            if selected.is_empty() {
                board.unavailable.push(format!("project {} is not registered; `fleet projects list` names them", text::repr(p)));
            }
        }
        let (roster, roster_bad) = self.roster();
        if roster_bad {
            board.unavailable.push("seat roster unreadable; seat presence UNKNOWN".into());
        }
        let names: HashMap<String, String> = roster.iter().filter(|(_, r)| r.is_object()).map(|(n, _)| (n.to_lowercase(), n.clone())).collect();
        let (known, task_bad) = match self.tasks() {
            Ok(k) => (k, None),
            Err(why) => {
                board.unavailable.push(format!("task ledger unreadable: {why}"));
                (Known::default(), Some(why))
            }
        };
        let retired = retired_names(&population, &self.lens);
        let locations = Locations::new(&population);
        let mut grouped: HashMap<Option<String>, Vec<Lane>> = names.values().map(|n| (Some(n.clone()), Vec::new())).collect();
        grouped.insert(None, Vec::new());
        let mut read = Read { population: &population, locations: &locations, retired: &retired, known: &known, task_bad: task_bad.as_deref(), now, measured: HashSet::new() };
        selected.sort_by(|a, b| (&a.1, a.2.get("path").and_then(Value::as_str).unwrap_or("")).cmp(&(&b.1, b.2.get("path").and_then(Value::as_str).unwrap_or(""))));
        for (_key, name, rec) in &selected {
            let (info, rows) = self.project(name, rec, &mut read);
            board.projects.push(info);
            for (owner, row) in rows {
                let seat = (!owner.is_empty()).then(|| names.get(&owner.to_lowercase()).cloned().unwrap_or(owner));
                grouped.entry(seat).or_default().push(row);
            }
        }
        fence(&mut board, &mut grouped, &locations);
        let mut seats: Vec<(Option<String>, Vec<Lane>)> = grouped.into_iter().collect();
        seats.sort_by_key(|(s, _)| (s.is_none(), s.as_deref().unwrap_or("None").to_lowercase()));
        for (seat, mut rows) in seats {
            rows.sort_by(|a, b| (a.task.is_none(), &a.rank, &a.project, &a.branch).cmp(&(b.task.is_none(), &b.rank, &b.project, &b.branch)));
            let rostered = if roster_bad { Value::Null } else { json!(seat.as_ref().is_some_and(|s| roster.contains_key(s))) };
            board.seats.push(Seat { seat, rostered, total: rows.len(), omitted: 0, lanes: rows, inapplicable: None });
        }
        if ordering {
            self.apply_orders(&mut board);
        }
        let cutoff = now - board.recent_days as f64 * 86_400.0;
        for seat in &mut board.seats {
            seat.lanes.retain(|r| {
                all || r.task_unknown
                    || r.committed_at.is_some_and(|c| c as f64 >= cutoff)
                    || r.task_status.as_deref().is_some_and(|s| record::OPEN_STATUSES.contains(&s))
            });
            seat.omitted = seat.total - seat.lanes.len();
        }
        let _ = read.population;
        board.elapsed_s = start.elapsed().as_secs_f64();
        board
    }
}

fn fence(board: &mut Board, grouped: &mut HashMap<Option<String>, Vec<Lane>>, locations: &Locations) {
    let changed = locations.changed();
    if changed.is_empty() {
        return;
    }
    let why = "registered project locations changed during reading; source attribution UNKNOWN";
    let join2 = |a: Option<&str>| a.filter(|a| !a.is_empty()).map_or(why.to_owned(), |a| format!("{a}; {why}"));
    for info in &mut board.projects {
        if !info["project"].as_str().is_some_and(|p| changed.contains(p)) {
            continue;
        }
        info["unavailable"] = json!(join2(info["unavailable"].as_str()));
        if info.get("source").is_some_and(Value::is_object) {
            info["source"]["canonical_project"] = Value::Null;
        }
        if let Some(m) = info.as_object_mut() {
            m.remove("alias_of");
        }
        if info["lanes"].as_u64().is_none_or(|n| n == 0) {
            info["lanes"] = Value::Null;
        }
    }
    let mut moved = Vec::new();
    for rows in grouped.values_mut() {
        let (keep, out): (Vec<Lane>, Vec<Lane>) = std::mem::take(rows).into_iter().partition(|r| !changed.contains(&r.project));
        *rows = keep;
        for mut row in out {
            row.task = None;
            row.task_status = None;
            row.task_project = Some(Value::Null);
            row.title = Value::Null;
            row.task_via = None;
            row.task_unknown = true;
            row.rank = None;
            row.state = Some("unknown");
            row.order_source = "unassigned-branch";
            row.reason = Some(join2(row.reason.as_deref()));
            row.git_reason = Some(join2(row.git_reason.as_deref()));
            moved.push(row);
        }
    }
    grouped.entry(None).or_default().extend(moved);
}

// ---- the lane order ------------------------------------------------------------------------------------------------

fn positive(v: Option<&Value>) -> Option<u64> {
    v.filter(|v| v.is_u64()).and_then(Value::as_u64).filter(|n| *n > 0)
}

fn word<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn proof_problem(row: &Value, revision: u64) -> Option<&'static str> {
    if !row.is_object() || word(row, "by").is_none() || word(row, "actor_id").is_none() {
        return Some("order provenance has no admitted actor identity");
    }
    if positive(row.get("revision")).is_none_or(|r| r > revision) {
        return Some("order provenance revision is invalid");
    }
    if !row.get("ts").is_some_and(Value::is_number) {
        return Some("order provenance timestamp is invalid");
    }
    let scope = &row["scope"];
    let kind = scope.get("kind").and_then(Value::as_str);
    if !scope.is_object() || !matches!(kind, Some("seat" | "fleet" | "projects")) {
        return Some("order scope is invalid");
    }
    let listed = scope.get("projects").and_then(Value::as_array);
    if kind == Some("projects") && !listed.is_some_and(|p| !p.is_empty() && p.iter().all(|p| p.as_str().is_some_and(|p| !p.is_empty()))) {
        return Some("order project scope is invalid");
    }
    None
}

fn own_problem(proof: &Value, target: &str, actors: &Value) -> Option<&'static str> {
    if proof["scope"]["kind"] != "seat" {
        return None;
    }
    let id = proof["actor_id"].as_str().unwrap_or("");
    let actor = &actors["actors"][id];
    if !actor.is_object() || actor["actor_id"].as_str() != Some(id) {
        return Some("own-seat provenance actor identity witness is unavailable");
    }
    let mut names: HashSet<String> = [actor["canonical_name"].as_str().unwrap_or("").to_lowercase()].into();
    names.extend(actor["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_lowercase));
    let by = proof["by"].as_str().unwrap_or("");
    if [by, target].iter().any(|n| !names.contains(&n.to_lowercase())) {
        return Some("own-seat provenance contradicts recorded actor/target identity");
    }
    None
}

fn order_problem(row: &Value, actors: &Value) -> Option<&'static str> {
    let revision = positive(row.get("revision"));
    if !row.get("v").is_some_and(|v| v.is_u64() && v.as_u64() == Some(SCHEMA as u64)) || row["event"] != "lanes_order" || revision.is_none() {
        return Some("unsupported lane-order snapshot or revision");
    }
    let revision = revision.unwrap_or(0);
    let target = row["target"].as_str().unwrap_or("");
    if let Some(why) = proof_problem(row, revision).or_else(|| own_problem(row, target, actors)) {
        return Some(why);
    }
    let Some(orders) = row["orders"].as_object() else { return Some("lane-order snapshot has no target/current state") };
    if !row["target"].is_string() || !seat_ok(target) || !orders.contains_key(target) {
        return Some("lane-order snapshot has no target/current state");
    }
    for (seat, state) in orders {
        let (Some(entries), Some(provenance)) = (state["entries"].as_array(), state["provenance"].as_object()) else {
            return Some("invalid lane-order seat state");
        };
        if !seat_ok(seat) {
            return Some("invalid lane-order seat state");
        }
        for (project, proof) in provenance {
            if let Some(why) = proof_problem(proof, revision).or_else(|| own_problem(proof, seat, actors)) {
                return Some(why);
            }
            let listed = proof["scope"]["projects"].as_array();
            if proof["scope"]["kind"] == "projects" && !listed.is_some_and(|l| l.iter().any(|p| p == project.as_str())) {
                return Some("lane-order provenance exceeds its project scope");
            }
        }
        let mut seen = HashSet::new();
        for entry in entries {
            let (Some(project), Some(reference), Some(task)) = (word(entry, "project"), word(entry, "ref"), word(entry, "task")) else {
                return Some("invalid lane-order branch identity/binding");
            };
            if !reference.starts_with(LANE_REFS) || reference == LANE_REFS || record::row_id(task).as_deref() != Some(task) {
                return Some("invalid lane-order ref/task binding");
            }
            if !seen.insert((project, reference)) {
                return Some("duplicate lane-order branch identity");
            }
            if !provenance.contains_key(project) {
                return Some("lane-order branch has no project provenance");
            }
        }
    }
    None
}

impl Source<'_> {
    fn order_path(&self) -> PathBuf {
        self.root().join("lanes-order.jsonl")
    }

    fn latest(&self, path: &Path) -> (Option<Value>, Option<String>, Value) {
        use std::os::unix::fs::FileExt;
        let file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (None, None, json!({"present": false, "bytes_read": 0, "durability": "not-attested"}))
            }
            Err(e) => return (None, Some(text::strerror(&e)), Value::Null),
        };
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let count = size.min(2 * self.st.ledger.max_row_bytes as u64 + 1);
        let mut data = vec![0u8; count as usize];
        let got = file.read_at(&mut data, size - count).unwrap_or(0);
        data.truncate(got);
        let observation = json!({"present": true, "bytes_read": data.len(), "durability": "not-attested", "historical_validation": false});
        let Some(end) = data.iter().rposition(|b| *b == b'\n') else {
            let why = (size != count).then(|| "latest current record is outside the bounded suffix".to_owned());
            return (None, why, observation);
        };
        let begin = data[..end].iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        if begin == 0 && size != count {
            return (None, Some("latest current record is outside the bounded suffix".into()), observation);
        }
        match fleetd_infra::json::decode::<Value>(&data[begin..end]) {
            Ok(row) if row.is_object() => (Some(row), None, observation),
            Ok(_) => (None, Some("latest current record is not an object".into()), observation),
            Err(_) => (None, Some("latest current lane-order record is malformed".into()), observation),
        }
    }

    fn order(&self, path: &Path) -> Order {
        let actors = match self.actors() {
            Ok(a) => a,
            Err(why) => return Order { record: None, why: Some(format!("lane-order actor identities UNKNOWN: {why}")), observation: Value::Null, actors: None },
        };
        let (row, mut why, observation) = self.latest(path);
        if let (Some(row), None) = (&row, &why) {
            why = order_problem(row, &actors).map(str::to_owned);
        }
        Order { record: if why.is_some() { None } else { row }, why, observation, actors: Some(actors) }
    }

    fn apply_orders(&self, board: &mut Board) {
        let order = self.order(&self.order_path());
        let revision = match (&order.record, &order.why) {
            (Some(r), _) => r["revision"].clone(),
            (None, Some(_)) => Value::Null,
            (None, None) => json!(0),
        };
        board.ordering = json!({"revision": revision, "unavailable": order.why, "observation": order.observation, "meaning": ORDER_MEANING});
        if let Some(why) = &order.why {
            board.unavailable.push(format!("lane order unreadable: {why}"));
        }
        let empty = json!({});
        for seat in &mut board.seats {
            let state = seat.seat.as_ref().and_then(|s| order.record.as_ref().map(|r| &r["orders"][s.as_str()])).unwrap_or(&empty);
            let (mut remaining, mut chosen, mut stale) = (std::mem::take(&mut seat.lanes), Vec::new(), 0);
            for entry in state["entries"].as_array().into_iter().flatten() {
                let proof = &state["provenance"][entry["project"].as_str().unwrap_or("")];
                let target = seat.seat.as_deref().unwrap_or("");
                let found = remaining.iter().position(|r| {
                    seat.rostered == json!(true) && r.eligible() && &r.entry() == entry && applicable(proof, target, order.actors.as_ref())
                });
                let Some(at) = found else {
                    stale += 1;
                    continue;
                };
                let mut found = remaining.remove(at);
                found.order_source = "authored-preference";
                found.order = Some(json!({"order_actor": proof["by"], "order_actor_id": proof["actor_id"], "order_revision": proof["revision"], "order_scope": proof["scope"]}));
                chosen.push(found);
            }
            chosen.extend(remaining);
            seat.lanes = chosen;
            seat.inapplicable = Some(stale);
        }
    }
}

fn applicable(proof: &Value, target: &str, actors: Option<&Value>) -> bool {
    if proof["scope"]["kind"] != "seat" {
        return true;
    }
    let Some(actors) = actors else { return false };
    let id = proof["actor_id"].as_str().unwrap_or("");
    let actor = &actors["actors"][id];
    let bound = |n: &str| actors["by_name"][n.to_lowercase().as_str()].as_str() == Some(id);
    actor.is_object() && !truthy(&actor["retired"]) && bound(proof["by"].as_str().unwrap_or("")) && bound(target)
}

/// What a set did.
struct Set {
    changed: bool,
    revision: u64,
    target: String,
    bytes: usize,
}

impl Source<'_> {
    fn scope(&self, actor_id: &str, target: &str, projects: &BTreeSet<String>, actors: &Value, population: &Map<String, Value>) -> Result<Value, String> {
        let granted = |name: &str| actors["by_name"][name.to_lowercase().as_str()].as_str() == Some(actor_id);
        if granted(target) {
            return Ok(json!({"kind": "seat"}));
        }
        if self.st.lanes.order_writers.iter().any(|w| granted(w)) {
            return Ok(json!({"kind": "fleet"}));
        }
        let allowed: Vec<&String> = projects.iter().filter(|p| self.lead(p, population).is_some_and(|l| granted(&l))).collect();
        if allowed.is_empty() {
            return Err("actor may order only its own seat, its authored lead projects, or an explicit fleet grant".into());
        }
        Ok(json!({"kind": "projects", "projects": allowed}))
    }

    fn set_order(&mut self, caller: &str, target: &str, tokens: &[String]) -> Result<Set, String> {
        let path = self.order_path();
        let bounds = crate::ledger::Bounds { lock_wait: self.st.lanes.order_lock_timeout, ..self.st.ledger };
        let mut ledger = crate::ledger::Ledger::open(path.clone(), bounds).map_err(|f| fault(&path, f))?;
        let _held = ledger.lock().map_err(|f| match f {
            crate::ledger::Fault::Busy => "lane-order writer lock unavailable: another writer holds it".to_owned(),
            other => fault(&path, other),
        })?;
        if !seat_ok(target) {
            return Err("lane-order target must be a nonempty canonical seat".into());
        }
        let model = self.snapshot(None, true, false);
        if !model.unavailable.is_empty() {
            return Err(format!("current lane authority unavailable: {}", model.unavailable.join("; ")));
        }
        let targets: Vec<&Seat> = model.seats.iter().filter(|s| s.rostered == json!(true) && s.seat.as_ref().is_some_and(|n| n.to_lowercase() == target.to_lowercase())).collect();
        if targets.len() != 1 {
            return Err("target is not one current canonical rostered seat".into());
        }
        let target = targets[0].seat.clone().unwrap_or_default();
        let rows: Vec<&Lane> = targets[0].lanes.iter().filter(|r| r.eligible()).collect();
        let order = self.order(&path);
        if let Some(why) = order.why {
            return Err(format!("lane order unreadable: {why}"));
        }
        let actors = order.actors.unwrap_or_default();
        let actor_id = actors["by_name"][caller.to_lowercase().as_str()].as_str().unwrap_or("").to_owned();
        let actor = &actors["actors"][actor_id.as_str()];
        if actor_id.is_empty() || !actor.is_object() || truthy(&actor["retired"]) {
            return Err(format!("set lane order: {caller} has no current actor identity"));
        }
        let mut orders = order.record.as_ref().and_then(|r| r["orders"].as_object().cloned()).unwrap_or_default();
        let old = orders.get(&target).cloned().unwrap_or_else(|| json!({"entries": [], "provenance": {}}));
        let old_entries = old["entries"].as_array().cloned().unwrap_or_default();
        let old_provenance = old["provenance"].as_object().cloned().unwrap_or_default();
        let mut projects: BTreeSet<String> = rows.iter().map(|r| r.project.clone()).collect();
        projects.extend(old_provenance.keys().cloned());
        let population = self.projects()?;
        let scope = self.scope(&actor_id, &target, &projects, &actors, &population)?;
        let selected = resolve(tokens, &rows, &scope)?;
        let allowed: BTreeSet<String> = match scope["projects"].as_array() {
            Some(p) if !p.is_empty() => p.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            _ => projects.clone(),
        };
        let merged: Vec<Value> = if scope["kind"] == "projects" {
            let mut todo = selected.into_iter();
            let mut merged = Vec::new();
            for entry in &old_entries {
                if allowed.contains(entry["project"].as_str().unwrap_or("")) {
                    merged.extend(todo.next());
                } else {
                    merged.push(entry.clone());
                }
            }
            merged.extend(todo);
            merged
        } else {
            selected
        };
        let revision = order.record.as_ref().and_then(|r| r["revision"].as_u64()).unwrap_or(0);
        if merged == old_entries {
            return Ok(Set { changed: false, revision, target, bytes: 0 });
        }
        let revision = revision + 1;
        let proof = json!({"by": actor["canonical_name"], "actor_id": actor_id, "revision": revision, "ts": now(), "scope": scope});
        let holds = |p: &str| merged.iter().any(|e| e["project"] == p);
        let mut provenance: Map<String, Value> = old_provenance.into_iter().filter(|(p, _)| !allowed.contains(p) && holds(p)).collect();
        provenance.extend(allowed.iter().filter(|p| holds(p)).map(|p| (p.clone(), proof.clone())));
        orders.insert(target.clone(), json!({"entries": merged, "provenance": provenance}));
        let mut event = proof.as_object().cloned().unwrap_or_default();
        event.insert("v".into(), json!(SCHEMA));
        event.insert("event".into(), json!("lanes_order"));
        event.insert("id".into(), json!(uuid()?));
        event.insert("target".into(), json!(target));
        event.insert("orders".into(), Value::Object(orders));
        let bytes = fleetd_infra::json::encode(&event).map_err(|e| e.to_string())?.len() + 1;
        ledger.append(&event).map_err(|_| format!("the lane-order event ({bytes} bytes) was not appended"))?;
        Ok(Set { changed: true, revision, target, bytes })
    }
}

fn fault(path: &Path, f: crate::ledger::Fault) -> String {
    format!("{}: {f:?}", path.display())
}

fn uuid() -> Result<String, String> {
    let mut b = fleetd_infra::crypto::random_bytes::<16>().map_err(|e| e.to_string())?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(fleetd_infra::crypto::hex_encode(&b))
}

fn resolve(tokens: &[String], rows: &[&Lane], scope: &Value) -> Result<Vec<Value>, String> {
    let (mut selected, mut seen) = (Vec::new(), HashSet::new());
    for token in tokens {
        let matches: Vec<&&Lane> = if let Some(n) = token.strip_prefix("task/") {
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) || record::normalize_id(token).as_deref() != Some(token.as_str()) {
                return Err("order shorthand must be canonical task/N".into());
            }
            rows.iter().filter(|r| r.task.as_deref() == Some(token.as_str())).collect()
        } else {
            let (project, branch) = token.split_once(':').map_or((None, token.as_str()), |(p, b)| (Some(p), b));
            let reference = if branch.starts_with("refs/heads/") { branch.to_owned() } else { format!("refs/heads/{branch}") };
            rows.iter().filter(|r| r.entry()["ref"] == reference.as_str() && project.is_none_or(|p| r.project == p)).collect()
        };
        if matches.len() != 1 {
            let mut alternatives: Vec<String> = matches.iter().map(|r| format!("{}:{}", r.project, r.entry()["ref"].as_str().unwrap_or(""))).collect();
            alternatives.sort();
            let tail = if alternatives.is_empty() { String::new() } else { format!("; choose a full branch identity: {}", alternatives.join(", ")) };
            return Err(format!("order token {} is unknown, corrected, ineligible or ambiguous{tail}", text::repr(token)));
        }
        let entry = matches[0].entry();
        let project = entry["project"].as_str().unwrap_or("").to_owned();
        if scope["kind"] == "projects" && !scope["projects"].as_array().is_some_and(|p| p.iter().any(|p| p == project.as_str())) {
            return Err(format!("order token {} is outside the actor's authored project scope", text::repr(token)));
        }
        if !seen.insert((project, entry["ref"].as_str().unwrap_or("").to_owned())) {
            return Err("duplicate order branch identity".into());
        }
        selected.push(entry);
    }
    Ok(selected)
}

// ---- check: is a row's work ALREADY ON MAIN? -----------------------------------------------------------------------

fn check_line(target: &str, answer: &str, detail: Option<&str>) -> String {
    match detail {
        None => format!("fleet lanes check {target}: {answer}"),
        Some(d) => format!("fleet lanes check {target}: {answer} - {d}"),
    }
}

enum Grade {
    Ancestor,
    NotAncestor,
    Unknown,
}

impl Source<'_> {
    fn check_sources(&self, project: Option<&str>) -> Result<Roots, String> {
        let population = self.projects()?;
        let known = |p: &str| population.iter().any(|(key, rec)| {
            key == p || rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).is_some_and(|n| n == p)
        });
        if let Some(p) = project.filter(|p| !known(p)) {
            return Err(format!("project {} is not registered; `fleet projects list` names them", text::repr(p)));
        }
        let (mut roots, mut missing) = (Vec::new(), Vec::new());
        for (key, rec) in &population {
            if !rec.is_object() || truthy(&rec["retired"]) || !matches!(rec.get("kind"), None | Some(Value::Null)) && rec["kind"] != "git" {
                continue;
            }
            let name = rec.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(key).to_owned();
            if project.is_some_and(|p| key != p && name != p) {
                continue;
            }
            match rec.get("path").and_then(Value::as_str).filter(|p| !p.is_empty() && Path::new(p).is_dir()) {
                Some(root) => roots.push((name, PathBuf::from(root))),
                None => missing.push(name),
            }
        }
        Ok((roots, missing))
    }

    /// The project a task row's own record names, when the ledger reads and the row carries one.
    fn row_project(&self, tid: &str) -> Option<String> {
        let known = self.tasks().ok()?;
        let holder = record::s(known.get(tid)?, "project");
        if holder.is_empty() {
            return None;
        }
        Some(crate::custodyserve::Today::of(self.root()).name(holder).to_owned())
    }

    /// One commit graded against one root's trunk: the same ancestry read `check_commit` runs per root, shared so the
    /// row path's branch fallback proves landedness the one way. `Ok(None)` when the root does not hold the commit at
    /// all (a shape `cat-file -e <sha>^{commit}` rejects); a read that failed is `Grade::Unknown` carrying its why.
    fn grade_in_root(&mut self, root: &Path, sha: &str) -> Result<Option<Graded>, Expired> {
        let budget = Budget::new(self.st);
        let dot = root.join(".git");
        let kept = dot.is_dir().then_some(dot.as_path());
        let got = self.git(root, kept, &budget, &["cat-file", "-e", &format!("{sha}^{{commit}}")])?;
        if !got.ok() {
            return Ok(None);
        }
        let common = match self.git(root, None, &budget, &["rev-parse", "--path-format=absolute", "--git-common-dir"])? {
            r if r.ok() => PathBuf::from(r.out),
            r => return Ok(Some((None, Grade::Unknown, Some(r.err)))),
        };
        let (trunk, mut why) = self.trunk(root, &common, &budget)?;
        let mut verdict = Grade::Unknown;
        if let Some(tip) = trunk["tip"].as_str() {
            let ran = self.git(root, Some(&common), &budget, &["merge-base", "--is-ancestor", sha, tip])?;
            verdict = match ran.code {
                0 => Grade::Ancestor,
                1 => Grade::NotAncestor,
                _ => {
                    why = Some(if ran.err.is_empty() { "ancestry unreadable".into() } else { ran.err });
                    Grade::Unknown
                }
            };
        }
        Ok(Some((trunk["ref"].as_str().map(str::to_owned), verdict, why)))
    }

    /// A row whose integration state did not read (`state` is None, the bulk `--merged` inventory failed or its
    /// endpoint moved) resolved from the BRANCH before answering UNKNOWN: a tip the trunk proves an ancestor is
    /// landed (rc 0); a tip it proves is not is open (rc 1); only when no readable trunk can grade it is it UNKNOWN
    /// (rc `UNKNOWN_RC`). This narrows UNKNOWN, never deletes it: a source that did not read still never proves a NO.
    fn check_row_by_branch(&mut self, tid: &str, row: &Lane, project: Option<&str>) -> (String, i32) {
        let branch = &row.branch;
        let tip = &row.tip;
        let short = crate::resident::short12(tip);
        let (roots, missing) = match self.check_sources(project) {
            Ok(got) => got,
            Err(why) => {
                return (
                    check_line(tid, LANDED_UNKNOWN, Some(&format!("{branch} names this row but its integration state is missing (tip {short}); the branch could not be graded: {why}"))),
                    UNKNOWN_RC,
                );
            }
        };
        let mut graded: Vec<(String, Option<String>, Grade, Option<String>)> = Vec::new();
        for (name, root) in &roots {
            match self.grade_in_root(root, tip) {
                Ok(None) => {}
                Ok(Some((reference, verdict, why))) => graded.push((name.clone(), reference, verdict, why)),
                Err(Expired) => graded.push((name.clone(), None, Grade::Unknown, Some(DEADLINE.into()))),
            }
        }
        if graded.iter().any(|g| matches!(g.2, Grade::Ancestor)) {
            let detail = format!("already on main via {branch} (tip {short}; merge-base --is-ancestor)");
            return (check_line(tid, &detail, None), 0);
        }
        if !graded.is_empty() && missing.is_empty() && graded.iter().all(|g| matches!(g.2, Grade::NotAncestor)) {
            let behind = self.behind_count(graded[0].0.as_str(), &roots, tip);
            let tail = behind.map(|n| format!(", {n} behind")).unwrap_or_default();
            let detail = format!("{branch} is on this row but not integrated (tip {short}{tail}); nothing known to be landed");
            return (check_line(tid, &detail, None), 1);
        }
        let mut reasons: Vec<String> = graded
            .iter()
            .filter(|g| !matches!(g.2, Grade::NotAncestor))
            .map(|(name, _, _, why)| format!("{name}: {}", why.as_deref().filter(|w| !w.is_empty()).unwrap_or("ancestry unreadable")))
            .collect();
        reasons.extend(missing.iter().map(|name| format!("{name}: registered project source unavailable on this host")));
        if reasons.is_empty() {
            reasons.push("no registered trunk could grade the branch".into());
        }
        let answer = format!(
            "{LANDED_UNKNOWN} - {branch} names this row but its integration state is missing (tip {short}), and its branch could not be graded: {}",
            reasons.join("; ")
        );
        (check_line(tid, &answer, None), UNKNOWN_RC)
    }

    /// The commits the trunk has that a lane tip lacks, over the named root that holds the tip and a trunk: what a
    /// branch-first "open" answer shows beside the sha. None when git cannot count it (a read did not answer).
    fn behind_count(&mut self, name: &str, roots: &[(String, PathBuf)], tip: &str) -> Option<usize> {
        let root = roots.iter().find(|(n, _)| n == name).map(|(_, r)| r.clone())?;
        let budget = Budget::new(self.st);
        let dot = root.join(".git");
        let kept = dot.is_dir().then_some(dot.as_path());
        let common = match self.git(&root, kept, &budget, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).ok()? {
            r if r.ok() => PathBuf::from(r.out),
            _ => return None,
        };
        let (trunk, _) = self.trunk(&root, &common, &budget).ok()?;
        let trunk_tip = trunk["tip"].as_str()?;
        let n = fleetd_infra::revlist_cache::count_one_way(&common, tip, trunk_tip, || {
            let ran = self.git(&root, Some(&common), &budget, &["rev-list", "--count", &format!("{tip}..{trunk_tip}")]).map_err(|_| "git rev-list failed".to_owned())?;
            ran.ok().then(|| ran.out.trim().parse::<u64>().ok()).flatten().ok_or_else(|| "git rev-list failed".to_owned())
        })
        .ok()?;
        usize::try_from(n).ok()
    }

    fn check_commit(&mut self, sha: &str, project: Option<&str>) -> (String, i32) {
        let (roots, missing) = match self.check_sources(project) {
            Ok(got) => got,
            Err(why) => return (check_line(sha, LANDED_UNKNOWN, Some(&why)), UNKNOWN_RC),
        };
        if roots.is_empty() {
            let named = if missing.is_empty() { "no project".to_owned() } else { missing.join("; ") };
            return (check_line(sha, LANDED_UNKNOWN, Some(&format!("{named}; no readable trunk here"))), UNKNOWN_RC);
        }
        let mut graded: Vec<(String, Option<String>, Grade, Option<String>)> = Vec::new();
        for (name, root) in &roots {
            match self.grade_in_root(root, sha) {
                Ok(None) => {}
                Ok(Some((reference, verdict, why))) => graded.push((name.clone(), reference, verdict, why)),
                Err(Expired) => graded.push((name.clone(), None, Grade::Unknown, Some(DEADLINE.into()))),
            }
        }
        if let Some((name, reference, _, _)) = graded.iter().find(|g| matches!(g.2, Grade::Ancestor)) {
            let detail = format!("already on main of {name} ({}; merge-base --is-ancestor)", reference.as_deref().unwrap_or("None"));
            return (check_line(sha, LANDED, Some(&detail)), 0);
        }
        if !graded.is_empty() && missing.is_empty() && graded.iter().all(|g| matches!(g.2, Grade::NotAncestor)) {
            let (name, reference, _, _) = &graded[0];
            let detail = format!("not an ancestor of {} in {name}", reference.as_deref().unwrap_or("None"));
            return (check_line(sha, NOT_LANDED, Some(&detail)), 1);
        }
        if graded.is_empty() {
            let tail = if missing.is_empty() { String::new() } else { format!("; {} could not be opened", missing.join(", ")) };
            return (check_line(sha, LANDED_UNKNOWN, Some(&format!("commit {sha} is unreadable in every registered project{tail}"))), UNKNOWN_RC);
        }
        let mut reasons: Vec<String> = graded
            .iter()
            .filter(|g| !matches!(g.2, Grade::NotAncestor))
            .map(|(name, _, _, why)| format!("{name}: {}", why.as_deref().filter(|w| !w.is_empty()).unwrap_or("ancestry unreadable")))
            .collect();
        reasons.extend(missing.iter().map(|name| format!("{name}: registered project source unavailable on this host")));
        (check_line(sha, LANDED_UNKNOWN, Some(&reasons.join("; "))), UNKNOWN_RC)
    }

    fn check_task(&mut self, tid: &str, project: Option<&str>) -> (String, i32) {
        let held = project.map(str::to_owned).or_else(|| self.row_project(tid));
        let project = held.as_deref();
        let data = self.snapshot(project, true, true);
        let rows: Vec<&Lane> = data.seats.iter().flat_map(|s| &s.lanes).filter(|r| r.task.as_deref() == Some(tid)).collect();
        let landed: Vec<&&Lane> = rows.iter().filter(|r| r.state == Some("integrated")).collect();
        if let Some(row) = landed.first() {
            let more = if landed.len() > 1 { format!("; {} more on this row", landed.len() - 1) } else { String::new() };
            return (check_line(tid, &format!("already on main via {} (tip {}, state integrated{more})", row.branch, crate::resident::short12(&row.tip)), None), 0);
        }
        if let Some(row) = rows.iter().find(|r| r.state.is_none()) {
            // The bulk `--merged` inventory did not answer (or its endpoint moved) for this row: resolve landedness
            // from the BRANCH before answering UNKNOWN. A cleaned-up lane with no worktree whose branch is on main
            // reads landed, not UNKNOWN; UNKNOWN is left only for a branch no readable trunk can grade.
            let row: &Lane = row;
            return self.check_row_by_branch(tid, row, project);
        }
        if let Some(row) = rows.iter().find(|r| r.state != Some("unintegrated")) {
            let answer = format!(
                "{LANDED_UNKNOWN} - {} names this row but its integration state is {} (tip {}); landedness unknown, never assumed landed or not",
                row.branch,
                row.state.unwrap_or("missing"),
                crate::resident::short12(&row.tip)
            );
            return (check_line(tid, &answer, None), UNKNOWN_RC);
        }
        let (known, task_bad) = match self.tasks() {
            Ok(k) => (k, None),
            Err(why) => (Known::default(), Some(why)),
        };
        let holder = known.get(tid).map(|t| record::s(t, "project").to_owned()).filter(|p| !p.is_empty());
        let mut held_back = data.unavailable.clone();
        if let Some(why) = task_bad {
            held_back.push(format!("task ledger unreadable: {why}"));
        }
        for info in &data.projects {
            if let Some(why) = info["unavailable"].as_str().filter(|w| !w.is_empty()) {
                held_back.push(format!("{}: {why}", info["project"].as_str().unwrap_or("None")));
            }
        }
        if let Some(p) = project.filter(|_| holder.is_none() && data.projects.is_empty()) {
            held_back.push(format!("project {} was not read", text::repr(p)));
        }
        if !held_back.is_empty() {
            return (check_line(tid, &format!("{LANDED_UNKNOWN} - {}", held_back.join("; ")), None), UNKNOWN_RC);
        }
        if let Some(row) = rows.first() {
            let answer = format!("{} is on this row but not integrated (tip {}, state unintegrated); nothing known to be landed", row.branch, crate::resident::short12(&row.tip));
            return (check_line(tid, &answer, None), 1);
        }
        (check_line(tid, "no lane on this row; nothing known to be landed", None), 1)
    }

    fn check(&mut self, target: Option<&str>, project: Option<&str>) -> CliAnswer {
        let token = target.unwrap_or("").trim();
        if token.is_empty() {
            return CliAnswer::refuse(2, "fleet lanes check: no task or commit supplied; see `fleet lanes --help`".into());
        }
        let commit = (7..=64).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if commit && !(token.bytes().all(|b| b.is_ascii_digit()) && token.len() <= 6) {
            let (line, rc) = self.check_commit(token, project);
            return CliAnswer::out(rc, vec![line]);
        }
        let Some(tid) = record::row_id(token) else {
            return CliAnswer::refuse(2, format!("fleet lanes check: {} is neither a task id nor a commit id", text::repr(token)));
        };
        let (line, rc) = self.check_task(&tid, project);
        CliAnswer::out(rc, vec![line])
    }
}

// ---- blame: which lane wrote this line? -------------------------------------------------------------------

/// `git blame --porcelain` for ONE line (`-L n,n`): the header commit (a boundary commit's sha
/// carries git's `^` mark), its author and summary, and the blamed line's own text.
struct BlameLine {
    sha: String,
    author: String,
    summary: String,
    author_time: Option<i64>,
    content: String,
}

/// The porcelain group's commit header and metadata, or None when the output is not the one-group
/// shape a single-line `-L` guarantees.
fn parse_blame_porcelain(out: &str) -> Option<BlameLine> {
    let mut lines = out.lines();
    let head = lines.next()?;
    let sha = head.split_whitespace().next()?.trim_start_matches('^');
    if !full_id(sha) {
        return None;
    }
    let (mut author, mut summary, mut at, mut content) = (String::new(), String::new(), None, String::new());
    for line in lines {
        if let Some(rest) = line.strip_prefix('\t') {
            content = rest.to_owned();
            break;
        }
        if let Some(v) = line.strip_prefix("author ") {
            author = v.to_owned();
        } else if let Some(v) = line.strip_prefix("author-time ") {
            at = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("summary ") {
            summary = v.to_owned();
        }
    }
    Some(BlameLine { sha: sha.to_owned(), author, summary, author_time: at, content })
}

fn blame_cited(name: &str) -> Vec<String> {
    let bytes = name.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut nums = BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        // `t<id>`: a t/T on a word boundary, 4-6 digits, then a non-word.
        if matches!(bytes[i], b't' | b'T') && (i == 0 || !word(bytes[i - 1])) {
            let d0 = i + 1;
            let mut d1 = d0;
            while d1 < bytes.len() && bytes[d1].is_ascii_digit() && d1 - d0 < 6 {
                d1 += 1;
            }
            let digits = d1 - d0;
            if (4..=6).contains(&digits) && (d1 == bytes.len() || !word(bytes[d1])) {
                if let Ok(n) = std::str::from_utf8(&bytes[d0..d0 + digits]).unwrap_or("").parse::<u64>() {
                    nums.insert(n);
                }
                i = d0 + digits;
                continue;
            }
        }
        // `-<id>`: a dash, then 5-6 digits, then a non-word (dates stay 4 digits, so they never cite).
        if bytes[i] == b'-' {
            let d0 = i + 1;
            let mut d1 = d0;
            while d1 < bytes.len() && bytes[d1].is_ascii_digit() && d1 - d0 < 6 {
                d1 += 1;
            }
            let digits = d1 - d0;
            if (5..=6).contains(&digits) && (d1 == bytes.len() || !word(bytes[d1])) {
                if let Ok(n) = std::str::from_utf8(&bytes[d0..d0 + digits]).unwrap_or("").parse::<u64>() {
                    nums.insert(n);
                }
                i = d0 + digits;
                continue;
            }
        }
        i += 1;
    }
    nums.into_iter().map(|n| format!("task/{n}")).collect()
}

/// `refs/heads/lane/x` -> `lane/x`; `refs/remotes/origin/lane/x` -> `lane/x` (the remote's first
/// path component dropped); main, HEAD and the queue's
/// own land-queue/ refs name no lane, and only lane//review/ names are kept.
fn blame_ref_name(reference: &str) -> Option<String> {
    let name = match reference.strip_prefix("refs/heads/") {
        Some(rest) => rest.to_owned(),
        None => reference
            .strip_prefix("refs/remotes/")
            .and_then(|r| r.split_once('/').map(|(_, rest)| rest.to_owned()))?,
    };
    if name == "main" || name == "HEAD" || name.starts_with("land-queue/") {
        return None;
    }
    (name.starts_with("lane/") || name.starts_with("review/")).then_some(name)
}

impl Source<'_> {
/// The first-parent merge on `trunk_tip` that carried `sha` to the trunk: the first commit on the
/// trunk's first-parent line that contains `sha` — its first parent cannot hold `sha` (the search's
/// minimality), so `sha` entered through the second, and `tip` is that second parent, the lane tip
/// the door merged (every lane lands `--no-ff`, so the blamed commit keeps its sha on
/// main). The first-parent chain is linear and its ancestry only grows along it, so binary search
/// over `rev-list --first-parent --reverse` finds the carrier in ~log2(chain) merge-base reads.
/// `--ancestry-path` cannot do this read: it answers empty whenever the chain from `sha` to the
/// trunk crosses a second-parent edge deeper than the carrier's own — which is every blamed line
/// but the lane tip itself. None when the commit reached the trunk any other way (a direct commit,
/// or no merge names it).
fn land_merge(&mut self, root: &Path, sha: &str, trunk_tip: &str, budget: &Budget) -> Result<Option<(String, String)>, Expired> {
    let got = self.git(root, None, budget, &["rev-list", "--first-parent", "--reverse", trunk_tip])?;
    if !got.ok() {
        return Ok(None);
    }
    let chain: Vec<&str> = got.out.lines().map(str::trim).filter(|l| full_id(l)).collect();
    let mut lo = 0usize;
    let mut hi = chain.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let anc = self.git(root, None, budget, &["merge-base", "--is-ancestor", sha, chain[mid]])?;
        match anc.code {
            0 => hi = mid,
            1 => lo = mid + 1,
            _ => return Ok(None),
        }
    }
    let Some(&carrier) = chain.get(lo) else {
        return Ok(None);
    };
    if carrier == sha {
        return Ok(None); // the blamed commit sits on the trunk line itself: no merge carried it
    }
    let parents = self.git(root, None, budget, &["show", "-s", "--format=%P", carrier])?;
    if !parents.ok() {
        return Ok(None);
    }
    let mut ps = parents.out.split_whitespace();
    let (Some(first), Some(second)) = (ps.next(), ps.next()) else {
        return Ok(None); // the trunk gained it without a merge (a direct commit, or a fast-forward)
    };
    let in_second = self.git(root, None, budget, &["merge-base", "--is-ancestor", sha, second])?;
    if in_second.code != 0 {
        return Ok(None);
    }
    let in_first = self.git(root, None, budget, &["merge-base", "--is-ancestor", sha, first])?;
    if in_first.code != 1 {
        return Ok(None);
    }
    Ok(Some((carrier.to_owned(), second.to_owned())))
}

/// For one blamed commit, the lane//review/ branch that wrote it — a
/// branch pointing AT it first (local before remote), else the one whose own first-parent line
/// holds it (a branch that only merged it in — a lane that merged main after the land — holds it
/// off its own line and names nothing). Lane before review; several holders or a walk that does not
/// read is UNKNOWN with the holders named, never a guess.
fn lane_holding(&mut self, root: &Path, sha: &str, budget: &Budget) -> Result<Value, Expired> {
    let at = self.git(
        root,
        None,
        budget,
        &["for-each-ref", "--points-at", sha, "--format=%(refname)", "refs/heads", "refs/remotes"],
    )?;
    if !at.ok() {
        let why = if at.err.is_empty() { format!("rc {}", at.code) } else { at.err };
        return Ok(json!({"branch": Value::Null, "via": Value::Null, "holders": [], "why": format!("branch tips unreadable: {why}")}));
    }
    let (mut local, mut remote) = (Vec::new(), Vec::new());
    for line in at.out.lines() {
        let reference = line.trim();
        let Some(name) = blame_ref_name(reference) else { continue };
        (if reference.starts_with("refs/remotes/") { &mut remote } else { &mut local }).push(name);
    }
    local.sort();
    local.dedup();
    remote.sort();
    remote.dedup();
    let at_names: BTreeSet<String> = local.iter().chain(remote.iter()).cloned().collect();
    if at_names.len() == 1 {
        let only = at_names.iter().next().cloned().unwrap_or_default();
        return Ok(json!({"branch": only, "via": "tip", "holders": [only], "why": Value::Null}));
    }
    let cont = self.git(
        root,
        None,
        budget,
        &["for-each-ref", "--contains", sha, "--format=%(objectname) %(refname)", "refs/heads", "refs/remotes"],
    )?;
    if !cont.ok() {
        let why = if cont.err.is_empty() { format!("rc {}", cont.code) } else { cont.err };
        return Ok(json!({"branch": Value::Null, "via": Value::Null, "holders": at_names, "why": format!("containing branches unreadable: {why}")}));
    }
    // One entry per REF, not per oid: two lane branches can point at the same commit and both name
    // themselves (the stacked-lane case), so the name rides beside its oid through the walk.
    let (mut heads, mut pairs) = (Vec::new(), Vec::new());
    for line in cont.out.lines() {
        let Some((oid, reference)) = line.split_once(' ') else { continue };
        let Some(name) = blame_ref_name(reference.trim()) else { continue };
        if !full_id(oid) {
            continue;
        }
        heads.push(oid.to_owned());
        pairs.push((oid.to_owned(), name));
    }
    if heads.is_empty() {
        return Ok(json!({"branch": Value::Null, "via": Value::Null, "holders": at_names, "why": format!("no lane//review/ ref contains {}", crate::resident::short12(sha))}));
    }
    // One bounded walk across all candidate heads, marking descendants in parent-before-child order
    // and following only the first parent (the same read ticket_lane makes, capped the same way).
    heads.sort();
    heads.dedup();
    let input = format!("{}\n", heads.join("\n"));
    let git = Git { timeout: budget.left()? };
    let ran = git.call(
        root,
        &["rev-list", "--stdin", "--first-parent", "--parents", "--topo-order", "--reverse", "--max-count=4097", &format!("^{sha}")],
        How { stdin: Some(input.as_bytes()), read: true, ..How::default() },
    );
    if !ran.ok() {
        let why = if ran.err.is_empty() { format!("rc {}", ran.code) } else { ran.err };
        return Ok(json!({"branch": Value::Null, "via": Value::Null, "holders": at_names, "why": format!("first-parent history unreadable: {why}")}));
    }
    let mut own: HashSet<String> = [sha.to_owned()].into_iter().collect();
    let mut lines = 0usize;
    for line in ran.out.lines() {
        lines += 1;
        if lines > 4096 {
            return Ok(json!({"branch": Value::Null, "via": Value::Null, "holders": at_names, "why": format!("{}'s first-parent history is too deep to prove a lane", crate::resident::short12(sha))}));
        }
        let mut fields = line.split(' ');
        let (Some(id), Some(parent)) = (fields.next(), fields.next()) else { continue };
        if own.contains(parent) {
            own.insert(id.to_owned());
        }
    }
    let mut lanes: BTreeSet<String> = BTreeSet::new();
    let mut reviews: BTreeSet<String> = BTreeSet::new();
    for (oid, name) in &pairs {
        if !own.contains(oid) {
            continue;
        }
        if name.starts_with("lane/") {
            lanes.insert(name.clone());
        } else {
            reviews.insert(name.clone());
        }
    }
    let holders: Vec<String> = lanes.iter().chain(reviews.iter()).cloned().collect();
    if lanes.len() == 1 {
        let only = lanes.iter().next().cloned().unwrap_or_default();
        return Ok(json!({"branch": only, "via": "first-parent", "holders": holders, "why": Value::Null}));
    }
    if lanes.is_empty() && reviews.len() == 1 {
        let only = reviews.iter().next().cloned().unwrap_or_default();
        return Ok(json!({"branch": only, "via": "first-parent", "holders": holders, "why": Value::Null}));
    }
    let why = if holders.is_empty() {
        format!("no lane//review/ branch holds {} on its own first-parent line", crate::resident::short12(sha))
    } else {
        format!("{} is on the own line of several branches ({}); the land record or the lane's task binding names the writer", crate::resident::short12(sha), holders.join(", "))
    };
    Ok(json!({"branch": Value::Null, "via": Value::Null, "holders": holders, "why": why}))
}
}

impl Source<'_> {
    /// `fleet lanes blame PATH LINE`: `git blame` the one line at REV (the project's trunk tip when
    /// --rev is absent), then join the blamed commit to the lane that wrote it (the land door's
    /// landing log first, the branch's own first-parent line next), that lane's task
    /// (the same record binding and name citation `fleet lanes` joins), and the land receipt (the
    /// first-parent merge that carried it plus the landing log's row at its tip). Read-only.
    #[allow(clippy::too_many_arguments)] // the read's own inputs, each named once
    fn blame_project(
        &mut self,
        name: &str,
        root: &Path,
        path: &str,
        line: u64,
        span: &str,
        rev: Option<&str>,
        known: &Known,
        task_bad: Option<&str>,
        skipped: &mut Vec<String>,
    ) -> Result<Option<Value>, Expired> {
        let budget = Budget::new(self.st);
        let got = self.git(root, None, &budget, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        if !got.ok() {
            skipped.push(format!("{name}: git common dir unreadable ({})", if got.err.is_empty() { got.code.to_string() } else { got.err }));
            return Ok(None);
        }
        let common = PathBuf::from(got.out);
        let main = match common.file_name() {
            Some(n) if n == ".git" => common.parent().unwrap_or(root).to_path_buf(),
            _ => root.to_path_buf(),
        };
        let (trunk, _) = self.trunk(root, &common, &budget)?;
        let trunk_tip = trunk["tip"].as_str().map(str::to_owned);
        let blame_rev = rev.map(str::to_owned).or_else(|| trunk_tip.clone());
        let Some(blame_rev) = blame_rev else {
            skipped.push(format!("{name}: no readable trunk and no --rev"));
            return Ok(None);
        };
        // A --rev that names no commit in this project cannot be blamed: the UNKNOWN names the rev
        // itself, the way `check` names an unreadable commit, not only inside git's fatal line.
        if let Some(r) = rev {
            let commit = format!("{r}^{{commit}}");
            let probe = self.git(root, None, &budget, &["rev-parse", "--verify", "--quiet", &commit])?;
            if !probe.ok() {
                skipped.push(format!("{name}: --rev {} does not resolve to a commit in this project", text::repr(r)));
                return Ok(None);
            }
        }
        let blame_args = ["blame", "--porcelain", "-L", span, blame_rev.as_str(), "--", path];
        let got = self.git(root, None, &budget, &blame_args)?;
        if !got.ok() {
            skipped.push(format!("{name}: {}", if got.err.is_empty() { "git blame failed".to_owned() } else { got.err }));
            return Ok(None);
        }
        let Some(bl) = parse_blame_porcelain(&got.out) else {
            skipped.push(format!("{name}: blame output unreadable"));
            return Ok(None);
        };
        let mut out = json!({
            "project": name, "path": path, "line": line, "rev": blame_rev,
            "commit": {"sha": bl.sha, "author": bl.author, "author_time": bl.author_time,
                       "summary": bl.summary, "content": bl.content},
        });
        // The land receipt first: the trunk merge that carried the commit, then the landing log's row
        // at its second parent — which also names the lane the door recorded.
        let mut land = json!({"trunk": trunk["ref"], "trunk_tip": trunk_tip, "on_trunk": Value::Null});
        let (mut lane_name, mut lane_via, mut lane_git) = (None, None, Value::Null);
        if let Some(tip) = trunk_tip.as_deref().filter(|t| full_id(t)) {
            let anc = self.git(root, None, &budget, &["merge-base", "--is-ancestor", &bl.sha, tip])?;
            land["on_trunk"] = match anc.code {
                0 => json!(true),
                1 => json!(false),
                _ => Value::Null,
            };
            if anc.code == 0 {
                match self.land_merge(root, &bl.sha, tip, &budget)? {
                    Some((merge, merged_tip)) => {
                        land["merge"] = json!(merge);
                        land["tip"] = json!(merged_tip);
                        if let Some(run) = crate::workgc::land_of(self.st, &merged_tip) {
                            lane_name = run["lane"].as_str().map(str::to_owned);
                            lane_via = Some("land-run".to_owned());
                            land["land_run"] = run;
                        }
                    }
                    None => land["why"] = json!(format!("no first-parent merge on {} carries it", trunk["ref"].as_str().unwrap_or("the trunk"))),
                }
            } else if anc.code == 1 {
                land["why"] = json!(format!("not an ancestor of {}", trunk["ref"].as_str().unwrap_or("the trunk")));
            }
        }
        if lane_name.is_none() {
            lane_git = self.lane_holding(root, &bl.sha, &budget)?;
            lane_name = lane_git["branch"].as_str().map(str::to_owned);
            lane_via = lane_git["via"].as_str().map(str::to_owned);
        }
        out["lane"] = match &lane_name {
            Some(branch) => json!({"branch": branch, "via": lane_via}),
            None => lane_git.clone(),
        };
        // The lane's task, joined the way the board joins it: the branch's stored fabtask record or a
        // task id its name cites, then the task row itself. A ledger or binding that did not read
        // leaves the reason standing instead of a join. When the name cited NOTHING (NO_TASK) the
        // lane convention's own markers (t<id>, a bare 5-6 digit run) get one ledger-verified look —
        // a correction, a contradiction or a stale citation still stands.
        let mut task = Value::Null;
        let mut task_why: Option<String> = task_bad.map(str::to_owned);
        let mut joined: Option<(String, &'static str)> = None;
        if let Some(branch) = lane_name.as_deref() {
            let bare = branch.strip_prefix("lane/").or_else(|| branch.strip_prefix("review/")).unwrap_or(branch);
            let live: HashSet<String> = [bare.to_owned()].into_iter().collect();
            let (records, corrections, binding_bad) = self.bindings(&main, &common, &live, &budget)?;
            let reason = binding_bad.or_else(|| task_bad.map(str::to_owned));
            if let Some(why) = reason {
                task_why = Some(why);
            } else {
                let (tid, via, reason) = join(branch, &records, &corrections, known);
                match tid {
                    Some(t) => joined = Some((t, via.unwrap_or("stored"))),
                    None => {
                        if reason.as_deref() == Some(NO_TASK) {
                            let cands: Vec<String> = blame_cited(branch).into_iter().filter(|t| known.contains_key(t)).collect();
                            if cands.len() == 1 {
                                joined = Some((cands.into_iter().next().unwrap_or_default(), "name"));
                            }
                        }
                        if joined.is_none() {
                            task_why = reason;
                        }
                    }
                }
            }
        } else if task_why.is_none() {
            task_why = lane_git["why"].as_str().map(str::to_owned);
        }
        if let Some((t, via)) = joined {
            match known.get(&t) {
                Some(row) => {
                    task = json!({
                        "id": t, "via": via, "status": record::status(row), "state": record::state_word(row),
                        "title": row.get("title").cloned().unwrap_or(Value::Null),
                        "owner": record::owner_of(row), "project": row.get("project").cloned().unwrap_or(Value::Null),
                        "landed": row.get("landed").cloned().unwrap_or(Value::Null),
                    });
                }
                None => task_why = Some(format!("{t} is not in the task ledger")),
            }
        }
        if !task.is_null() {
            out["task"] = task;
        }
        if let Some(why) = task_why {
            out["task_why"] = json!(why);
        }
        out["land"] = land;
        Ok(Some(out))
    }

    /// `fleet lanes blame PATH LINE [--rev REV] [--project NAME]`: every registered project's blame
    /// of the one line, each joined to its lane, task and land receipt. Read-only.
    fn blame(&mut self, path: &str, line: u64, rev: Option<&str>, project: Option<&str>, json_out: bool) -> CliAnswer {
        let span = format!("{line},{line}");
        let (roots, missing) = match self.check_sources(project) {
            Ok(got) => got,
            Err(why) => return CliAnswer::refuse(2, format!("fleet lanes blame: {why}")),
        };
        let (known, task_bad) = match self.tasks() {
            Ok(k) => (k, None),
            Err(why) => (Known::default(), Some(why)),
        };
        let (mut matches, mut skipped) = (Vec::new(), Vec::new());
        for (pname, root) in &roots {
            match self.blame_project(pname, root, path, line, &span, rev, &known, task_bad.as_deref(), &mut skipped) {
                Ok(Some(m)) => matches.push(m),
                Ok(None) => {}
                Err(Expired) => skipped.push(format!("{pname}: {DEADLINE}")),
            }
        }
        skipped.extend(missing.iter().map(|n| format!("{n}: registered project source unavailable on this host")));
        if matches.is_empty() {
            let mut lines = vec![format!("fleet lanes blame {path}:{line}: UNKNOWN - no registered project blamed the line")];
            for why in &skipped {
                lines.push(format!("  {why}"));
            }
            return CliAnswer::out(UNKNOWN_RC, lines);
        }
        let doc = json!({
            "schema": SCHEMA, "path": path, "line": line, "rev": rev, "project": project,
            "matches": matches, "skipped": skipped,
        });
        if json_out {
            return CliAnswer::out(0, vec![fleetd_infra::pyjson::dumps_value(&doc, None, true)]);
        }
        CliAnswer::out(0, render_blame(&doc))
    }
}

/// The blame answer as text: one block per project that blamed the line.
fn render_blame(doc: &Value) -> Vec<String> {
    let path = doc["path"].as_str().unwrap_or("");
    let line = doc["line"].as_u64().unwrap_or(0);
    let rev = doc["rev"].as_str().unwrap_or("trunk");
    let mut lines = Vec::new();
    for m in doc["matches"].as_array().into_iter().flatten() {
        let project = m["project"].as_str().unwrap_or("");
        lines.push(format!("fleet lanes blame {path}:{line} @{} - project {project}", label(rev)));
        let c = &m["commit"];
        lines.push(format!(
            "  {} {} - {}",
            crate::resident::short12(c["sha"].as_str().unwrap_or("")),
            label(c["summary"].as_str().unwrap_or("")),
            label(c["author"].as_str().unwrap_or(""))
        ));
        match m["lane"]["branch"].as_str() {
            Some(branch) => {
                let via = m["lane"]["via"].as_str().unwrap_or("");
                let task = match m.get("task") {
                    Some(t) => format!(
                        " -> {} \"{}\" {} owner {}",
                        t["id"].as_str().unwrap_or(""),
                        label(t["title"].as_str().unwrap_or("")),
                        t["status"].as_str().unwrap_or(""),
                        label(t["owner"].as_str().unwrap_or(""))
                    ),
                    None => format!(" -> task UNKNOWN ({})", label(m["task_why"].as_str().unwrap_or("no task joined"))),
                };
                lines.push(format!("  lane {branch} ({via}){task}"));
            }
            None => {
                let why = m["lane"]["why"].as_str().unwrap_or("no lane names it");
                let holders = m["lane"]["holders"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
                let tail = if holders.is_empty() { String::new() } else { format!("; holders: {holders}") };
                lines.push(format!("  lane UNKNOWN - {}{tail}", label(why)));
                if m.get("task").is_none() {
                    lines.push(format!("  task UNKNOWN ({})", label(m["task_why"].as_str().unwrap_or("no lane, no task"))));
                }
            }
        }
        let land = &m["land"];
        let trunk = land["trunk"].as_str().unwrap_or("trunk");
        match land["on_trunk"].as_bool() {
            Some(true) => {
                let merge = land["merge"].as_str().map(|s| format!("merge {} ", crate::resident::short12(s))).unwrap_or_default();
                let tip = land["tip"].as_str().map(|s| format!("tip {}", crate::resident::short12(s))).unwrap_or_default();
                let run = land["land_run"].as_object().map(|r| {
                    let out = r.get("out").and_then(Value::as_str).map(|s| format!(", taken out again by {}", crate::resident::short12(s))).unwrap_or_default();
                    format!(
                        "; landed by {} at {}{}",
                        label(r["seat"].as_str().unwrap_or("?")),
                        r["at"].as_str().unwrap_or("?"),
                        out
                    )
                });
                let mut receipt = format!("  landed on {trunk}: {merge}{tip}");
                if let Some(run) = run {
                    receipt.push_str(&run);
                }
                lines.push(receipt);
            }
            Some(false) => lines.push(format!("  not on {trunk} ({})", label(land["why"].as_str().unwrap_or("not an ancestor")))),
            _ => lines.push(format!("  land UNKNOWN - {}", label(land["why"].as_str().unwrap_or("the trunk did not grade it")))),
        }
        if let Some(t) = m.get("task").and_then(|t| t["landed"].as_object()).filter(|l| !l.is_empty()) {
            let sha = t["sha"].as_str().map(|s| crate::resident::short12(s).to_owned()).unwrap_or_default();
            lines.push(format!("  task landed record: sha {sha} ts {}", t["ts"].as_str().unwrap_or("?")));
        }
    }
    for why in doc["skipped"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        lines.push(format!("UNKNOWN: {why}"));
    }
    lines
}

// ---- the verb ------------------------------------------------------------------------------------------------------

pub fn writes(words: &[String]) -> bool {
    words.len() > 1 && words[0] == "lanes" && words[1] == "set" && !crate::argv::asks_help(words)
}

pub fn command(tasks: &Tasks, st: &Settings, args: &[String], caller: Option<&str>) -> CliAnswer {
    crate::git::with_scoped_bin(tasks.root(), st.git_bin.as_deref(), || command_inner(tasks, st, args, caller))
}

fn command_inner(tasks: &Tasks, st: &Settings, args: &[String], caller: Option<&str>) -> CliAnswer {
    if crate::argv::asks_help(args) {
        return CliAnswer::out(0, USAGE.split('\n').map(str::to_owned).collect());
    }
    let mut held = match tasks.board.hold_within(crate::settings::BOARD_WARM_WAIT, &format!("fleet lanes for {}", caller.unwrap_or("a caller no seat holds"))) {
        Ok(held) => held,
        Err(held_by) => return CliAnswer::refuse(1, crate::board::warming(crate::settings::BOARD_WARM_WAIT, &held_by, Duration::ZERO)),
    };
    let resident = held.get_or_insert_with(|| crate::board::Resident::new(st));
    let mut source = Source { tasks, st, kept: resident.kept(st), lens: fleetd_store::ProjectLens::new(tasks.root()) };
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.first() == Some(&"set") {
        if args.len() < 2 || args[1..].iter().any(|t| t.starts_with("--")) {
            return CliAnswer::refuse(2, "fleet lanes set: incomplete argument; supply a target seat and optional order tokens".into());
        }
        let Some(caller) = caller.filter(|c| !c.is_empty()) else {
            return CliAnswer::refuse(1, "fleet lanes set: refused - this call carries no seat identity, and only a seat orders lanes".into());
        };
        let tokens: Vec<String> = args[2..].iter().map(|t| t.to_string()).collect();
        return match source.set_order(caller, args[1], &tokens) {
            Err(why) => CliAnswer::refuse(1, format!("fleet lanes set: {}", label(&why))),
            Ok(set) if !set.changed => CliAnswer::out(0, vec![format!(
                "lane order for {}: already at revision {}: {}",
                label(&set.target),
                set.revision,
                "nothing was written and nobody was told"
            )]),
            Ok(set) => CliAnswer::out(0, vec![format!("lane order updated for {} at revision {} ({} bytes)", label(&set.target), set.revision, set.bytes)]),
        };
    }
    if args.first() == Some(&"check") {
        let (mut target, mut project) = (None, None);
        let mut rest = args[1..].iter().peekable();
        while let Some(token) = rest.next() {
            if *token == "--project" && project.is_none() && rest.peek().is_some_and(|n| !n.starts_with('-')) {
                project = rest.next().copied();
            } else if target.is_none() && !token.starts_with('-') {
                target = Some(*token);
            } else {
                return CliAnswer::refuse(2, format!("fleet lanes check: unknown or incomplete argument {}", text::repr(token)));
            }
        }
        return source.check(target, project);
    }
    if args.first() == Some(&"blame") {
        let (mut path, mut line, mut rev, mut project, mut json_out) = (None, None, None, None, false);
        let mut rest = args[1..].iter().peekable();
        while let Some(token) = rest.next() {
            if *token == "--json" && !json_out {
                json_out = true;
            } else if *token == "--rev" && rev.is_none() && rest.peek().is_some_and(|n| !n.starts_with('-')) {
                rev = rest.next().copied();
            } else if *token == "--project" && project.is_none() && rest.peek().is_some_and(|n| !n.starts_with('-')) {
                project = rest.next().copied();
            } else if path.is_none() && !token.starts_with('-') {
                path = Some(*token);
            } else if line.is_none() && !token.starts_with('-') {
                line = Some(*token);
            } else {
                return CliAnswer::refuse(2, format!("fleet lanes blame: unknown or incomplete argument {}", text::repr(token)));
            }
        }
        let (Some(path), Some(line)) = (path, line) else {
            return CliAnswer::refuse(2, "fleet lanes blame: PATH and LINE are required: fleet lanes blame <path> <line> [--rev REV] [--project NAME] [--json]".into());
        };
        let Ok(line) = line.parse::<u64>() else {
            return CliAnswer::refuse(2, format!("fleet lanes blame: LINE is not a line number {}", text::repr(line)));
        };
        if line == 0 {
            return CliAnswer::refuse(2, "fleet lanes blame: lines are 1-based".into());
        }
        if let Some(r) = rev.filter(|r| r.starts_with('-') || r.chars().any(char::is_whitespace)) {
            return CliAnswer::refuse(2, format!("fleet lanes blame: --rev {} is not a revision", text::repr(r)));
        }
        return source.blame(path, line, rev, project, json_out);
    }
    if args.first() == Some(&"read") {
        args.remove(0);
    }
    let (mut project, mut json_out, mut all) = (None, false, false);
    let mut rest = args.iter().peekable();
    while let Some(token) = rest.next() {
        match *token {
            "--json" if !json_out => json_out = true,
            "--all" if !all => all = true,
            "--project" if project.is_none() && rest.peek().is_some_and(|n| !n.starts_with('-')) => project = rest.next().copied(),
            _ => return CliAnswer::refuse(2, format!("fleet lanes: unknown or incomplete argument {}", text::repr(token))),
        }
    }
    let data = source.snapshot(project, all, true);
    let rc = if data.unavailable.is_empty() { 0 } else { 1 };
    if json_out {
        return CliAnswer::out(rc, vec![fleetd_infra::pyjson::dumps_value(&data.value(), None, true)]);
    }
    CliAnswer::out(rc, render(&data))
}

fn render(data: &Board) -> Vec<String> {
    let mut lines = Vec::new();
    for seat in &data.seats {
        if seat.lanes.is_empty() && seat.omitted == 0 {
            continue;
        }
        let omitted = if seat.omitted > 0 { format!(" ({} older non-open lanes omitted; use --all)", seat.omitted) } else { String::new() };
        lines.push(format!("{}:{omitted}", seat.seat.as_deref().map(label).unwrap_or_else(|| "UNASSIGNED".into())));
        for (i, row) in seat.lanes.iter().enumerate() {
            let age = row.age_s.map_or("unknown".to_owned(), |a| format!("{a:.0}s"));
            let reason = row.reason.as_deref().map(|r| format!(" — {}", label(r))).unwrap_or_default();
            lines.push(format!(
                "  {}. {} {} {} {} age {age}{reason}",
                i + 1,
                label(row.task.as_deref().unwrap_or("task UNKNOWN")),
                label(&row.branch),
                row.tip,
                row.state.unwrap_or("unknown")
            ));
        }
    }
    for why in &data.unavailable {
        lines.push(format!("UNKNOWN: {}", label(why)));
    }
    for info in &data.projects {
        if let Some(why) = info["unavailable"].as_str().filter(|w| !w.is_empty()) {
            lines.push(format!("UNKNOWN {}: {}", label(info["project"].as_str().unwrap_or("")), label(why)));
        }
    }
    if data.projects.is_empty() && data.unavailable.is_empty() {
        lines.push("no projects registered; `fleet projects add PATH --apply` registers one".into());
    }
    let count: usize = data.seats.iter().map(|s| s.lanes.len()).sum();
    lines.push(format!("read {count} lanes across {} projects in {:.3}s", data.projects.len(), data.elapsed_s));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_board_reads_task_rows_appended_after_the_record_opened() {
        let root = std::env::temp_dir().join(format!("lanes-fold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), json!({"tasks.fab_home": root.join("fab").to_str().unwrap()}).to_string()).unwrap();
        let tasks = Tasks::open(&root);
        let st = Settings::load(&root).unwrap();
        let mut resident = crate::board::Resident::new(&st);
        let source = Source { tasks: &tasks, st: &st, kept: resident.kept(&st), lens: fleetd_store::ProjectLens::new(&root) };
        assert!(source.tasks().unwrap().is_empty(), "no ledger yet: no task rows");
        let row = json!({"id": "task/101", "title": "alpha work", "kind": "task", "state": "open", "owner": "seat-a",
            "project": "repo", "at": 1_767_225_600.0, "ts": "2026-01-01T00:00:00Z"});
        std::fs::write(root.join("follow.jsonl"), format!("{row}\n")).unwrap();
        let known = source.tasks().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(known.contains_key("task/101"), "the board read the fold from before the append: {:?}", known.keys().collect::<Vec<_>>());
    }

    /// A lane's record may name a routed row by its own id.
    #[test]
    fn a_lane_recorded_on_a_routed_row_is_joined_to_it() {
        let recorded = |id: &str| Records::from([("alpha".to_owned(), BTreeSet::from([id.to_owned()]))]);
        let joined = |id: &str| join("lane/alpha", &recorded(id), &Records::new(), &Known::default());
        assert_eq!(joined("proj/71"), (Some("proj/71".into()), Some("stored"), None));
        assert_eq!(joined("#7").0.as_deref(), Some("task/7"));
        assert!(joined("no id").2.is_some_and(|why| why.contains("is not a task id")));
    }

    /// Ordering a lane recorded on a routed row writes that routed id into `lanes-order.jsonl`, so `order_problem`
    /// must accept canonical routed ids alongside `task/N` rather than poisoning the entire order ledger on the next read.
    #[test]
    fn a_lane_order_accepts_a_routed_row_id() {
        let actors = json!({
            "actors": {"act-1": {"actor_id": "act-1", "canonical_name": "seat-a", "aliases": []}},
            "by_name": {"seat-a": "act-1"}
        });
        let event = |task: &str| {
            let proof = json!({"by": "seat-a", "actor_id": "act-1", "revision": 1, "ts": 100.0, "scope": {"kind": "seat"}});
            json!({
                "v": SCHEMA, "event": "lanes_order", "id": "ev-1", "target": "seat-a",
                "by": "seat-a", "actor_id": "act-1", "revision": 1, "ts": 100.0, "scope": {"kind": "seat"},
                "orders": {
                    "seat-a": {
                        "entries": [{"project": "proj", "ref": "refs/heads/lane/alpha", "task": task}],
                        "provenance": {"proj": proof}
                    }
                }
            })
        };
        assert_eq!(order_problem(&event("proj/71"), &actors), None);
        assert_eq!(order_problem(&event("task/7"), &actors), None);
        assert_eq!(order_problem(&event("#7"), &actors), Some("invalid lane-order ref/task binding"));
        assert_eq!(order_problem(&event("no id"), &actors), Some("invalid lane-order ref/task binding"));
    }

    #[test]
    fn a_lane_cites_the_tasks_its_name_names_word_bounded() {
        assert_eq!(cited("lane/task-101-alpha"), ["task/101"]);
        assert_eq!(cited("lane/task-101-task-102"), ["task/101", "task/102"]);
        assert!(cited("lane/subtask-5").is_empty());
        assert!(cited("lane/task-1234567").is_empty());
        assert_eq!(cited("lane/TASK/7x"), Vec::<String>::new());
        assert_eq!(cited("lane/Task/7"), ["task/7"]);
    }

    #[test]
    fn a_quoted_alternate_unquotes_as_git_reads_it() {
        assert_eq!(unquote(r#""a\tb\101""#).as_deref(), Some("a\tbA"));
        assert_eq!(unquote(r#""open"#), None);
        assert_eq!(unquote(r#""bad\q""#), None);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn check_row_by_branch_handles_short_and_multibyte_utf8_tips() {
        let root = std::env::temp_dir().join(format!("g5-lanes-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), json!({"tasks.fab_home": root.join("fab").to_str().unwrap()}).to_string()).unwrap();
        let tasks = Tasks::open(&root);
        let st = Settings::load(&root).unwrap();
        let mut resident = crate::board::Resident::new(&st);
        let mut source = Source {
            tasks: &tasks,
            st: &st,
            kept: resident.kept(&st),
            lens: fleetd_store::ProjectLens::new(&root),
        };
        let mut row = Lane {
            lane: "x".into(),
            branch: "lane/x".into(),
            tip: "aaaaaaaééééé1234".into(),
            committed_at: None,
            membership: "present",
            state: None,
            project: "repo".into(),
            task: Some("task/1".into()),
            task_status: None,
            task_project: None,
            title: Value::Null,
            task_via: None,
            reason: None,
            git_reason: None,
            age_s: None,
            order_source: "unassigned-branch",
            task_unknown: false,
            rank: None,
            order: None,
        };
        let (line, _) = source.check_row_by_branch("task/1", &row, None);
        assert!(line.contains("(tip aaaaaaaééééé)"), "expected 12-char UTF-8 prefix, got: {line}");
        row.tip = "abc".into();
        let (short_line, _) = source.check_row_by_branch("task/1", &row, None);
        assert!(short_line.contains("(tip abc)"), "expected short tip preserved, got: {short_line}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn checkout_member_refuses_symlinked_commondir_and_backlink() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("failopen-w4-lanes-cm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let common = root.join("repo/.git");
        let wt_admin = common.join("worktrees/w1");
        let wt_dir = root.join("wt");
        std::fs::create_dir_all(&wt_admin).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();

        let decoy_common = root.join("decoy-commondir");
        std::fs::write(&decoy_common, ".\n").unwrap();
        symlink(&decoy_common, common.join("commondir")).unwrap();
        assert!(
            !checkout_member(&common, &common),
            "checkout_member must refuse symlinked commondir"
        );

        let wt_dot = wt_dir.join(".git");
        std::fs::write(&wt_dot, format!("gitdir: {}\n", wt_admin.display())).unwrap();
        let decoy_back = root.join("decoy-gitdir");
        std::fs::write(&decoy_back, format!("{}\n", wt_dot.display())).unwrap();
        symlink(&decoy_back, wt_admin.join("gitdir")).unwrap();
        assert!(
            !checkout_member(&wt_dot, &common),
            "checkout_member must refuse symlinked worktree gitdir backlink"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn init_lane_repo(root: &Path, branch: &str) -> PathBuf {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&repo).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z").env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                .output().expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f0"), "base\n").unwrap();
        git(&["add", "f0"]);
        git(&["commit", "-q", "-m", "base"]);
        git(&["checkout", "-q", "-b", branch]);
        std::fs::write(repo.join("open1"), "open1\n").unwrap();
        git(&["add", "open1"]);
        git(&["commit", "-q", "-m", "open1"]);
        git(&["checkout", "-q", "main"]);
        repo
    }

    fn run_check_task(tag: &str, branch: &str, projects: Value, row: Value, tid: &str, project: Option<&str>) -> (String, i32) {
        let root = std::env::temp_dir().join(format!("g5-lanes-18700-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), json!({"tasks.fab_home": root.join("fab").to_str().unwrap()}).to_string()).unwrap();
        let repo = init_lane_repo(&root, branch);
        let reg = projects.to_string().replace("__REPO__", &repo.display().to_string()).replace("__GONE__", &root.join("gone").display().to_string());
        std::fs::write(root.join("registry.json"), reg).unwrap();
        std::fs::write(root.join("follow.jsonl"), format!("{}\n", serde_json::to_string(&row).unwrap())).unwrap();
        let tasks = Tasks::open(&root);
        let st = Settings::load(&root).unwrap();
        let mut resident = crate::board::Resident::new(&st);
        let mut source = Source { tasks: &tasks, st: &st, kept: resident.kept(&st), lens: fleetd_store::ProjectLens::new(&root) };
        let ans = source.check_task(tid, project);
        let _ = std::fs::remove_dir_all(&root);
        ans
    }

    #[test]
    fn check_task_answers_about_the_rows_own_project_not_every_registered_one() {
        let (line, rc) = run_check_task(
            "own", "lane/task-101-alpha",
            json!({"version": 1, "projects": {"repo": {"name": "repo", "path": "__REPO__"}, "gone": {"name": "gone", "path": "__GONE__"}}}),
            json!({"id": "task/101", "title": "alpha", "kind": "task", "state": "open", "owner": "seat-a", "project": "repo", "priority": "P2", "at": 1_767_225_600.0, "ts": "2026-01-01T00:00:00Z"}),
            "task/101", None,
        );
        assert!(!line.contains("gone") && !line.contains("unavailable on this host"), "neighbour failure leaked: {line}");
        assert_ne!(rc, 3, "row's own project reads: {line}");
    }

    #[test]
    fn check_task_resolves_a_row_filed_under_a_former_project_name() {
        let (line, rc) = run_check_task(
            "renamed", "lane/task-101-alpha",
            json!({"version": 1, "projects": {"new-name": {"name": "new-name", "aliases": ["old-name"], "path": "__REPO__"}}}),
            json!({"id": "task/101", "title": "alpha", "kind": "task", "state": "open", "owner": "seat-a", "project": "old-name", "priority": "P2", "at": 1_767_225_600.0, "ts": "2026-01-01T00:00:00Z"}),
            "task/101", None,
        );
        assert!(!line.contains("not registered") && rc != 3, "former name did not resolve: {line}");
    }

    #[test]
    fn check_task_accepts_registry_key_distinct_from_display_name() {
        let reg = json!({"version": 1, "projects": {"key-a": {"name": "display-a", "path": "__REPO__"}}});
        let row = json!({"id": "task/999", "title": "no project", "kind": "task", "state": "open", "owner": "seat-a", "priority": "P2", "at": 1_767_225_600.0, "ts": "2026-01-01T00:00:00Z"});
        let (line, rc) = run_check_task("key-lane", "lane/task-999-alpha", reg.clone(), row.clone(), "task/999", Some("key-a"));
        assert_eq!(rc, 1, "key-a was read cleanly; expected rc 1, got: {line}");
        assert!(line.contains("lane/task-999-alpha") && !line.contains("was not read"), "unexpected line: {line}");
        let (absent, absent_rc) = run_check_task("key-absent", "lane/task-999-alpha", reg, row, "task/998", Some("key-a"));
        assert_eq!(absent_rc, 1, "absent task on readable key-a must be rc 1: {absent}");
        assert!(absent.contains("no lane on this row") && !absent.contains("was not read"), "unexpected line: {absent}");
    }
}
