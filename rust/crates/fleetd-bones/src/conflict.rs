//! A conflict DM that nobody answers becomes an obligation on the lane's author, settled by a land or a newer tip
//! (gen3 fleetd/bones/conflict.py, 681 lines; docs/bones.md). THE HOLE (fleet/656's second half): the land's delivery
//! latch keeps one row per lane tip plus a close row when the lane lands, and nothing read it back.
//!
//!   deferred `conflict-latch`        the latch the land already writes (`land/lander/conflict.rs` LATCH), found on the
//!                                    clock's first pass through `resolve` (gen3 `Deferred`): the measured checkout's
//!                                    `.state/landfast/conflict-delivery`, tailed past a byte cursor. Unbound, the job
//!                                    retries on its declared inputs and `bones.deferred_retry_s`.
//!   projection `conflict`            each delivery: its lane, tip, recipient, and whether it is still open [--all].
//!   sub `conflict-unanswered`        each delivery opens `resolve-conflict/<short-tip>@<recipient>` (or the full custody
//!                                    key `.../<canonical-ref>` when the short key is claimed) on its recipient, due
//!                                    `bones.conflict.unanswered_min` later; discharged by an owner fact only.
//!   remedy `conflict-digest`         a RECORD, not a second message: `unanswered conflict in <lane> stands on the
//!                                    digest; the land delivered it once` (idempotent).
//!
//! Discharge grounds, gen3's order (`_settled`): the exact tip in an arrival map whose source ref IS the canonical land
//! trunk (`_arrived_on_trunk`, kept `arrived` first then the live lands window), the lane's close row at or after the
//! delivery, git ancestry (`landed`: the delivered tip, a land-train merge's member tip, then the lane's branch as it
//! stands — `git merge-base --is-ancestor`), a newer delivery on the same ref, and a seat's `on_main` statement whose
//! evidence still checks out (later than the delivery, not withdrawn, names a file, its commit proved on the trunk, or
//! the row's own `proved` receipt bound to this trunk). Missing history never clears a duty.
//!
//! gen5 seams where gen3 reached through the kernel: `resolve` finds the latch, checkout and canonical trunk once (the
//! front's measured-repo port); `git` is one bounded `git` call seam (fleetd-gates' `land::git::run`); `arrived` is the
//! lands projection's live window, read from duty 4's mounted lands fold; the kept `arrived` map (fed by `land.pushed`
//! folds) still carries what the land source emitted as events. Obligation inputs are gen3's `marks`: the latch job,
//! this sub (which re-derives the git-marks signature and answers Changed when it moves) and `land.pushed`, plus the
//! precise git paths each delivery's settle reads.
//!
//! A revisable discharge whose ground goes reopens in the withdrawal's own words through the kernel's `Went` channel
//! (`revisable: Some(went)`); the refused on-main reason also prints under `fleet q conflict`.

use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome, Shared};
use crate::kernel::{secs, Answer, Breach, Obligation};
use crate::loops::{DecodeAction, FileTail, RawEvent};
use crate::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use fleetd_infra::json::truthy_opt as truthy;

pub const LATCH_JOB: &str = "timer:kernel:deferred:conflict-latch";
pub const SUB: &str = "timer:kernel:sub:conflict-unanswered";
pub const REMEDY: &str = "conflict-digest";
const SOURCE: &str = "conflict-delivery";
/// gen3 conflict.py's git calls all pass timeout=10.
const GIT_BOUND: Duration = Duration::from_secs(10);
const MAX_FOLD_ENTRIES: usize = 512;
const MAX_CACHE_ENTRIES: usize = 512;
const MAX_COMMON_DIRS: usize = 64;

/// What `resolve` answers once it finds the land's delivery latch (gen3 live.py `where`): the latch file, the measured
/// checkout git reads run in, and the canonical trunk ref when `resolve` names it (a test seam; the mount derives it
/// through `canonical_trunk` otherwise — here the front derives it, gen3 `_canonical_trunk`).
#[derive(Clone, Debug)]
pub struct Where {
    pub latch: PathBuf,
    pub repo: PathBuf,
    pub trunk: Option<String>,
}

/// gen3 mount's `resolve` keyword: the latch, repo and trunk, found on the first pass; Err is retried.
pub type Resolve = Arc<dyn Fn() -> Result<Where, String> + Send + Sync>;

/// One bounded git call in `dir`: (exit code, stdout). gen3 `land/reads.py git` through the lander's own seam.
pub type Git = Arc<dyn Fn(&Path, &[&str], Duration) -> (i32, String) + Send + Sync>;

/// The lands projection's live window: (arrived map, the ref it was read from). gen3 `kernel.projections["lands"]`,
/// read in gen5 from duty 4's mounted lands fold.
pub type Arrived = Arc<dyn Fn() -> (BTreeMap<String, f64>, Option<String>) + Send + Sync>;

/// The projection's fold: every conflict.* and land.pushed event applied, plus the fold count gen3's `marks` reads.
#[derive(Default)]
struct Fold {
    order: Vec<(String, String)>,
    deliveries: BTreeMap<(String, String), Value>,
    closed: BTreeMap<String, f64>,
    latest: BTreeMap<String, f64>,
    on_main: BTreeMap<(String, String), Value>,
    withdrawn: BTreeMap<(String, String), Value>,
    arrived: BTreeMap<String, f64>,
    arrived_ref: Option<String>,
    folded: u64,
}

fn short12(s: &str) -> String {
    s.chars().take(12).collect()
}

fn cap_insert<K: Eq + std::hash::Hash + Clone, V>(map: &mut HashMap<K, V>, cap: usize, key: K, val: V) {
    if !map.contains_key(&key) && map.len() >= cap {
        if let Some(v) = map.keys().next().cloned() { map.remove(&v); }
    }
    map.insert(key, val);
}

fn trim_oldest<K: Ord + Clone, V>(map: &mut BTreeMap<K, V>, cap: usize, keep: impl Fn(&K) -> bool, at: impl Fn(&V) -> f64) {
    if map.len() <= cap { return; }
    let mut victims: Vec<(f64, K)> = map.iter().filter(|(k, _)| !keep(k)).map(|(k, v)| (at(v), k.clone())).collect();
    victims.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (_, k) in victims.into_iter().take(map.len() - cap) { map.remove(&k); }
}

/// Everything the three jobs and each obligation's discharge share (gen3 mount's `found`, `proved`, `git_memo`,
/// `common_dirs`, `_MEMBERS`).
struct Core {
    resolve: Resolve,
    git: Git,
    arrived: Arrived,
    fold: Mutex<Fold>,
    /// The bound `Where` (the seam caches its own success; this keeps the first answer for git marks).
    bound: Mutex<Option<Where>>,
    /// sha -> (member spelling, member tip) for a land-train merge, or None; a failed read is not kept (gen3 _MEMBERS).
    members: Mutex<HashMap<String, Option<(String, String)>>>,
    /// (lane, tip, trunk) -> the proof `landed` made, kept for the resident's life (gen3 `proved`).
    proved: Mutex<HashMap<(String, String, String), String>>,
    /// The git marks' stat signature -> their value: `_git_marks` forks git only when the signature moved.
    git_memo: Mutex<(Option<Vec<Option<Lstat>>>, Marks)>,
    /// repo -> its common gitdir, cached only when readable (gen3 `common_dirs`).
    common_dirs: Mutex<HashMap<PathBuf, Option<PathBuf>>>,
}

