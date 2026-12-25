//! LOCAL REFS ONLY, no fetch: `behind` is as of the repository's last fetch. COST: at most every [`TTL_KEY`] seconds,
//! however many seats share a home or pages load, three stats of its git folder; one `git status` when they say its HEAD
//! or index moved, else one in [`UNMOVED_HOLDS`]; and one `rev-list --count` more only when its HEAD or its trunk moved
//! (fleetd-infra's count cache).

use fleetd_infra::filecache::FileStamp;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Seconds one home's reading is served before it is read again.
pub const TTL_KEY: &str = "seats.home_reading_ttl_s";
const TTL_DEFAULT_S: u64 = 300;
/// How many of those seconds a `git status` answer is good for while the home's HEAD and index stand still. A plain
/// edit moves neither, so its dirt is told at most this late: an hour.
const UNMOVED_HOLDS: u32 = 12;
/// The bound on one git call: a read that runs past it is unknown.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// What a checkout says, whoever's home it is.
#[derive(Debug, Clone, Default)]
struct Checkout {
    behind: Option<i64>,
    /// `Some(None)`: detached HEAD.
    branch: Option<Option<String>>,
    dirty: Option<bool>,
    /// Why something above is `None`.
    why: Option<String>,
    repo: String,
    /// HEAD's commit, None before the first one.
    head: Option<String>,
}

/// One seat's home. `lane`: `Some("")` for no lane (detached, the trunk, or the seat's own home branch).
#[derive(Debug, Clone)]
pub struct Home {
    pub behind: Option<i64>,
    pub lane: Option<String>,
    pub dirty: Option<bool>,
    pub why: Option<String>,
}

impl Home {
    fn unread(why: &str) -> Self {
        Self { behind: None, lane: None, dirty: None, why: Some(why.to_owned()) }
    }

    /// The column's words: `3 behind, lane lane/x, dirty`, or `unknown` when nothing read.
    pub fn words(&self) -> String {
        if self.behind.is_none() && self.lane.is_none() && self.dirty.is_none() {
            return "unknown".to_owned();
        }
        let behind = self.behind.map_or_else(|| "behind unknown".to_owned(), |n| format!("{n} behind"));
        let lane = match self.lane.as_deref() {
            None => "lane unknown".to_owned(),
            Some("") => "no lane".to_owned(),
            Some(l) => format!("lane {l}"),
        };
        let dirty = match self.dirty { None => "dirty unknown", Some(true) => "dirty", Some(false) => "clean" };
        format!("{behind}, {lane}, {dirty}")
    }

    pub fn json(&self) -> Value {
        json!({"behind": self.behind, "lane": self.lane, "dirty": self.dirty, "why": self.why})
    }
}

fn git(top: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-C"]).arg(top).args(args)
        .env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE");
    let ran = fleetd_infra::child::bounded(&mut cmd, None, GIT_TIMEOUT).map_err(|e| format!("git did not run: {e}"))?;
    if !ran.finished() {
        return Err(format!("git did not finish in {}s", GIT_TIMEOUT.as_secs()));
    }
    if !ran.ok() {
        return Err(ran.err_text().trim().chars().take(200).collect());
    }
    Ok(ran.out_text())
}

/// What moves when a home commits, switches, resets, stages or merges: its HEAD, HEAD's log and its index.
type Stamp = [Option<FileStamp>; 3];

fn stamp(path: &Path) -> Option<Stamp> {
    let (own, _) = fleetd_infra::revlist_cache::gitdirs_no_spawn(path)?;
    let of = |name: &str| std::fs::symlink_metadata(own.join(name)).ok().map(|m| FileStamp::from_meta(&m));
    Some([of("HEAD"), of("logs/HEAD"), of("index")])
}

/// One `git status` for HEAD, branch and dirt; an answer with a `why` is not one to keep.
fn status(path: &Path) -> Checkout {
    let mut out = Checkout::default();
    if !path.is_dir() {
        out.why = Some("the home folder is not there".to_owned());
        return out;
    }
    let status = match git(path, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal"]) {
        Ok(s) => s,
        Err(why) => { out.why = Some(why); return out; }
    };
    let mut dirty = false;
    for row in status.split('\0').filter(|r| !r.is_empty()) {
        if let Some(oid) = row.strip_prefix("# branch.oid ") {
            out.head = (oid != "(initial)").then(|| oid.to_owned());
        } else if let Some(name) = row.strip_prefix("# branch.head ") {
            out.branch = Some((name != "(detached)").then(|| name.to_owned()));
        } else if !row.starts_with('#') {
            dirty = true;
        }
    }
    out.dirty = Some(dirty);
    out
}

