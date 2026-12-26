//! Clean history: the push seat-attribution never reads a destination for.
//!
//! A push whose every commit's whole history carries no credit line cannot put one on any remote, whatever the remote
//! holds, so `git.published_tips` answers it without the destination's live read (a network round trip and two
//! credential helper runs, about 0.6 s of the 0.7 s a push to GitHub costs). What is held here is a fact about commit
//! content, never about a destination: a commit id names its whole history, so a tip read clean in a repository under
//! a set of credit words stays clean there. Nothing held can go stale, and nothing held can make the guard looser
//! than the live read: every push whose history is not wholly clean is read the live way, as before.
//!
//! `git.published_tips` hands the clean tips back as the push's exclusions (`ok` false: nothing is taken as
//! published); `git.scan_commits` given exclusions that are all held clean tips reads every commit past them,
//! uncapped, instead of the first `cap`, so a ref that moved between the two reads is read whole.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::git::{find_git_dir, git_common_dir, read_git_push_words, remote_has_push_refspec_no_spawn};
use super::git_attribution::{credit, is_oid, py_casefold, resolve_commit_ref_unambiguous, run_attr_git_budget, tips_fit_answer, Budget};
use super::LiveFactContext;

/// The word `git.published_tips` adds to a clean answer's exclusions so `git.scan_commits` knows the clean path ran.
/// It is no commit id, so it never names a commit to skip.
pub(super) const CLEAN_MARK: &str = "clean-history";

/// Most commits one clean-history read walks; a push past it is read the live way.
const SCAN_MAX: usize = 20_000;
/// Clean tips held per repository, oldest dropped first; repositories held, the longest unused dropped first.
/// A dropped tip only makes a later read walk further.
const TIPS_PER_REPO: usize = 256;
const REPOS_MAX: usize = 64;
/// Pushes last found not clean (a credit in their history, or more than [`SCAN_MAX`] commits past the held tips), held
/// so such a history is not walked again on every push; holding one only sends that push the live way.
const NOT_CLEAN_MAX: usize = 1024;
const NOT_CLEAN_RETRY: Duration = Duration::from_secs(300);
/// Bounded LRU/TTL cache of `rev-list --count` answers per `(common_git_dir, sorted_srcs, sorted_held)` so repeated
/// pushes/checks for the same `(HEAD, base)` set run 0 `rev-list` subprocesses.
const REVLIST_CACHE_MAX: usize = 1024;
const REVLIST_TTL: Duration = Duration::from_secs(600);
/// The scan format: as `git.scan_commits`' with the parents, which name the heads a clean read leaves held.
const FORMAT: &str = "--format=%x1e%H%x00%P%x00%an%x00%ae%x00%cn%x00%ce%x00%B";

/// (common git dir, credit words).
type Key = (String, String);
/// (common git dir, sorted unique sources, sorted unique held tips).
type RevListKey = (String, Vec<String>, Vec<String>);

#[derive(Default)]
struct CleanState {
    /// Tips whose whole history was read clean, per repository and credit words, with when each key was last used.
    tips: HashMap<Key, (Instant, VecDeque<String>)>,
    /// Pushes (repository, words, checkout, sources) last found not clean, and when.
    not_clean: HashMap<String, Instant>,
    /// Cached `rev-list --count` answers per `(common_git_dir, srcs, held)` with last-used timestamp.
    revlist_counts: HashMap<RevListKey, (Instant, usize)>,
}

fn state() -> std::sync::MutexGuard<'static, CleanState> {
    static S: OnceLock<Mutex<CleanState>> = OnceLock::new();
    S.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// The heap census reading: (tips held, tips bound, pushes held not clean, not_clean bound, revlist entries, revlist bound, bound entries, bound max, bound bytes).
pub fn census() -> (usize, usize, usize, usize, usize, usize, usize, usize, u64) {
    let (tips, not_clean, revlist) = {
        let st = state();
        (
            st.tips.values().map(|(_, q)| q.len()).sum(),
            st.not_clean.len(),
            st.revlist_counts.len(),
        )
    };
    let (bound_entries, bound_bytes) = BOUND_CACHE.get().map_or((0, 0), |c| {
        let g = c.lock().unwrap_or_else(|e| e.into_inner());
        (
            g.entries.len(),
            fleetd_infra::heap::HeapSize::heap_bytes(&g.entries) as u64,
        )
    });
    (
        tips,
        TIPS_PER_REPO * REPOS_MAX,
        not_clean,
        NOT_CLEAN_MAX,
        revlist,
        REVLIST_CACHE_MAX,
        bound_entries,
        BOUND_CACHE_MAX,
        bound_bytes,
    )
}