/// `_lstat_sig`: (dev, ino, size, mtime sec, mtime nsec) of one path, None when absent.
type Lstat = (u64, u64, u64, i64, i64);

/// `_git_marks`'s answer: unbound, or the trunk sha and each lane's resolved sha.
#[derive(Clone, Debug, PartialEq)]
enum Marks {
    Unbound,
    Value { trunk: Option<String>, rows: Vec<(String, Option<String>)> },
}

fn lstat_sig(path: &Path) -> Option<Lstat> {
    use std::os::unix::fs::MetadataExt;
    let st = std::fs::symlink_metadata(path).ok()?;
    Some((st.dev(), st.ino(), st.size(), st.mtime(), st.mtime_nsec()))
}

/// Python's `os.path.normpath` for the relative gitdir paths `_common_gitdir` joins (lexical, no fs).
fn normpath(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// gen3 `_common_gitdir`: the checkout's COMMON git dir, read without a fork.
fn common_gitdir(repo: &Path) -> Option<PathBuf> {
    let dotgit = repo.join(".git");
    let gitdir = if dotgit.is_dir() {
        dotgit
    } else {
        let text = fleetd_infra::fs::read_regular(&dotgit)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())?;
        let body = text.strip_prefix("gitdir:")?;
        let rel = body.trim();
        if rel.is_empty() {
            return None;
        }
        let p = PathBuf::from(rel);
        normpath(&if p.is_absolute() { p } else { repo.join(p) })
    };
    let commondir = fleetd_infra::fs::read_regular(&gitdir.join("commondir"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok());
    match commondir {
        Some(rel) => {
            let rel = rel.trim();
            if rel.is_empty() {
                Some(gitdir)
            } else {
                let p = PathBuf::from(rel);
                Some(normpath(&if p.is_absolute() { p } else { gitdir.join(p) }))
            }
        }
        None => Some(gitdir),
    }
}

/// gen3 `land/pushtrain.py train_member` over the subject's first line: `Merge <lane> into land train on <remote>/<branch>`.
fn train_member(subject: &str) -> Option<String> {
    let line = subject.lines().next().unwrap_or("");
    let rest = line.strip_prefix("Merge ")?;
    let (lane, tail) = rest.split_once(" into land train on ")?;
    let clean = |s: &str| !s.is_empty() && !s.chars().any(char::is_whitespace);
    (clean(lane) && clean(tail)).then(|| lane.to_owned())
}

/// gen3 land/reads.py resolve_candidates' guard: a token that is no option and carries no control or whitespace.
fn token_ok(token: &str) -> bool {
    let clean = token.trim();
    !clean.is_empty()
        && !clean.starts_with('-')
        && !clean.chars().any(|c| c.is_whitespace() || (c as u32) < 32)
}

/// `[0-9a-f]{40}|[0-9a-f]{64}` fullmatch (gen3 resolve_candidates).
fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Core {
    /// The bound Where: the seam's answer, kept at the first success (gen3 `found`).
    fn where_(&self) -> Option<Where> {
        if let Some(w) = hold(&self.bound).clone() {
            return Some(w);
        }
        match (self.resolve)() {
            Ok(w) => {
                *hold(&self.bound) = Some(w.clone());
                Some(w)
            }
            Err(_) => None,
        }
    }

    fn git(&self, dir: &Path, args: &[&str]) -> (i32, String) {
        (self.git)(dir, args, GIT_BOUND)
    }

    /// gen3 `_train_member`: (member spelling, member tip) when `lane` is a `commit:` custody key on a land-train merge.
    fn train_member(&self, repo: &Path, lane: &str) -> Option<(String, String)> {
        let lane = lane.to_string();
        let sha = lane.strip_prefix("commit:")?.to_owned();
        if !is_oid(&sha) {
            return None;
        }
        if let Some(hit) = hold(&self.members).get(&sha) {
            return hit.clone();
        }
        let (rc, out) = self.git(repo, &["log", "-1", "--format=%P%x00%s", &sha, "--"]);
        if rc != 0 || !out.contains('\0') {
            return None;
        }
        let (parents, subject) = out.trim_end_matches('\n').split_once('\0').unwrap_or(("", ""));
        let spelled = train_member(subject);
        let parents: Vec<&str> = parents.split_whitespace().collect();
        let got = spelled.and_then(|s| (parents.len() == 2).then(|| (s, parents[1].to_owned())));
        cap_insert(&mut hold(&self.members), MAX_CACHE_ENTRIES, sha, got.clone());
        got
    }

    /// gen3 `_ancestor`.
    fn ancestor(&self, repo: &Path, commit: &str, trunk: &str) -> bool {
        token_ok(commit)
            && token_ok(trunk)
            && self.git(repo, &["merge-base", "--is-ancestor", commit, trunk]).0 == 0
    }

    /// gen3 `land/reads.py resolve_candidates` over the lander's order.
    fn candidates(&self, repo: &Path, token: &str) -> Vec<(String, String)> {
        if !token_ok(token) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for name in [token.to_owned(), format!("refs/heads/{token}"), format!("refs/heads/lane/{token}")] {
            let (rc, out_s) = self.git(repo, &["rev-parse", "--verify", "-q", &format!("{name}^{{commit}}")]);
            let tip = out_s.trim();
            if rc == 0 && is_oid(tip) {
                let (rc2, r) = self.git(repo, &["rev-parse", "--symbolic-full-name", "--verify", "-q", &name]);
                let r = r.trim();
                let identity = if rc2 == 0 && r.starts_with("refs/") { r.to_owned() } else { format!("commit:{tip}") };
                out.push((tip.to_owned(), identity));
            }
        }
        out
    }

    /// gen3 `_landed_ref`: the commit-ish `lane`'s branch landed under, or None.
    fn landed_ref(&self, repo: &Path, lane: &str) -> Option<String> {
        let lane = lane.to_string();
        if lane.starts_with("refs/") {
            return token_ok(&lane).then_some(lane);
        }
        let spelled;
        let probe;
        if let Some(rest) = lane.strip_prefix("commit:") {
            if !is_oid(rest) {
                return None;
            }
            match self.train_member(repo, &lane) {
                None => return Some(rest.to_owned()),
                Some((member, _)) => {
                    spelled = member;
                    probe = spelled.as_str();
                }
            }
        } else {
            probe = lane.as_str();
        }
        for (_tip, identity) in self.candidates(repo, probe) {
            if let Some(r) = identity.strip_prefix("refs/") {
                return Some(r.to_owned());
            }
            if let Some(c) = identity.strip_prefix("commit:") {
                return Some(c.to_owned());
            }
        }
        None
    }

    /// gen3 `_landed_sha`: the commit `ref` names, or None.
    fn landed_sha(&self, repo: &Path, refr: &str) -> Option<String> {
        if !token_ok(refr) {
            return None;
        }
        let (rc, out) = self.git(repo, &["rev-parse", "--verify", "-q", &format!("{refr}^{{commit}}")]);
        let tip = out.trim();
        (rc == 0 && !tip.is_empty()).then(|| tip.to_owned())
    }

    /// gen3 `_git_marks`: the trunk sha and each lane's resolved sha (forks git; run only on a signature move).
    fn git_marks(&self, repo: &Path, trunk: &str, lanes: &BTreeSet<String>) -> Marks {
        if repo.as_os_str().is_empty() || trunk.is_empty() {
            return Marks::Unbound;
        }
        let mut rows = Vec::new();
        for lane in lanes {
            let refr = self.landed_ref(repo, lane);
            rows.push((lane.clone(), refr.and_then(|r| self.landed_sha(repo, &r))));
        }
        Marks::Value { trunk: self.landed_sha(repo, trunk), rows }
    }

    /// gen3 `common_dir`: the readable common gitdir, cached only when it reads.
    fn common_dir(&self, repo: &Path) -> Option<PathBuf> {
        {
            let dirs = hold(&self.common_dirs);
            if let Some(hit) = dirs.get(repo) {
                return hit.clone();
            }
        }
        let common = common_gitdir(repo);
        if common.is_some() {
            cap_insert(&mut hold(&self.common_dirs), MAX_COMMON_DIRS, repo.to_path_buf(), common.clone());
        }
        common
    }

    /// gen3 `_git_signature`: a stat signature of everything `_git_marks`/`landed` reads (lstat only, no fork).
    fn git_signature(&self, common: &Path, trunk: &Option<String>, lanes: &BTreeSet<String>) -> Vec<Option<Lstat>> {
        let mut rels: Vec<String> = vec!["packed-refs".into(), "objects".into(), "objects/pack".into()];
        if let Some(t) = trunk.as_deref().filter(|t| !t.is_empty()) {
            if t.starts_with("refs/") {
                rels.push(t.to_owned());
            } else {
                rels.extend(candidate_rels(t));
            }
        }
        for lane in lanes {
            rels.extend(lane_rels(lane, &self.members));
        }
        let mut seen = HashSet::new();
        rels.retain(|r| seen.insert(r.clone()));
        rels.iter().map(|r| lstat_sig(&common.join(r))).collect()
    }

    /// gen3 `git_marks` mount fn: the marks, recomputed only when the signature moved. Unbound reads as a constant.
    fn marks(&self, repo: &Path, trunk: &Option<String>, lanes: &BTreeSet<String>) -> Marks {
        if repo.as_os_str().is_empty() || trunk.as_deref().is_none_or(|t| t.is_empty()) {
            return Marks::Unbound;
        }
        let Some(common) = self.common_dir(repo) else {
            return Marks::Unbound;
        };
        let sig = self.git_signature(&common, trunk, lanes);
        let mut memo = hold(&self.git_memo);
        if memo.0.as_ref() != Some(&sig) {
            let value = self.git_marks(repo, trunk.as_deref().unwrap_or_default(), lanes);
            *memo = (Some(sig), value.clone());
        }
        memo.1.clone()
    }

    /// gen3 `landed`: {(lane, tip): proof-or-absent} — git ancestry for each pair, proofs kept for the resident's life.
    fn landed(&self, pairs: &BTreeSet<(String, String)>) -> BTreeMap<(String, String), String> {
        let mut out = BTreeMap::new();
        let Some(w) = self.where_() else { return out };
        let Some(trunk) = w.trunk.clone().filter(|t| !t.is_empty()) else { return out };
        let repo = w.repo.clone();
        for (lane, tip) in pairs {
            let key = (lane.clone(), tip.clone(), trunk.clone());
            let mut proved = hold(&self.proved);
            if !proved.contains_key(&key) {
                if let Some(why) = self.landed_why(&repo, &trunk, lane, tip) {
                    cap_insert(&mut proved, MAX_CACHE_ENTRIES, key.clone(), why);
                }
            }
            if let Some(why) = proved.get(&key) {
                out.insert((lane.clone(), tip.clone()), why.clone());
            }
        }
        out
    }

    /// gen3 `_landed`: why one delivery's work is on `trunk` by git ancestry, or None.
    fn landed_why(&self, repo: &Path, trunk: &str, lane: &str, tip: &str) -> Option<String> {
        if let Some((member, member_tip)) = self.train_member(repo, lane) {
            if self.ancestor(repo, &member_tip, trunk) {
                return Some(format!("the train member {member}'s tip {} is an ancestor of {trunk}", short12(&member_tip)));
            }
        } else if self.ancestor(repo, tip, trunk) {
            return Some(format!("the conflict tip {} is an ancestor of {trunk}", short12(tip)));
        }
        let refr = self.landed_ref(repo, lane)?;
        (refr != tip && self.ancestor(repo, &refr, trunk))
            .then(|| format!("the lane's branch landed at a later tip (its ref {refr} is an ancestor of {trunk})"))
    }
}

fn safe_rel_path(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains(['\0', '\\'])
        && name.split('/').all(|p| p != "..")
}

/// gen3 `_candidate_rels`: the common-dir-relative paths `name` could resolve to.
fn candidate_rels(name: &str) -> Vec<String> {
    if !safe_rel_path(name) {
        return Vec::new();
    }
    let mut rels = vec![name.to_owned()];
    for prefix in ["refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
        rels.push(format!("{prefix}{name}"));
    }
    rels.push(format!("refs/remotes/{name}/HEAD"));
    rels.push(format!("refs/heads/lane/{name}"));
    let mut seen = HashSet::new();
    rels.retain(|r| seen.insert(r.clone()));
    rels
}

/// gen3 `_lane_rels`: the paths whose stat can move one delivery lane's landed answer.
fn lane_rels(lane: &str, members: &Mutex<HashMap<String, Option<(String, String)>>>) -> Vec<String> {
    if lane.starts_with("refs/") {
        return if safe_rel_path(lane) { vec![lane.to_owned()] } else { Vec::new() };
    }
    if let Some(sha) = lane.strip_prefix("commit:") {
        let mut rels: Vec<String> = if sha.len() >= 2 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            vec![format!("objects/{}/{}", &sha[..2], &sha[2..])]
        } else {
            Vec::new()
        };
        let member = hold(members).get(sha).cloned().flatten();
        if let Some((spelling, _)) = member {
            rels.extend(candidate_rels(&spelling));
        }
        return rels;
    }
    candidate_rels(lane)
}