/// `out` with its count against the trunk, from the cache.
fn counted(path: &Path, mut out: Checkout) -> Checkout {
    if out.why.is_some() { return out; }
    let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(path).unwrap_or_else(|| path.to_path_buf());
    let common = fleetd_infra::revlist_cache::gitdirs_no_spawn(&top).map(|(_, common)| common);
    out.repo = common.as_deref().and_then(Path::parent).and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // The trunk the home refresh counts against (fleetd_infra::trunk), read without a fetch.
    let base = fleetd_infra::trunk::start_from(&top, None).ok().flatten().map(|t| t.sha);
    let (Some(head), Some(base)) = (out.head.clone(), base) else {
        out.why = Some("no HEAD commit, or no origin/main or origin/HEAD to count against".to_owned());
        return out;
    };
    let cache_repo = common.unwrap_or_else(|| top.clone());
    match fleetd_infra::revlist_cache::count_one_way(&cache_repo, &head, &base, || {
        git(&top, &["rev-list", "--count", &format!("{head}..{base}")])
            .and_then(|w| w.trim().parse::<u64>().map_err(|e| format!("git rev-list answered no number: {e}")))
    }) {
        Ok(n) => out.behind = i64::try_from(n).ok(),
        Err(why) => out.why = Some(why),
    }
    out
}

fn cached(path: &Path, ttl: Duration) -> Checkout {
    struct Read {
        at: Instant,
        told: Checkout,
        /// The `git status` below it: when it ran, what it said, and the home's stamp from before it.
        asked: Instant,
        status: Checkout,
        stamp: Option<Stamp>,
    }
    type Kept = Arc<Mutex<Option<Read>>>;
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Kept>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    // One lock a home: a slow one does not hold up the others' cached answers, and two who ask for the same one (the board
    // and the console, together after a start) share one read.
    let kept = Arc::clone(cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(path.to_path_buf()).or_default());
    let mut kept = kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(held) = kept.as_ref().filter(|held| held.at.elapsed() < ttl) {
        return held.told.clone();
    }
    let now = stamp(path);
    let unmoved = kept.take().filter(|held| now.is_some() && held.stamp == now && held.status.why.is_none() && held.asked.elapsed() < ttl * UNMOVED_HOLDS);
    let (asked, status) = unmoved.map_or_else(|| (Instant::now(), status(path)), |held| (held.asked, held.status));
    let told = counted(path, status.clone());
    *kept = Some(Read { at: Instant::now(), told: told.clone(), asked, status, stamp: now });
    told
}

/// The home of `seat`, its record's `worktree`. A seat on another node is unknown: its path is not this box's.
pub fn home_of(global_dir: Option<&Path>, seat: &str, record: &Map<String, Value>) -> Home {
    let Some(path) = record.get("worktree").and_then(Value::as_str).filter(|p| !p.is_empty()) else {
        return Home::unread("its record names no home folder");
    };
    if crate::duty::is_remote_node(record) {
        return Home::unread("its home is on another node");
    }
    let settings = global_dir.and_then(|g| crate::duty::read_settings_cached(g).ok());
    let ttl = settings
        .as_deref()
        .and_then(|s| s.get(TTL_KEY))
        .and_then(Value::as_u64)
        .unwrap_or(TTL_DEFAULT_S);
    let got = cached(Path::new(path), Duration::from_secs(ttl));
    let template = settings
        .as_deref()
        .and_then(|s| s.get(crate::seattree::BRANCH_KEY))
        .and_then(Value::as_str)
        .unwrap_or(crate::seattree::BRANCH_DEFAULT);
    let own = template.replace("{seat}", seat).replace("{repo}", &got.repo);
    let lane = got.branch.map(|b| b.filter(|b| b != "main" && b != "master" && *b != own).unwrap_or_default());
    Home { behind: got.behind, lane, dirty: got.dirty, why: got.why }
}