fn revlist_key(common: &str, srcs: &[String], held: &[String]) -> RevListKey {
    let mut s = srcs.to_vec();
    s.sort();
    s.dedup();
    let mut h = held.to_vec();
    h.sort();
    h.dedup();
    (common.to_owned(), s, h)
}

fn revlist_count_cached(common: &str, srcs: &[String], held: &[String], run: impl FnOnce() -> Option<usize>) -> Option<usize> {
    // Fast path: every source commit is already one of the held clean tips -> 0 new commits past held, 0 git subprocesses.
    if !held.is_empty() && !srcs.is_empty() && srcs.iter().all(|s| held.contains(s)) {
        return Some(0);
    }
    let key = revlist_key(common, srcs, held);
    {
        let mut st = state();
        if let Some((used, count)) = st.revlist_counts.get_mut(&key) {
            if used.elapsed() < REVLIST_TTL {
                *used = Instant::now();
                return Some(*count);
            }
            st.revlist_counts.remove(&key);
        }
    }
    let count = run()?;
    let mut st = state();
    if !st.revlist_counts.contains_key(&key) && st.revlist_counts.len() >= REVLIST_CACHE_MAX {
        st.revlist_counts.retain(|_, (at, _)| at.elapsed() < REVLIST_TTL);
        if st.revlist_counts.len() >= REVLIST_CACHE_MAX {
            if let Some(oldest) = st.revlist_counts.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                st.revlist_counts.remove(&oldest);
            }
        }
    }
    st.revlist_counts.insert(key, (Instant::now(), count));
    Some(count)
}

pub(super) fn words_key(marks: &[String], models: &[String]) -> String {
    format!("{}\u{1e}{}", marks.join("\u{1f}"), models.join("\u{1f}"))
}

fn setting_words(ctx: &LiveFactContext, key: &str) -> Option<Vec<String>> {
    ctx.settings.get(key)?.as_array()?.iter().map(|v| v.as_str().map(py_casefold)).collect()
}

/// Push options that select refs beyond the refspecs named (an abbreviation of one is read as it, as git reads it).
const SELECTING: &[&str] = &["--all", "--branches", "--mirror", "--tags", "--follow-tags", "--prune", "--delete"];

/// The sources the push at `at` to `target` names, when the command line alone selects them: every push there names
/// its refspecs, each a plain source word, and no option selects more refs. A word is only text here: [`commits`]
/// resolves each to the one commit it names, or none is read. None where a push names no refspec
/// (git config picks the refs: push.default, remote.<name>.push, the upstream), a word is dynamic or a glob, a refspec
/// deletes or matches (`:`), or an option selects refs; such a push takes the live read.
fn push_sources(ctx: &LiveFactContext, at: &str, target: Option<&str>) -> Option<Vec<String>> {
    let pushes = read_git_push_words(ctx).ok()?;
    let text = |w: &Value| -> Option<String> {
        let plain = w.get("dynamic").and_then(Value::as_bool) == Some(false) && w.get("glob").and_then(Value::as_bool) == Some(false);
        plain.then(|| w.get("text").and_then(Value::as_str).map(str::to_string)).flatten()
    };
    let mut srcs = Vec::new();
    for p in pushes.as_array()? {
        if p.get("at").and_then(Value::as_str) != Some(at) || p.get("help").and_then(Value::as_bool) != Some(false) {
            continue;
        }
        let words = p.get("positional").and_then(Value::as_array)?;
        let first = match words.first() { Some(w) => Some(text(w)?), None => None };
        if first.as_deref() != target { continue; }
        if words.len() <= 1 { return None; }
        for w in p.get("rest").and_then(Value::as_array)? {
            let t = text(w)?;
            if t == "--" { break; }
            let opt = t.split('=').next().unwrap_or("");
            if opt.len() > 2 && opt.starts_with("--") && SELECTING.iter().any(|s| s.starts_with(opt)) { return None; }
            if !t.starts_with("--") && t.starts_with('-') && t.contains('d') { return None; }
        }
        for w in words.iter().skip(1) {
            let t = text(w)?;
            let src = t.trim_start_matches('+').split(':').next().unwrap_or("");
            if src.is_empty() || src.starts_with('-') || src.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return None;
            }
            srcs.push(src.to_string());
        }
    }
    (!srcs.is_empty()).then_some(srcs)
}