// -- the latch decoder (gen3 decoder) -----------------------------------------------------------------------------------------

fn py_str(v: &Value) -> String {
    crate::tails::py_str(v)
}

/// Python truthiness of a JSON value (gen3 `or`/`not`/`if` on latch fields).
/// `list(row.get("files") or ())`: falsy -> [], an array itself, a string's characters, an object's keys; a scalar
/// raises TypeError in gen3 (a decoder fault here).
fn py_list(v: Option<&Value>) -> Result<Value, ()> {
    if !truthy(v) {
        return Ok(json!([]));
    }
    match v.expect("truthy") {
        Value::Array(a) => Ok(Value::Array(a.clone())),
        Value::String(s) => Ok(Value::from(s.chars().map(|c| c.to_string()).collect::<Vec<_>>())),
        Value::Object(o) => Ok(Value::from(o.keys().cloned().collect::<Vec<_>>())),
        _ => Err(()),
    }
}

/// `list(said.get("files") or ())` as strings for the `", ".join` (gen3 keeps raw items; a non-string would raise
/// there — strings are the only ones that read here).
fn files_of(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn is_nonempty_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

/// gen3 `_delivery`, `_close`, `_on_main`, `_withdrawn`.
fn kind(row: &Map<String, Value>) -> &'static str {
    let get = |k: &str| row.get(k);
    if is_nonempty_str(get("tip")) && is_nonempty_str(get("recipient")) {
        return "conflict.delivered";
    }
    if is_nonempty_str(get("closed")) && !truthy(get("tip")) {
        return "conflict.closed";
    }
    if get("on_main").and_then(Value::as_object).is_some_and(|m| is_nonempty_str(m.get("commit")))
        && is_nonempty_str(get("tip"))
    {
        return "conflict.on_main";
    }
    if is_nonempty_str(get("on_main_withdrawn")) && get("tip").is_some_and(Value::is_string) {
        return "conflict.on_main_withdrawn";
    }
    ""
}