/// The one commit each source names, read with replace refs off (what a push sends), in one `cat-file`. None where any
/// source names no single commit: revision syntax that selects a set (`^c`, `a..b`, `a...b`, `r^!`, `r^@`, `r^-`), a path
/// (`r:p`), a missing or ambiguous name, or a non-commit; such a push takes the live read. Fed to `rev-list` as text,
/// an exclusion or a range would leave commits unread and their descendants held as clean tips over them.
fn commits(at: &str, srcs: &[String], budget: Budget) -> Option<Vec<String>> {
    if !srcs.is_empty() {
        let mut resolved = Vec::with_capacity(srcs.len());
        let mut all_fast = true;
        for s in srcs {
            if let Some(oid) = resolve_commit_ref_unambiguous(at, s) {
                resolved.push(oid);
            } else {
                all_fast = false;
                break;
            }
        }
        if all_fast {
            return Some(resolved);
        }
    }
    let mut input = String::new();
    for s in srcs {
        input.push_str(s);
        input.push_str("^{commit}\n");
    }
    let args = ["--no-replace-objects", "cat-file", "--batch-check=%(objecttype) %(objectname)"];
    let Ok((0, out)) = run_attr_git_budget(at, &args, Some(input.as_bytes()), budget) else { return None; };
    let lines: Vec<&str> = out.lines().collect();
    if lines.len() != srcs.len() { return None; }
    lines.iter().map(|l| match l.split_once(' ') {
        Some(("commit", oid)) if is_oid(oid) => Some(oid.to_string()),
        _ => None,
    }).collect()
}

fn mark_not_clean(key: String) {
    let mut st = state();
    if st.not_clean.len() >= NOT_CLEAN_MAX {
        st.not_clean.retain(|_, at| at.elapsed() < NOT_CLEAN_RETRY);
        if st.not_clean.len() >= NOT_CLEAN_MAX { st.not_clean.clear(); }
    }
    st.not_clean.insert(key, Instant::now());
}

/// The commits the push at `at` to `target` names as its sources; None where [`push_sources`] or [`commits`] reads none.
pub(super) fn source_commits(ctx: &LiveFactContext, at: &str, target: Option<&str>, budget: Budget) -> Option<Vec<String>> {
    commits(at, &push_sources(ctx, at, target)?, budget)
}