/// gen3 `decoder(setting)`: one latch line -> its events (at most one), or none for a row that is neither.
fn decode(line: &str, now: f64) -> DecodeAction {
    let Ok(Value::Object(row)) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else {
        return DecodeAction::Events(Vec::new());
    };
    let get = |k: &str| row.get(k);
    // `row.get("identity") or row.get("lane") or "?"`: the first truthy, Python-style.
    let lane_v = [get("identity"), get("lane")].into_iter().flatten().find(|v| truthy(Some(v)));
    let lane = lane_v.map_or_else(|| "?".to_owned(), py_str);
    // `ts` when it is an int/float (Python's bool is an int), else now.
    let ts = match get("ts") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(now),
        Some(Value::Bool(b)) => {
            if *b { 1.0 } else { 0.0 }
        }
        _ => now,
    };
    let ev = |etype: &str, key: String, data: Value| RawEvent { etype: etype.into(), at: ts, key, data };
    match kind(&row) {
        "conflict.delivered" => {
            let tip = get("tip").and_then(Value::as_str).unwrap_or_default();
            let Ok(files) = py_list(get("files")) else {
                return DecodeAction::Fault("TypeError".into());
            };
            let data = json!({
                "lane": lane, "tip": tip, "trunk": get("trunk").cloned().unwrap_or(Value::Null),
                "recipient": get("recipient").cloned().unwrap_or(Value::Null),
                "files": files, "at": ts,
            });
            DecodeAction::Events(vec![ev("conflict.delivered", format!("{lane}@{tip}"), data)])
        }
        "conflict.closed" => {
            let closed = get("closed").and_then(Value::as_str).unwrap_or_default();
            let data = json!({"lane": lane, "closed": closed, "at": ts});
            DecodeAction::Events(vec![ev("conflict.closed", format!("{lane}@{closed}"), data)])
        }
        "conflict.on_main" => {
            let said = get("on_main").and_then(Value::as_object).cloned().unwrap_or_default();
            let tip = get("tip").and_then(Value::as_str).unwrap_or_default();
            let proved = said.get("proved").filter(|p| p.is_object()).cloned();
            let files = py_list(said.get("files")).unwrap_or_else(|_| json!([]));
            let data = json!({
                "lane": lane, "tip": tip, "commit": said.get("commit").cloned().unwrap_or(Value::Null),
                "files": files, "by": said.get("by").cloned().unwrap_or(Value::Null),
                "at": ts, "proved": proved.unwrap_or(Value::Null),
            });
            DecodeAction::Events(vec![ev("conflict.on_main", format!("{lane}@{tip}"), data)])
        }
        "conflict.on_main_withdrawn" => {
            let tip = get("tip").and_then(Value::as_str).unwrap_or_default();
            let data = json!({
                "lane": lane, "tip": tip, "by": get("by").cloned().unwrap_or(Value::Null),
                "because": get("on_main_withdrawn").cloned().unwrap_or(Value::Null), "at": ts,
            });
            DecodeAction::Events(vec![ev("conflict.on_main_withdrawn", format!("{lane}@{tip}"), data)])
        }
        _ => DecodeAction::Events(Vec::new()),
    }
}

// -- the projection fold (gen3 init/apply) -------------------------------------------------------------------------------------

fn field<'a>(data: &'a Value, k: &str) -> &'a str {
    data.get(k).and_then(Value::as_str).unwrap_or("?")
}

/// gen3 `d.get("at") or fallback`: the row's `at` when truthy (nonzero), else the fallback — `0` for a delivery's own
/// stamps, `ev.at` for a close.
fn at_or(data: &Value, fallback: f64) -> f64 {
    data.get("at").and_then(Value::as_f64).filter(|a| *a != 0.0).unwrap_or(fallback)
}

/// gen3 `apply`: one event into the fold. `land.pushed` keeps what it rested on (R25): the kept `arrived` map, gated by
/// the ref it was read from, never trimmed.
fn apply(fold: &mut Fold, etype: &str, data: &Value, ev_at: f64) {
    fold.folded += 1;
    let lane = field(data, "lane").to_owned();
    let key = |tip: &str| (lane.clone(), tip.to_owned());
    match etype {
        "conflict.delivered" => {
            let tip = field(data, "tip");
            fold.deliveries.insert(key(tip), data.clone());
            if !fold.order.contains(&(lane.clone(), tip.to_owned())) {
                fold.order.push((lane.clone(), tip.to_owned()));
            }
            let at = at_or(data, 0.0);
            let entry = fold.latest.entry(lane).or_insert(at);
            if at > *entry {
                *entry = at;
            }
        }
        "conflict.closed" => {
            let at = at_or(data, ev_at);
            let entry = fold.closed.entry(lane).or_insert(0.0);
            if at > *entry {
                *entry = at;
            }
        }
        "conflict.on_main" => {
            fold.on_main.insert(key(field(data, "tip")), data.clone());
        }
        "conflict.on_main_withdrawn" => {
            let k = key(field(data, "tip"));
            let at = data.get("at").and_then(Value::as_f64).unwrap_or(ev_at);
            // Replay can see older timestamps later in the latch; only ties go to the last row.
            if !fold.withdrawn.get(&k).is_some_and(|old| old.get("at").and_then(Value::as_f64).unwrap_or(0.0) > at) {
                fold.withdrawn.insert(k, data.clone());
            }
        }
        "land.pushed" => {
            let refr = data.get("ref").and_then(Value::as_str).map(str::to_owned);
            if refr != fold.arrived_ref {
                fold.arrived.clear();
                fold.arrived_ref = refr;
            }
            let mut shas: Vec<String> = data
                .get("commits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|c| c.get("sha").and_then(Value::as_str))
                .map(str::to_owned)
                .collect();
            if let Some(new) = data.get("new").and_then(Value::as_str) {
                shas.push(new.to_owned());
            }
            for sha in shas {
                if !sha.is_empty() && !fold.arrived.contains_key(&sha) {
                    fold.arrived.insert(sha, ev_at);
                }
            }
        }
        _ => {}
    }
    prune_fold(fold);
}

fn prune_fold(fold: &mut Fold) {
    if fold.deliveries.len() > MAX_FOLD_ENTRIES {
        let mut drop_n = fold.deliveries.len() - MAX_FOLD_ENTRIES;
        let mut drop_keys = HashSet::new();
        for key in &fold.order {
            if drop_n == 0 { break; }
            if let Some(row) = fold.deliveries.get(key) {
                let at = at_of_row(row);
                if fold.closed.get(&key.0).is_some_and(|&c| c >= at) || fold.latest.get(&key.0).is_some_and(|&l| l > at) {
                    drop_keys.insert(key.clone());
                    drop_n -= 1;
                }
            }
        }
        if !drop_keys.is_empty() {
            fold.order.retain(|k| !drop_keys.contains(k));
            for k in &drop_keys {
                fold.deliveries.remove(k);
                fold.on_main.remove(k);
                fold.withdrawn.remove(k);
            }
        }
    }
    let active: HashSet<String> = fold.deliveries.keys().map(|(l, _)| l.clone()).collect();
    trim_oldest(&mut fold.closed, MAX_FOLD_ENTRIES, |l| active.contains(l), |&at| at);
    trim_oldest(&mut fold.latest, MAX_FOLD_ENTRIES, |l| active.contains(l), |&at| at);
    trim_oldest(&mut fold.on_main, MAX_FOLD_ENTRIES, |k| fold.deliveries.contains_key(k), at_of_row);
    trim_oldest(&mut fold.withdrawn, MAX_FOLD_ENTRIES, |k| fold.deliveries.contains_key(k), at_of_row);
}

// -- settle (gen3 _arrived_on_trunk, _on_main_holds, _settled) --------------------------------------------------------------

/// gen3 `_arrived_on_trunk`: True when `commit` is in an arrival map whose SOURCE REF is the canonical land trunk.
fn arrived_on_trunk(fold: &Fold, arrived: &BTreeMap<String, f64>, arrived_ref: &Option<String>, trunk: &Option<String>, commit: &str) -> bool {
    let Some(t) = trunk.as_deref().filter(|t| !t.is_empty()) else { return false };
    (arrived_ref.as_deref() == Some(t) && arrived.contains_key(commit))
        || (fold.arrived_ref.as_deref() == Some(t) && fold.arrived.contains_key(commit))
}

/// gen3 `_on_main_holds`: (why it settles, None) or (None, why it was refused). A statement is evidence, not a claim.
fn on_main_holds(fold: &Fold, lane: &str, tip: &str, delivered_at: f64, arrived: &BTreeMap<String, f64>, arrived_ref: &Option<String>, trunk: &Option<String>) -> (Option<String>, Option<String>) {
    let Some(said) = fold.on_main.get(&(lane.to_owned(), tip.to_owned())) else { return (None, None); };
    let said_at = said.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    if said_at < delivered_at { return (None, Some("its on-main statement predates the delivery".into())); }
    if let Some(gone) = fold.withdrawn.get(&(lane.to_owned(), tip.to_owned())) {
        if gone.get("at").and_then(Value::as_f64).unwrap_or(0.0) >= said_at {
            let because = gone.get("because").and_then(Value::as_str).filter(|b| !b.is_empty());
            return (None, Some(format!("a later finding withdrew it: {}", because.unwrap_or("no reason given"))));
        }
    }
    let files = files_of(said.get("files"));
    if files.is_empty() { return (None, Some("it names no file".into())); }
    let commit = said.get("commit").and_then(Value::as_str).unwrap_or_default();
    if arrived_on_trunk(fold, arrived, arrived_ref, trunk, commit) {
        let by = said.get("by").and_then(Value::as_str).unwrap_or("a seat");
        return (Some(format!("the lane's content is on main by another path: {by} states {} carries {}", short12(commit), files.join(", "))), None);
    }
    if let Some(proved) = said.get("proved").filter(|p| p.is_object()) {
        let pcommit = proved.get("commit").and_then(Value::as_str).unwrap_or_default();
        if !pcommit.is_empty() {
            if pcommit != commit {
                return (None, Some(format!("its proof is for another commit ({}), not the one it names ({}): a receipt for a different commit discharges nothing", short12(pcommit), short12(commit))));
            }
            let pref = proved.get("ref").and_then(Value::as_str).unwrap_or_default();
            let ptip = proved.get("tip").and_then(Value::as_str).unwrap_or_default();
            if pref.is_empty() || ptip.is_empty() {
                return (None, Some("its proof names no trunk ref or tip: a receipt that cannot say which trunk it was proved against discharges nothing".into()));
            }
            let Some(t) = trunk.as_deref().filter(|t| !t.is_empty()) else {
                return (None, Some(format!("its proof was made against {pref}, but this reader cannot read the trunk it judges against: a receipt for a trunk this reader cannot name discharges nothing")));
            };
            if pref != t {
                return (None, Some(format!("its proof was made against {pref}, not the trunk this reader judges against ({t}): a receipt for a different trunk discharges nothing")));
            }
            let by = said.get("by").and_then(Value::as_str).unwrap_or("a seat");
            return (Some(format!("the lane's content is on main by another path: {by} states {} carries {} (proved on {pref} at {})", short12(commit), files.join(", "), short12(ptip))), None);
        }
    }
    (None, Some(format!("the commit it names ({} ) is not one the trunk source proved main took — a commit main took before this resident's window reads the same, and missing history is not a close; state it again with `fleet land on-main` so the row carries its own proof", short12(commit))))
}

/// gen3 `_settled`: only owner facts settle a duty. `lane_landed` is the mount's `landed` answer for this one delivery.
#[allow(clippy::too_many_arguments)]
fn settled(fold: &Fold, lane: &str, tip: &str, delivered_at: f64, arrived: &BTreeMap<String, f64>, arrived_ref: &Option<String>, trunk: &Option<String>, lane_landed: Option<&str>) -> Option<String> {
    if arrived_on_trunk(fold, arrived, arrived_ref, trunk, tip) {
        return Some("the conflict tip reached trunk (the land source proves its ancestry)".into());
    }
    if fold.closed.get(lane).copied().is_some_and(|c| c >= delivered_at) {
        return Some("the lane landed (its close row is in the latch)".into());
    }
    if let Some(proof) = lane_landed { return Some(proof.to_string()); }
    if fold.latest.get(lane).copied().unwrap_or(delivered_at) > delivered_at {
        return Some("a newer tip of the lane was delivered to its author".into());
    }
    on_main_holds(fold, lane, tip, delivered_at, arrived, arrived_ref, trunk).0
}

// -- deliveries and the open set (gen3 deliveries, open_deliveries, obligation_id) --------------------------------------------

/// gen3 `deliveries`: stable kernel keys in latch order — the published short key for its first exact custody record,
/// the full custody key `resolve-conflict/<tip>@<recipient>/<canonical-ref>` for a different identity with that display.
fn deliveries(fold: &Fold) -> Vec<(String, (String, String), &Value)> {
    let mut claimed: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for (lane, tip) in &fold.order {
        let Some(row) = fold.deliveries.get(&(lane.clone(), tip.clone())) else { continue };
        let recipient = row.get("recipient").and_then(Value::as_str).unwrap_or_default();
        let short: String = tip.chars().take(12).collect();
        let legacy = format!("resolve-conflict/{short}@{recipient}");
        let oid = if claimed.contains(&legacy) {
            crate::work_passes::checks::conflict_obligation_id(lane, tip, recipient)
        } else {
            legacy.clone()
        };
        claimed.insert(legacy);
        out.push((oid, (lane.clone(), tip.clone()), row));
    }
    out
}

/// gen3 `row.get("at") or 0`.
fn at_of_row(row: &Value) -> f64 {
    row.get("at").and_then(Value::as_f64).unwrap_or(0.0)
}

// -- git watch inputs (gen3 Obligation.marks as clock inputs) -----------------------------------------------------------------

/// The paths one obligation's discharge reads, as File inputs under the common gitdir (plus objects dirs as Dir inputs).
fn git_inputs(core: &Core, lane: &str) -> Vec<Input> {
    let Some(w) = core.where_() else { return Vec::new() };
    let Some(common) = core.common_dir(&w.repo) else { return Vec::new() };
    let mut rels: Vec<String> = vec!["packed-refs".into(), "objects".into(), "objects/pack".into()];
    if let Some(t) = w.trunk.as_deref().filter(|t| !t.is_empty()) {
        if t.starts_with("refs/") {
            if safe_rel_path(t) {
                rels.push(t.to_owned());
            }
        } else {
            rels.extend(candidate_rels(t));
        }
    }
    rels.extend(lane_rels(lane, &core.members));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for rel in rels {
        if !seen.insert(rel.clone()) {
            continue;
        }
        if rel == "objects" || rel == "objects/pack" {
            out.push(Input::Dir(common.join(&rel)));
        } else {
            out.push(Input::File(common.join(&rel)));
        }
    }
    out
}

fn instant(at: f64) -> SystemTime {
    crate::clock::safe_system_time(at)
}

// -- the bodies ---------------------------------------------------------------------------------------------------------------

/// The deferred latch source (gen3 `Deferred("conflict-latch", ...)`): resolve once, then tail the latch. While unbound it
/// retries on its declared inputs and `retry`; once bound it gains `Input::File(latch)` on the clock and polls the whole
/// file, as gen3's Deferred polls its children in the same pass.
struct Latch {
    core: Arc<Core>,
    shared: Arc<Shared>,
    tail: Option<FileTail>,
    retry: Duration,
    asked_inputs: bool,
}

impl Body for Latch {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        if self.tail.is_none() {
            match (self.core.resolve)() {
                Ok(w) => {
                    let latch = w.latch.clone();
                    if !self.asked_inputs {
                        self.asked_inputs = true;
                        let _ = self.shared.command(crate::clock::Command::Inputs {
                            id: LATCH_JOB.into(),
                            inputs: vec![Input::File(latch.clone())],
                        });
                    }
                    *hold(&self.core.bound) = Some(w);
                    self.tail = Some(FileTail::new(SOURCE, latch));
                }
                Err(why) => {
                    ctx.wake_in(self.retry);
                    return Outcome::Failed(why);
                }
            }
        }
        let Some(tail) = &mut self.tail else { return Outcome::Unchanged };
        let mut polled: Vec<RawEvent> = Vec::new();
        let mut faults = Vec::new();
        let slice = tail.poll_bounded(now, self.shared.settings.ledger_read_max_bytes, decode);
        if slice.has_more() {
            ctx.more(format!("tail {SOURCE}: {} bytes past bones.ledger_read_max_bytes", slice.remaining_bytes));
        }
        polled.extend(slice.events);
        if let Some(why) = &tail.why {
            faults.push(format!("{SOURCE}: {why}"));
        }
        let moved = !polled.is_empty();
        {
            let mut fold = hold(&self.core.fold);
            for e in &polled {
                apply(&mut fold, &e.etype, &e.data, e.at);
            }
        }
        for e in polled {
            ctx.emit_at(&e.etype, &e.key, e.data, instant(e.at));
        }
        match (faults.is_empty(), moved) {
            (false, _) => Outcome::Failed(faults.join("; ")),
            (true, true) => Outcome::Changed,
            (true, false) => Outcome::Unchanged,
        }
    }
}