/// Clean tips covering every commit the push at `at` to `target` sends, when each source's whole history carries no
/// credit under the settings' words (read with replace refs off: what a push sends); None sends the push the live way.
pub(super) fn tips_for_push(ctx: &LiveFactContext, at: &str, target: Option<&str>, budget: Budget) -> Option<Vec<String>> {
    let srcs = push_sources(ctx, at, target)?;
    // remote.<name>.push maps a named refspec's destination: a push under it takes the live read.
    let name = target?;
    match remote_has_push_refspec_no_spawn(Some(ctx), at, name) {
        Some(false) => {}
        Some(true) => return None,
        None => match run_attr_git_budget(at, &["config", "--get-all", &format!("remote.{name}.push")], None, budget) {
            Ok((1, _)) => {}
            _ => return None,
        },
    }
    let (marks, models) = (setting_words(ctx, "judge.attribution_marks")?, setting_words(ctx, "judge.attribution_models")?);
    let common = git_common_dir(&find_git_dir(at)?);
    let cd = Path::new(&common);
    if cd.join("shallow").exists() || cd.join("info").join("grafts").exists() { return None; }
    let srcs = commits(at, &srcs, budget)?;
    let key: Key = (common, words_key(&marks, &models));
    let push = format!("{}\u{1e}{}\u{1e}{at}\u{1e}{}", key.0, key.1, srcs.join("\u{1f}"));
    let held: Vec<String> = {
        let st = state();
        if st.not_clean.get(&push).is_some_and(|t| t.elapsed() < NOT_CLEAN_RETRY) { return None; }
        st.tips.get(&key).map(|(_, q)| q.iter().cloned().collect()).unwrap_or_default()
    };
    let max = format!("--max-count={}", SCAN_MAX + 1);
    let n = revlist_count_cached(&key.0, &srcs, &held, || {
        let mut input = String::new();
        for s in &srcs { input.push_str(s); input.push('\n'); }
        for t in &held { input.push('^'); input.push_str(t); input.push('\n'); }
        let Ok((0, counted)) = run_attr_git_budget(at, &["--no-replace-objects", "rev-list", "--count", &max, "--stdin"], Some(input.as_bytes()), budget) else {
            return None;
        };
        counted.trim().parse().ok()
    })?;
    if n == 0 { return (!held.is_empty()).then_some(held); }
    if n > SCAN_MAX {
        mark_not_clean(push);
        return None;
    }
    let mut input = String::new();
    for s in &srcs { input.push_str(s); input.push('\n'); }
    for t in &held { input.push('^'); input.push_str(t); input.push('\n'); }
    let args = ["--no-replace-objects", "rev-list", "--no-commit-header", &max, FORMAT, "--stdin"];
    let Ok((0, out)) = run_attr_git_budget(at, &args, Some(input.as_bytes()), budget) else { return None; };
    let (mut seen, mut parents) = (BTreeSet::new(), BTreeSet::new());
    for row in out.split('\x1e').filter(|r| !r.is_empty()) {
        let mut f = row.splitn(7, '\x00');
        let (Some(sha), Some(ps), Some(an), Some(ae), Some(cn), Some(ce), Some(msg)) =
            (f.next(), f.next(), f.next(), f.next(), f.next(), f.next(), f.next()) else { return None; };
        if !is_oid(sha) { return None; }
        if credit(msg, &format!("{an} <{ae}>"), &format!("{cn} <{ce}>"), &marks, &models).is_some() {
            mark_not_clean(push);
            return None;
        }
        seen.insert(sha.to_string());
        parents.extend(ps.split(' ').filter(|p| !p.is_empty()).map(str::to_string));
    }
    if seen.is_empty() || seen.len() > SCAN_MAX { return None; }
    let mut st = state();
    if !st.tips.contains_key(&key) && st.tips.len() >= REPOS_MAX {
        if let Some(oldest) = st.tips.iter().min_by_key(|(_, (used, _))| *used).map(|(k, _)| k.clone()) {
            st.tips.remove(&oldest);
        }
    }
    let (used, q) = st.tips.entry(key).or_insert_with(|| (Instant::now(), VecDeque::new()));
    *used = Instant::now();
    for head in seen.difference(&parents) {
        if !q.contains(head) { q.push_back(head.clone()); }
    }
    while q.len() > TIPS_PER_REPO { q.pop_front(); }
    Some(q.iter().cloned().collect())
}

const BOUND_CACHE_MAX: usize = 128;

type BoundKey = (String, Vec<String>, String);

#[derive(Default)]
struct BoundCache {
    tick: u64,
    entries: HashMap<BoundKey, (u64, Vec<String>)>,
}

static BOUND_CACHE: OnceLock<Mutex<BoundCache>> = OnceLock::new();

fn bound_cache() -> &'static Mutex<BoundCache> {
    BOUND_CACHE.get_or_init(|| Mutex::new(BoundCache::default()))
}