/// The subscription (gen3 `kernel.subscribe("conflict-unanswered", "conflict", due, obligate)`): each run re-derives the
/// deliveries and opens each one's obligation (the kernel dedupes by id, as gen3's obligate does). Its outcome is Changed
/// when the fold count, the git marks or the live arrivals moved — the mark obligations read through `Input::Job(SUB)`.
struct Sub {
    core: Arc<Core>,
    opener: Opener,
    shared: Arc<Shared>,
    /// `bones.conflict.unanswered_min` as a duration (gen3 `delivered_at + min * 60`).
    window: Duration,
    inputs_asked: bool,
    /// The last (fold count, git marks, arrivals) signature: Changed when it moves, which re-settles every obligation
    /// through `Input::Job(SUB)` (gen3 `Obligation.marks`).
    last_sig: Option<(u64, Marks, u64)>,
}

impl Sub {
    /// gen3 `settle_marks` as a signature: the conflict fold count, the lands fold (through the arrived seam, hashed),
    /// the trunk, and `git_marks`.
    fn signature(&self, fold_count: u64, lanes: &BTreeSet<String>) -> (u64, Marks, u64) {
        let (repo, trunk) = self.core.where_().map(|w| (w.repo, w.trunk)).unwrap_or_default();
        let marks = self.core.marks(&repo, &trunk, lanes);
        let (arrived, arrived_ref) = (self.core.arrived)();
        // A cheap stable hash of the live window (gen3 read the lands projection's fold count; the seam hands the map).
        let mut h: u64 = 0xcbf29ce484222325;
        for (k, v) in arrived.iter() {
            for b in k.bytes().chain(v.to_bits().to_le_bytes()) {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100000001b3);
            }
        }
        for b in arrived_ref.as_deref().unwrap_or("").bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        (fold_count, marks, h)
    }
}