/// The published commits that bound the push at `at` to `target`: the boundary of `rev-list <sources> --not
/// <tips>`. Excluding them leaves the push's own walk exactly what excluding every tip leaves (a commit a tip
/// reaches lies on a path from a source below the first tip-reached commit, which is a boundary), so the answer
/// grows with the push, not with the destination's ref count. None where the push's sources are not plain words, or
/// a read fails or overflows; the caller then answers every tip, as before.
pub(super) fn bound_for_push(ctx: &LiveFactContext, at: &str, target: Option<&str>, tips: &[String], budget: Budget) -> Option<Vec<String>> {
    // A push with no source words sends HEAD, as the rule reads it; past the answer cap, HEAD's bound stands for the rest.
    let srcs = match source_commits(ctx, at, target, budget) {
        Some(srcs) => srcs,
        None if !tips_fit_answer(ctx, tips) => commits(at, &["HEAD".to_string()], budget)?,
        None => return None,
    };
    let cache_key = find_git_dir(at).and_then(|gd| {
        let common = git_common_dir(&gd);
        let cd = Path::new(&common);
        if cd.join("shallow").exists() || cd.join("info").join("grafts").exists() || !tips.iter().all(|t| is_oid(t)) {
            return None;
        }
        let mut sorted_srcs = srcs.clone();
        sorted_srcs.sort();
        sorted_srcs.dedup();
        let mut sorted_tips: Vec<&str> = tips.iter().map(String::as_str).collect();
        sorted_tips.sort_unstable();
        sorted_tips.dedup();
        let mut buf = String::with_capacity(sorted_tips.len() * 41);
        for t in sorted_tips {
            buf.push_str(t);
            buf.push('\n');
        }
        Some((common, sorted_srcs, fleetd_infra::crypto::sha256_hex(buf.as_bytes())))
    });
    if let Some(ref key) = cache_key {
        let mut cache = bound_cache().lock().unwrap_or_else(|e| e.into_inner());
        let hit = cache.entries.get(key).map(|(_, v)| v.clone());
        if let Some(ans) = hit {
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            if let Some(slot) = cache.entries.get_mut(key) {
                slot.0 = tick;
            }
            return Some(ans);
        }
    }
    let mut input = String::with_capacity((srcs.len() + tips.len()) * 42);
    for s in &srcs { input.push_str(s); input.push('\n'); }
    for t in tips { input.push('^'); input.push_str(t); input.push('\n'); }
    let args = ["--no-replace-objects", "rev-list", "--boundary", "--stdin"];
    let Ok((0, out)) = run_attr_git_budget(at, &args, Some(input.as_bytes()), budget) else { return None; };
    let (mut bound, mut walked) = (BTreeSet::new(), BTreeSet::new());
    for line in out.lines() {
        let (set, oid) = match line.strip_prefix('-') { Some(oid) => (&mut bound, oid), None => (&mut walked, line) };
        if !is_oid(oid) { return None; }
        set.insert(oid.to_string());
    }
    // A source a tip already reaches is not walked at all: it bounds the push itself (a push with nothing new has no
    // boundary line, and an empty answer would read as "nothing is published").
    bound.extend(srcs.into_iter().filter(|s| !walked.contains(s)));
    let result: Vec<String> = bound.into_iter().collect();
    if let Some(key) = cache_key {
        let mut cache = bound_cache().lock().unwrap_or_else(|e| e.into_inner());
        if !cache.entries.contains_key(&key) && cache.entries.len() >= BOUND_CACHE_MAX {
            if let Some(oldest) = cache.entries.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) {
                cache.entries.remove(&oldest);
            }
        }
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(key, (tick, result.clone()));
    }
    Some(result)
}

/// Forget the tips held for the repository at `at` under these words (one failed to read).
pub(super) fn forget(at: &str, words: &str) {
    if let Some(gd) = find_git_dir(at) {
        let common = git_common_dir(&gd);
        let mut st = state();
        st.tips.remove(&(common.clone(), words.to_string()));
        st.revlist_counts.retain(|(c, _, _), _| c != &common);
    }
}

/// Whether every one of `excluded` is a tip held clean in the repository at `at` under these words.
pub(super) fn all_held(at: &str, words: &str, excluded: &[String]) -> bool {
    if excluded.is_empty() { return false; }
    let Some(gd) = find_git_dir(at) else { return false; };
    let key: Key = (git_common_dir(&gd), words.to_string());
    let mut st = state();
    let Some((used, q)) = st.tips.get_mut(&key) else { return false; };
    *used = Instant::now();
    excluded.iter().all(|e| q.contains(e))
}

#[cfg(test)]
mod revlist_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn revlist_count_skips_git_when_sources_are_already_held_or_cached() {
        let repo = format!("/tmp/g5-attr-revlist-{}", std::process::id());
        let h1 = "1111111111111111111111111111111111111111".to_string();
        let h2 = "2222222222222222222222222222222222222222".to_string();
        let base = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let calls = AtomicUsize::new(0);

        // 1. Source already in held tips -> 0 subprocesses.
        let n = revlist_count_cached(&repo, std::slice::from_ref(&base), std::slice::from_ref(&base), || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(99)
        });
        assert_eq!(n, Some(0));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "source in held must not invoke rev-list");

        // 2. First call for (h1, base) runs rev-list once; second call hits cache with 0 subprocesses.
        let n1 = revlist_count_cached(&repo, std::slice::from_ref(&h1), std::slice::from_ref(&base), || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(3)
        });
        let n2 = revlist_count_cached(&repo, std::slice::from_ref(&h1), std::slice::from_ref(&base), || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(999)
        });
        assert_eq!(n1, Some(3));
        assert_eq!(n2, Some(3));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "repeated (HEAD, base) must hit revlist_counts cache");

        // 3. Moved HEAD misses cache and invokes rev-list once.
        let n3 = revlist_count_cached(&repo, std::slice::from_ref(&h2), std::slice::from_ref(&base), || {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(4)
        });
        assert_eq!(n3, Some(4));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "new HEAD must miss revlist_counts cache");

        // Cleanup so census stays clean for sibling tests.
        state().revlist_counts.retain(|(c, _, _), _| c != &repo);
    }
}