impl Body for Sub {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        let core = Arc::clone(&self.core);
        let (deliveries, lanes, fold_count) = {
            let fold = hold(&core.fold);
            (
                deliveries(&fold)
                    .into_iter()
                    .map(|(oid, key, row)| (oid, key, row.clone()))
                    .collect::<Vec<_>>(),
                fold.order.iter().map(|(l, _)| l.clone()).collect::<BTreeSet<_>>(),
                fold.folded,
            )
        };
        // Once bound, watch the git dirs the marks signature reads so a move runs this job (the obligations' own File
        // inputs cover the precise candidate paths; these are the broad movers).
        if !self.inputs_asked {
            if let Some(w) = core.where_() {
                if let Some(common) = core.common_dir(&w.repo) {
                    self.inputs_asked = true;
                    let mut inputs: Vec<Input> = ["refs", "refs/heads", "refs/heads/lane", "refs/remotes", "refs/tags", "objects", "objects/pack"]
                        .iter()
                        .map(|d| Input::Dir(common.join(d)))
                        .collect();
                    inputs.push(Input::File(common.join("packed-refs")));
                    let _ = self.shared.command(crate::clock::Command::Inputs { id: SUB.into(), inputs });
                }
            }
        }
        let sig = self.signature(fold_count, &lanes);
        let changed = self.last_sig.as_ref() != Some(&sig);
        self.last_sig = Some(sig);
        let mut failed = Vec::new();
        for (oid, (lane, tip), row) in deliveries {
            let delivered_at = at_of_row(&row);
            let recipient = row.get("recipient").and_then(Value::as_str).unwrap_or_default().to_owned();
            let files = row.get("files").cloned().unwrap_or_else(|| json!([]));
            let deadline = instant(delivered_at + self.window.as_secs_f64());
            // gen3 `closed`: the settle answer for this one delivery. `landed` forks git, so it runs before the fold
            // lock is taken (gen3 asked it under the kernel lock; the fold here is shared with the latch's apply).
            let discharge_core = Arc::clone(&core);
            let (dlane, dtip) = (lane.clone(), tip.clone());
            let discharge: crate::kernel::Discharge = Box::new(move |_| {
                let (arrived, arrived_ref) = (discharge_core.arrived)();
                let trunk = discharge_core.where_().and_then(|w| w.trunk);
                let one = BTreeSet::from([(dlane.clone(), dtip.clone())]);
                let landed = discharge_core.landed(&one);
                let fold = hold(&discharge_core.fold);
                if !fold.deliveries.contains_key(&(dlane.clone(), dtip.clone())) {
                    return Ok(Some("the lane landed or was superseded (retired from conflict fold)".into()));
                }
                Ok(settled(&fold, &dlane, &dtip, delivered_at, &arrived, &arrived_ref, &trunk, landed.get(&(dlane.clone(), dtip.clone())).map(String::as_str)))
            });
            let went_core = Arc::clone(&core);
            let (wlane, wtip) = (lane.clone(), tip.clone());
            let went: crate::kernel::Went = Box::new(move |_| {
                let (arrived, arrived_ref) = (went_core.arrived)();
                let trunk = went_core.where_().and_then(|w| w.trunk);
                let fold = hold(&went_core.fold);
                on_main_holds(&fold, &wlane, &wtip, delivered_at, &arrived, &arrived_ref, &trunk).1
            });
            let mut inputs = vec![Input::Job(LATCH_JOB.into()), Input::Job(SUB.into()), Input::Event("land.pushed".into())];
            inputs.extend(git_inputs(&core, &lane));
            let ob = Obligation {
                id: oid, owner: recipient.clone(), deadline, remedy: REMEDY.into(),
                args: json!({"lane": lane, "tip": tip, "seat": recipient, "files": files}),
                why: format!("land conflict in {lane} delivered to @{recipient} at {}; unanswered", row.get("at").map_or("?".into(), crate::tails::py_str)),
                keep_breached: true, revisable: Some(went), inputs, discharge,
            };
            if let Err(e) = self.opener.obligate(ob) { failed.push(format!("{lane}@{tip}: {e}")); }
        }
        if !failed.is_empty() { return Outcome::Failed(failed.join("; ")); }
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// The `conflict` projection's read (`fleet q conflict [--all]`): gen3 `query` over the fold, the live arrivals, the
/// canonical trunk and `landed` for every delivery.
struct Projection {
    core: Arc<Core>,
}

impl Body for Projection {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let core = Arc::clone(&self.core);
        let fold = hold(&core.fold);
        let all: BTreeSet<(String, String)> = fold.order.iter().cloned().collect();
        let landed = core.landed(&all);
        let (arrived, arrived_ref) = (core.arrived)();
        let trunk = core.where_().and_then(|w| w.trunk);
        let mut lines = Vec::new();
        let mut items: Vec<(&(String, String), &Value)> = fold.deliveries.iter().collect();
        items.sort_by(|a, b| at_of_row(a.1).total_cmp(&at_of_row(b.1)));
        for ((lane, tip), row) in items {
            let recipient = row.get("recipient").and_then(Value::as_str).unwrap_or("?");
            let delivered_at = at_of_row(row);
            let landed_proof = landed.get(&(lane.clone(), tip.clone())).map(String::as_str);
            let why = settled(&fold, lane, tip, delivered_at, &arrived, &arrived_ref, &trunk, landed_proof);
            let short: String = tip.chars().take(12).collect();
            let at = crate::tails::py_str(row.get("at").unwrap_or(&Value::Null));
            if why.is_none() && !args.iter().any(|a| a == "--all") {
                lines.push(format!("conflict {lane} tip {short} -> {recipient} at {at} (unanswered)"));
            } else if args.iter().any(|a| a == "--all") {
                lines.push(format!(
                    "conflict {lane} tip {short} -> {recipient} at {at}: {}",
                    why.as_deref().unwrap_or("unanswered")
                ));
            }
            let (_w, refused) = on_main_holds(&fold, lane, tip, delivered_at, &arrived, &arrived_ref, &trunk);
            if let Some(refused) = refused.filter(|_| why.is_none()) {
                lines.push(format!("conflict {lane} tip {short}: its on-main statement discharges nothing: {refused}"));
            }
        }
        if lines.is_empty() {
            lines.push("no unanswered conflict delivery".into());
        }
        Some(lines)
    }
}

/// Mount the trio plus the projection on `bones` (gen3 `mount`): the deferred latch source, the `conflict` projection,
/// the `conflict-unanswered` subscription and the `conflict-digest` remedy. `resolve` finds the latch, checkout and
/// trunk; `git` is the bounded git seam; `arrived` the lands window; `retry` the unbound re-ask (gen3 retried each
/// pass); `window` the `bones.conflict.unanswered_min` deadline; `unbound` the inputs resolution reads while unbound.
#[allow(clippy::too_many_arguments)]
pub fn mount(
    bones: &Bones,
    resolve: Resolve,
    git: Git,
    arrived: Arrived,
    retry: Duration,
    window: Duration,
    unbound: Vec<Input>,
) -> Result<(), String> {
    let core = Arc::new(Core {
        resolve,
        git,
        arrived,
        fold: Mutex::new(Fold::default()),
        bound: Mutex::new(None),
        members: Mutex::new(HashMap::new()),
        proved: Mutex::new(HashMap::new()),
        git_memo: Mutex::new((None, Marks::Unbound)),
        common_dirs: Mutex::new(HashMap::new()),
    });
    // The breach is a record, not a second message (gen3 digest).
    bones.remedy(REMEDY, true, Box::new(|b: &Breach| {
        let lane = b.args.get("lane").map_or_else(|| "None".into(), py_str);
        Answer::Done(format!("unanswered conflict in {lane} stands on the digest; the land delivered it once"))
    }))?;
    let doc = "land conflicts delivered to a lane's author and whether each is still unanswered [--all]";
    bones.project(
        "conflict",
        9,
        Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: doc.into(), body: Box::new(Projection { core: Arc::clone(&core) }) },
    )?;
    let sub_body = Sub {
        core: Arc::clone(&core),
        opener: bones.opener(),
        shared: Arc::clone(&bones.shared),
        window,
        inputs_asked: false,
        last_sig: None,
    };
    bones.mount(
        SUB,
        Mount {
            inputs: vec![Input::Job(LATCH_JOB.into()), Input::Event("land.pushed".into())],
            due_in: None,
            at_start: true,
            doc: "each open conflict delivery opens its resolve-conflict obligation".into(),
            body: Box::new(sub_body),
        },
    )?;
    let latch_body = Latch {
        core,
        shared: Arc::clone(&bones.shared),
        tail: None,
        retry,
        asked_inputs: false,
    };
    // Unbound the job retries on what resolution reads (the front names them); bound it watches the latch itself.
    bones.mount(
        LATCH_JOB,
        Mount { inputs: unbound, due_in: None, at_start: true, doc: "the land's conflict-delivery latch".into(), body: Box::new(latch_body) },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retired_lanes_are_pruned_and_caches_are_bounded() {
        let mut fold = Fold::default();
        // Keep 2 open deliveries and 1 on_main-only (unclosed, revisable) delivery.
        let open1 = ("lane/open-1".to_owned(), "a".repeat(40));
        let open2 = ("lane/open-2".to_owned(), "b".repeat(40));
        let revisable = ("lane/revisable".to_owned(), "c".repeat(40));
        for ((lane, tip), at) in [(&open1, 10.0), (&open2, 11.0), (&revisable, 12.0)] {
            apply(
                &mut fold,
                "conflict.delivered",
                &json!({"lane": lane, "tip": tip, "recipient": "s", "files": ["a.rs"], "at": at}),
                at,
            );
        }
        apply(
            &mut fold,
            "conflict.on_main",
            &json!({"lane": &revisable.0, "tip": &revisable.1, "commit": "d".repeat(40), "files": ["a.rs"], "by": "s", "at": 13.0}),
            13.0,
        );
        // Feed 600 lanes that deliver, state on_main, withdraw, and close.
        for i in 0..600u64 {
            let lane = format!("lane/retired-{i:04}");
            let tip = format!("{i:040x}");
            let t = 100.0 + i as f64 * 10.0;
            apply(&mut fold, "conflict.delivered", &json!({"lane": &lane, "tip": &tip, "recipient": "s", "files": ["a.rs"], "at": t}), t);
            apply(&mut fold, "conflict.on_main", &json!({"lane": &lane, "tip": &tip, "commit": &tip, "files": ["a.rs"], "by": "s", "at": t + 1.0}), t + 1.0);
            apply(&mut fold, "conflict.on_main_withdrawn", &json!({"lane": &lane, "tip": &tip, "by": "s", "because": "x", "at": t + 2.0}), t + 2.0);
            apply(&mut fold, "conflict.closed", &json!({"lane": &lane, "closed": &tip, "at": t + 3.0}), t + 3.0);
        }
        assert!(fold.deliveries.contains_key(&open1), "open delivery must stay");
        assert!(fold.deliveries.contains_key(&open2), "open delivery must stay");
        assert!(fold.deliveries.contains_key(&revisable), "revisable on_main delivery must stay");
        assert!(fold.on_main.contains_key(&revisable), "revisable on_main row must stay");
        assert!(fold.deliveries.len() <= 515, "deliveries grew to {}", fold.deliveries.len());
        assert!(fold.order.len() <= 515, "order grew to {}", fold.order.len());
        assert!(fold.closed.len() <= 515, "closed grew to {}", fold.closed.len());
        assert!(fold.latest.len() <= 515, "latest grew to {}", fold.latest.len());
        assert!(fold.on_main.len() <= 515, "on_main grew to {}", fold.on_main.len());
        assert!(fold.withdrawn.len() <= 515, "withdrawn grew to {}", fold.withdrawn.len());

        // Core caches: members, proved, common_dirs must stay bounded too.
        let repo_root = std::env::temp_dir().join(format!("conflict-caches-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo_root);
        let repo = repo_root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let w = Where { latch: repo_root.join("latch"), repo: repo.clone(), trunk: Some("refs/heads/main".into()) };
        let git: Git = Arc::new(|_d, args, _t| match args {
            ["log", "-1", "--format=%P%x00%s", _, "--"] => (0, "p1 p2\0Merge lane/m into land train on origin/main\n".into()),
            ["merge-base", "--is-ancestor", _, _] => (0, String::new()),
            _ => (1, String::new()),
        });
        let core = Core {
            resolve: Arc::new(move || Ok(w.clone())),
            git,
            arrived: Arc::new(|| (BTreeMap::new(), None)),
            fold: Mutex::new(Fold::default()),
            bound: Mutex::new(None),
            members: Mutex::new(HashMap::new()),
            proved: Mutex::new(HashMap::new()),
            git_memo: Mutex::new((None, Marks::Unbound)),
            common_dirs: Mutex::new(HashMap::new()),
        };
        for i in 0..600u64 {
            let sha = format!("{i:040x}");
            let _ = core.train_member(&repo, &format!("commit:{sha}"));
            let pair = BTreeSet::from([(format!("lane/{i}"), sha)]);
            let _ = core.landed(&pair);
        }
        for i in 0..80u64 {
            let r = repo_root.join(format!("r{i}"));
            std::fs::create_dir_all(r.join(".git")).unwrap();
            let _ = core.common_dir(&r);
        }
        assert!(hold(&core.members).len() <= 512, "members grew to {}", hold(&core.members).len());
        assert!(hold(&core.proved).len() <= 512, "proved grew to {}", hold(&core.proved).len());
        assert!(hold(&core.common_dirs).len() <= 64, "common_dirs grew to {}", hold(&core.common_dirs).len());
        let _ = std::fs::remove_dir_all(&repo_root);
    }

    #[test]
    fn conflict_git_helpers_refuse_leading_dash_options() {
        let repo_root = std::env::temp_dir().join(format!("conflict-optinj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo_root);
        let repo = repo_root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let w = Where { latch: repo_root.join("latch"), repo: repo.clone(), trunk: Some("refs/heads/main".into()) };
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called_c = Arc::clone(&called);
        let git: Git = Arc::new(move |_d, args, _t| {
            if args.iter().any(|a| *a == "--all" || a.starts_with("--default=")) {
                called_c.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            (0, "p1 p2\0Merge lane/m into land train on origin/main\n".into())
        });
        let core = Core {
            resolve: Arc::new(move || Ok(w.clone())),
            git,
            arrived: Arc::new(|| (BTreeMap::new(), None)),
            fold: Mutex::new(Fold::default()),
            bound: Mutex::new(None),
            members: Mutex::new(HashMap::new()),
            proved: Mutex::new(HashMap::new()),
            git_memo: Mutex::new((None, Marks::Unbound)),
            common_dirs: Mutex::new(HashMap::new()),
        };
        assert!(core.train_member(&repo, "commit:--all").is_none());
        assert!(core.landed_ref(&repo, "commit:--all").is_none());
        assert!(core.landed_sha(&repo, "--default=HEAD").is_none());
        assert!(!core.ancestor(&repo, "--all", "refs/heads/main"));
        let _ = std::fs::remove_dir_all(&repo_root);
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst), "git must never be invoked with leading-dash ref/sha");
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn lane_rels_rejects_multibyte_utf8_and_path_traversal() {
        let members = Mutex::new(HashMap::new());
        assert!(lane_rels("commit:🦀", &members).is_empty());
        assert!(lane_rels("commit:aé", &members).is_empty());
        assert!(lane_rels("commit:../../etc/passwd", &members).is_empty());
        assert!(lane_rels("refs/../../etc/passwd", &members).is_empty());
        assert!(lane_rels("refs/heads/bad\0ref", &members).is_empty());
        assert_eq!(
            lane_rels("commit:abcdef1234", &members),
            vec!["objects/ab/cdef1234".to_owned()]
        );
        assert_eq!(
            lane_rels("refs/heads/lane/foo", &members),
            vec!["refs/heads/lane/foo".to_owned()]
        );
    }

    #[test]
    fn instant_does_not_panic_on_huge_or_non_finite_epochs() {
        for bad in [1e30_f64, 1e19_f64, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -10.0] {
            let _ = instant(bad);
        }
        assert_eq!(instant(f64::NAN), std::time::UNIX_EPOCH);
        assert_eq!(instant(-10.0), std::time::UNIX_EPOCH);
        assert!(instant(1_700_000_000.0) > std::time::UNIX_EPOCH);
    }
}
